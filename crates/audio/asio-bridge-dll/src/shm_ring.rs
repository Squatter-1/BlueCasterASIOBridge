use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ReleaseMutex, SetEvent, WaitForSingleObject,
};

pub const MAGIC: u64 = 0x4243_4153_494F_0002;
pub const HEADER_SIZE: usize = 512;
pub const CHANNELS: u32 = 2;
pub const FORMAT_I32: u64 = 2;
pub const BPF: usize = (CHANNELS as usize) * 4;

// Exact 129 pages * 4096 bytes = 528896 bytes -> 512 header + 65984 stereo I32 frames
pub const DEFAULT_RING_FRAMES: usize = 65984;
pub const TOTAL_MAPPING_BYTES: usize = HEADER_SIZE + DEFAULT_RING_FRAMES * BPF;

// Header words (64-bit atomics):
pub const W_MAGIC: usize = 0;
pub const W_RATE: usize = 1;
pub const W_CHANNELS: usize = 2;
pub const W_FORMAT: usize = 3;
pub const W_GENERATION: usize = 4;
pub const W_WRITE_POS: usize = 5;
pub const W_READ_POS: usize = 6;
pub const W_DEVICE_RATE: usize = 7;
pub const W_DEVICE_BITS: usize = 8;
pub const W_CORE_READY: usize = 9;
pub const W_QUEUE_DEPTH: usize = 10;

const DRIVER_MUTEX_NAME: &str = r"Local\BlueCasterAsioDriverMutex";

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct ShmBridge {
    mapping: HANDLE,
    view: *mut u8,
    data_event: HANDLE,
    ring_frames: u64,
    ring_bytes: usize,
    write_pos: u64,
    interleave_buf: Vec<u8>,
}

// SAFETY: Shared memory view and Win32 event handle are safe to move to the worker thread.
unsafe impl Send for ShmBridge {}

