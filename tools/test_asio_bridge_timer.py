import mmap
import struct
import math
import ctypes
from ctypes import wintypes

RATE = 48000  # Частота кодека в BlueCaster (44100, 48000 или 96000)

SHM_NAME = "Local\\BlueCasterAsioBridge"
DATA_EVENT_NAME = "Local\\BlueCasterAsioEvent"
MAGIC = 0x42434153494F0002
HEADER_SIZE = 512
RING_BYTES = 65984 * 8
CHANNELS = 2
FORMAT_I32 = 2

CREATE_WAITABLE_TIMER_HIGH_RESOLUTION = 0x00000002
TIMER_ALL_ACCESS = 0x1F0003
INFINITE = 0xFFFFFFFF

k32 = ctypes.windll.kernel32
k32.CreateWaitableTimerExW.argtypes = [wintypes.LPVOID, wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD]
k32.CreateWaitableTimerExW.restype = wintypes.HANDLE
k32.SetWaitableTimer.argtypes = [
    wintypes.HANDLE, ctypes.POINTER(ctypes.c_int64), wintypes.LONG,
    wintypes.LPVOID, wintypes.LPVOID, wintypes.BOOL
]
k32.SetWaitableTimer.restype = wintypes.BOOL
k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
k32.GetSystemTimePreciseAsFileTime.argtypes = [ctypes.POINTER(ctypes.c_int64)]

data_ev = k32.CreateEventW(None, False, False, DATA_EVENT_NAME)
timer = k32.CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS)
if not timer:
    raise RuntimeError("CreateWaitableTimerExW failed")

shm = mmap.mmap(-1, HEADER_SIZE + RING_BYTES, tagname=SHM_NAME)
# Берём реальный размер области данных, который видит Rust (self.shm.data_len())!
actual_ring_bytes = shm.size() - HEADER_SIZE

def w64(i, v):
    shm.seek(i * 8)
    shm.write(struct.pack("<Q", v))

def r64(i):
    shm.seek(i * 8)
    return struct.unpack("<Q", shm.read(8))[0]

def now_100ns():
    ft = ctypes.c_int64()
    k32.GetSystemTimePreciseAsFileTime(ctypes.byref(ft))
    return ft.value

bpf = CHANNELS * 4
ring_frames = 65984
ring_bytes = ring_frames * bpf

sec_buf = bytearray(RATE * bpf)
step = 2.0 * math.pi * 440.0 / RATE
for i in range(RATE):
    v = int(math.sin(i * step) * 0.25 * 2147483647)
    struct.pack_into("<ii", sec_buf, i * bpf, v, v)

chunk = 480 if RATE == 48000 else (960 if RATE == 96000 else 441)  # 10 мс
period_100ns = int(round((chunk / RATE) * 10_000_000))  # Строго 10000.0 us для 48 кГц

w64(0, 0)
gen = r64(4) + 1
wpos = 0
src_idx = 0
w64(1, RATE)
w64(2, CHANNELS)
w64(3, FORMAT_I32)

# Предзаполняем стартовые 60 мс (6 чанков)
for _ in range(6):
    part = sec_buf[src_idx * bpf : (src_idx + chunk) * bpf]
    src_idx = (src_idx + chunk) % RATE
    off = (wpos % ring_frames) * bpf
    shm.seek(HEADER_SIZE + off)
    shm.write(part)
    wpos += chunk

w64(5, wpos)
w64(6, 0)
w64(4, gen)
w64(0, MAGIC)
k32.SetEvent(data_ev)

next_due = now_100ns() + period_100ns
due_arg = ctypes.c_int64(next_due)
k32.SetWaitableTimer(timer, ctypes.byref(due_arg), 0, None, None, False)

print(f"Playing pure 440 Hz @ {RATE} Hz (Locked {period_100ns / 10:.1f} us period, 60 ms pre-buffer)...")
ticks = 0

try:
    while True:
        k32.WaitForSingleObject(timer, INFINITE)
        actual = now_100ns()

        next_due += period_100ns
        if next_due <= actual:
            next_due = actual + period_100ns
        due_arg.value = next_due
        k32.SetWaitableTimer(timer, ctypes.byref(due_arg), 0, None, None, False)

        end_idx = src_idx + chunk
        if end_idx <= RATE:
            part = sec_buf[src_idx * bpf : end_idx * bpf]
        else:
            part = sec_buf[src_idx * bpf :] + sec_buf[: (end_idx - RATE) * bpf]
        src_idx = end_idx % RATE

        off = (wpos % ring_frames) * bpf
        first = min(len(part), ring_bytes - off)
        shm.seek(HEADER_SIZE + off)
        shm.write(part[:first])
        if first < len(part):
            shm.seek(HEADER_SIZE)
            shm.write(part[first:])

        wpos += chunk
        w64(5, wpos)
        k32.SetEvent(data_ev)

        ticks += 1
        if ticks % 100 == 0:
            rpos = r64(6)
            q_depth = r64(10)
            in_flight = wpos - rpos
            print(f"[{ticks // 100}s] in_flight={in_flight} frames, queue_depth={q_depth}")

except KeyboardInterrupt:
    w64(0, 0)
    print("Stopped.")
finally:
    k32.CloseHandle(timer)
    if data_ev:
        k32.CloseHandle(data_ev)