impl ShmBridge {
    pub fn open() -> Result<Self, u32> {
        let shm_name = wide_str(r"Local\BlueCasterAsioBridge");
        // SAFETY: Valid null-terminated UTF-16 name and standard page-aligned mapping size.
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                TOTAL_MAPPING_BYTES as u32,
                shm_name.as_ptr(),
            )
        };
        if mapping.is_null() {
            // SAFETY: Thread-local Win32 error query.
            return Err(unsafe { GetLastError() });
        }

        // SAFETY: `mapping` is a valid file mapping handle.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_MAPPING_BYTES) }
            .Value as *mut u8;
        if view.is_null() {
            // SAFETY: Cleanup valid mapping handle on failure.
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(mapping);
            }
            return Err(err);
        }

        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `view` points to the base of a valid mapped view.
        let queried = unsafe {
            VirtualQuery(
                view as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        let actual_size = if queried > 0 && mbi.RegionSize >= HEADER_SIZE + BPF {
            mbi.RegionSize
        } else {
            TOTAL_MAPPING_BYTES
        };

        let ring_frames = ((actual_size - HEADER_SIZE) / BPF) as u64;
        let ring_bytes = (ring_frames as usize) * BPF;

        let ev_name = wide_str(r"Local\BlueCasterAsioEvent");
        // SAFETY: Valid null-terminated UTF-16 event name.
        let data_event = unsafe { CreateEventW(ptr::null(), 0, 0, ev_name.as_ptr()) };
        if data_event.is_null() {
            // SAFETY: Cleanup all handles on failure.
            let err = unsafe { GetLastError() };
            unsafe {
                UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: view as *mut c_void,
                });
                CloseHandle(mapping);
            }
            return Err(err);
        }

        Ok(Self {
            mapping,
            view,
            data_event,
            ring_frames,
            ring_bytes,
            write_pos: 0,
            interleave_buf: Vec::with_capacity(4096 * BPF),
        })
    }
    #[inline]
    fn word(&self, idx: usize) -> &AtomicU64 {
        debug_assert!(idx * 8 < HEADER_SIZE);
        // SAFETY: `self.view` is page-aligned (4096 bytes) and `idx * 8 < HEADER_SIZE`.
        unsafe { &*(self.view.add(idx * 8) as *const AtomicU64) }
    }

    pub fn codec_sample_rate(&self) -> u32 {
        let rate = self.word(W_DEVICE_RATE).load(Ordering::Acquire) as u32;
        if (8000..=384_000).contains(&rate) { rate } else { 48_000 }
    }

    pub fn codec_bits(&self) -> u32 {
        let bits = self.word(W_DEVICE_BITS).load(Ordering::Acquire) as u32;
        if bits == 16 || bits == 24 { bits } else { 24 }
    }

    pub fn is_core_ready(&self) -> bool {
        self.word(W_CORE_READY).load(Ordering::Acquire) != 0
    }

    pub fn queue_depth(&self) -> u64 {
        self.word(W_QUEUE_DEPTH).load(Ordering::Acquire)
    }

    pub fn in_flight_frames(&self) -> u64 {
        let rpos = self.word(W_READ_POS).load(Ordering::Acquire);
        self.write_pos.saturating_sub(rpos)
    }

    pub fn begin_stream(&mut self, sample_rate: u32) {
        self.word(W_MAGIC).store(0, Ordering::Release);
        let next_gen = self.word(W_GENERATION).load(Ordering::Acquire).wrapping_add(1);
        self.write_pos = 0;

        self.word(W_RATE).store(u64::from(sample_rate), Ordering::Release);
        self.word(W_CHANNELS).store(u64::from(CHANNELS), Ordering::Release);
        self.word(W_FORMAT).store(FORMAT_I32, Ordering::Release);
        self.word(W_WRITE_POS).store(0, Ordering::Release);
        self.word(W_READ_POS).store(0, Ordering::Release);

        // Pre-fill ~60 ms of silence before publishing generation & MAGIC
        let prefill_frames = ((sample_rate as usize) * 60) / 1000;
        if prefill_frames > 0 {
            let silence = vec![0u8; prefill_frames * BPF];
            self.write_raw_bytes(&silence, prefill_frames as u64);
        }

        self.word(W_GENERATION).store(next_gen, Ordering::Release);
        self.word(W_MAGIC).store(MAGIC, Ordering::Release);
        self.signal_data();
    }

    pub fn end_stream(&self) {
        self.word(W_MAGIC).store(0, Ordering::Release);
        self.signal_data();
    }

    pub fn write_planar_i32(&mut self, left: *const i32, right: *const i32, frames: usize, keep_alive_lsb: bool) {
        if frames == 0 {
            return;
        }
        let needed = frames * BPF;
        self.interleave_buf.resize(needed, 0);

        for i in 0..frames {
            // SAFETY: Host ASIO buffers are valid for `frames` elements of `i32`.
            let mut l = if left.is_null() { 0 } else { unsafe { *left.add(i) } };
            let mut r = if right.is_null() { 0 } else { unsafe { *right.add(i) } };

            if keep_alive_lsb && l == 0 && r == 0 {
                // Toggle LSB of 24-bit audio (bit 8 in 32-bit container = -138 dBFS) to prevent headset auto-sleep
                let dither = if (self.write_pos.wrapping_add(i as u64) & 1) == 0 { 1 << 8 } else { 0 };
                l = dither;
                r = dither;
            }

            let off = i * BPF;
            self.interleave_buf[off..off + 4].copy_from_slice(&l.to_le_bytes());
            self.interleave_buf[off + 4..off + 8].copy_from_slice(&r.to_le_bytes());
        }

        let buf_ptr = self.interleave_buf.as_ptr();
        // SAFETY: `interleave_buf` has `needed` valid bytes and does not alias the ring region.
        let slice = unsafe { std::slice::from_raw_parts(buf_ptr, needed) };
        self.write_raw_bytes(slice, frames as u64);
        self.signal_data();
    }

    fn write_raw_bytes(&mut self, data: &[u8], frames: u64) {
        let off = ((self.write_pos % self.ring_frames) as usize) * BPF;
        let first = data.len().min(self.ring_bytes - off);

        // SAFETY: `self.view + HEADER_SIZE + off` is within the mapped ring region.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.view.add(HEADER_SIZE + off), first);
            if first < data.len() {
                ptr::copy_nonoverlapping(
                    data.as_ptr().add(first),
                    self.view.add(HEADER_SIZE),
                    data.len() - first,
                );
            }
        }

        self.write_pos += frames;
        self.word(W_WRITE_POS).store(self.write_pos, Ordering::Release);
    }

    #[inline]
    fn signal_data(&self) {
        // SAFETY: `self.data_event` is a valid Win32 event handle.
        unsafe {
            SetEvent(self.data_event);
        }
    }
}

impl Drop for ShmBridge {
    fn drop(&mut self) {
        // SAFETY: Cleanup valid Win32 handles owned by `ShmBridge`.
        unsafe {
            if !self.data_event.is_null() {
                CloseHandle(self.data_event);
            }
            if !self.view.is_null() {
                UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view as *mut c_void,
                });
            }
            if !self.mapping.is_null() {
                CloseHandle(self.mapping);
            }
        }
    }
}

/// Thread-bound RAII guard for the kernel driver mutex (`Local\BlueCasterAsioDriverMutex`).
/// Both `WaitForSingleObject` and `ReleaseMutex` execute on the exact same `asio-bridge-worker` OS thread.
pub struct StreamLock {
    mutex: HANDLE,
}

impl StreamLock {
    pub fn acquire() -> Option<Self> {
        let mutex_name = wide_str(DRIVER_MUTEX_NAME);
        // SAFETY: Valid null-terminated UTF-16 mutex name.
        let mutex = unsafe { CreateMutexW(ptr::null(), 0, mutex_name.as_ptr()) };
        if mutex.is_null() {
            return None;
        }
        // SAFETY: Wait on valid kernel mutex handle on the worker thread.
        let wait = unsafe { WaitForSingleObject(mutex, 500) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(Self { mutex })
        } else {
            // SAFETY: Close handle if timed out without acquiring ownership.
            unsafe {
                CloseHandle(mutex);
            }
            None
        }
    }
}

impl Drop for StreamLock {
    fn drop(&mut self) {
        if !self.mutex.is_null() {
            // SAFETY: Released on the exact same OS thread that acquired `self.mutex`.
            unsafe {
                ReleaseMutex(self.mutex);
                CloseHandle(self.mutex);
            }
        }
    }
}
