#![allow(non_snake_case)]

mod asio_abi;
mod shm_ring;

use std::ffi::{c_char, c_double, c_long, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use asio_abi::*;
use shm_ring::{ShmBridge, StreamLock};
use windows_sys::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_NOINTERFACE,
    E_OUTOFMEMORY, E_POINTER, FILETIME, HANDLE, HINSTANCE, HWND, MAX_PATH, S_FALSE, S_OK,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateWaitableTimerExW,
    GetCurrentThread, SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_TIME_CRITICAL,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
use windows_sys::core::BOOL;

// {42434153-494F-4252-4944-474530303031} ("BCASIOBRIDGE0001")
const CLSID_ASIO_BRIDGE: GUID = GUID {
    data1: 0x4243_4153,
    data2: 0x494F,
    data3: 0x4252,
    data4: [0x49, 0x44, 0x47, 0x45, 0x30, 0x30, 0x30, 0x31],
};
const CLSID_STR: &str = "{42434153-494F-4252-4944-474530303031}";
const DRIVER_DESC: &str = "BlueCaster ASIO Bridge";

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_ICLASS_FACTORY: GUID = GUID {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const TIMER_ALL_ACCESS: u32 = 0x001F_0003;

static OBJECT_COUNT: AtomicU32 = AtomicU32::new(0);
static LOCK_COUNT: AtomicU32 = AtomicU32::new(0);
static DLL_INSTANCE: AtomicU64 = AtomicU64::new(0);

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn write_c_str(dst: *mut c_char, max_len: usize, text: &str) {
    if dst.is_null() || max_len == 0 {
        return;
    }
    let bytes = text.as_bytes();
    let copy_len = bytes.len().min(max_len - 1);
    // SAFETY: Caller provides a valid buffer of at least `max_len` bytes per Steinberg ASIO spec.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, copy_len);
        *dst.add(copy_len) = 0;
    }
}

fn now_100ns() -> i64 {
    let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    // SAFETY: Valid pointer to stack-allocated `FILETIME`.
    unsafe {
        GetSystemTimePreciseAsFileTime(&mut ft);
    }
    (((u64::from(ft.dwHighDateTime)) << 32) | u64::from(ft.dwLowDateTime)) as i64
}

struct WorkerControl {
    stop: AtomicBool,
    sample_pos: AtomicU64,
    timestamp_100ns: AtomicU64,
    last_error: Mutex<String>,
    keep_alive_lsb: AtomicBool,
}

impl WorkerControl {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            sample_pos: AtomicU64::new(0),
            timestamp_100ns: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
            keep_alive_lsb: AtomicBool::new(false),
        }
    }

    fn set_error(&self, msg: &str) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = msg.to_string();
        }
    }
}
struct ActiveBuffers {
    buffer_size: usize,
    // Planar buffers: [ch0_buf0, ch0_buf1, ch1_buf0, ch1_buf1]
    planar: Arc<Vec<Vec<i32>>>,
    callbacks: ASIOCallbacks,
    supports_time_info: bool,
}

struct DriverState {
    sys_hwnd: isize,
    sample_rate: u32,
    shm: Option<ShmBridge>,
    buffers: Option<ActiveBuffers>,
    worker: Option<JoinHandle<()>>,
    control: Arc<WorkerControl>,
}

#[repr(C)]
struct AsioBridgeDriver {
    vtbl: *const IAsioVtbl,
    ref_count: AtomicU32,
    state: Mutex<DriverState>,
}

static ASIO_VTBL: IAsioVtbl = IAsioVtbl {
    query_interface: driver_query_interface,
    add_ref: driver_add_ref,
    release: driver_release,
    init: driver_init,
    get_driver_name: driver_get_driver_name,
    get_driver_version: driver_get_driver_version,
    get_error_message: driver_get_error_message,
    start: driver_start,
    stop: driver_stop,
    get_channels: driver_get_channels,
    get_latencies: driver_get_latencies,
    get_buffer_size: driver_get_buffer_size,
    can_sample_rate: driver_can_sample_rate,
    get_sample_rate: driver_get_sample_rate,
    set_sample_rate: driver_set_sample_rate,
    get_clock_sources: driver_get_clock_sources,
    set_clock_source: driver_set_clock_source,
    get_sample_position: driver_get_sample_position,
    get_channel_info: driver_get_channel_info,
    create_buffers: driver_create_buffers,
    dispose_buffers: driver_dispose_buffers,
    control_panel: driver_control_panel,
    future: driver_future,
    output_ready: driver_output_ready,
};

impl AsioBridgeDriver {
    fn new() -> *mut Self {
        let shm = ShmBridge::open().ok();
        let initial_rate = shm.as_ref().map_or(48_000, ShmBridge::codec_sample_rate);
        let obj = Box::new(Self {
            vtbl: &ASIO_VTBL,
            ref_count: AtomicU32::new(1),
            state: Mutex::new(DriverState {
                sys_hwnd: 0,
                sample_rate: initial_rate,
                shm,
                buffers: None,
                worker: None,
                control: Arc::new(WorkerControl::new()),
            }),
        });
        OBJECT_COUNT.fetch_add(1, Ordering::AcqRel);
        Box::into_raw(obj)
    }

    /// SAFETY: `this` must be a valid non-null pointer to `AsioBridgeDriver`.
    unsafe fn from_raw<'a>(this: *mut c_void) -> &'a Self {
        // SAFETY: Caller guarantees `this` points to a live `AsioBridgeDriver`.
        unsafe { &*(this as *const Self) }
    }
}

fn stop_worker_locked(state: &mut DriverState) {
    state.control.stop.store(true, Ordering::Release);
    // Detach handle without blocking host COM thread (avoids cross-process deadlock with ASIOhost64.exe)
    let _ = state.worker.take();
}

unsafe extern "system" fn driver_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` is checked non-null.
    unsafe {
        *ppv = ptr::null_mut();
    }
    if this.is_null() || riid.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `riid` is checked non-null.
    let iid = unsafe { &*riid };
    if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &CLSID_ASIO_BRIDGE) {
        // SAFETY: `this` is a valid `AsioBridgeDriver` instance.
        unsafe {
            *ppv = this;
            driver_add_ref(this);
        }
        return S_OK;
    }
    E_NOINTERFACE
}

unsafe extern "system" fn driver_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    drv.ref_count.fetch_add(1, Ordering::AcqRel) + 1
}
unsafe extern "system" fn driver_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let prev = drv.ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        let worker = if let Ok(mut state) = drv.state.lock() {
            state.control.stop.store(true, Ordering::Release);
            state.worker.take()
        } else {
            None
        };
        if let Some(h) = worker {
            let _ = h.join();
        }
        if let Ok(mut state) = drv.state.lock() {
            state.buffers = None;
            state.shm = None;
        }
        // SAFETY: Last COM reference dropped; reconstruct `Box` to free memory.
        unsafe {
            drop(Box::from_raw(this as *mut AsioBridgeDriver));
        }
        OBJECT_COUNT.fetch_sub(1, Ordering::AcqRel);
        return 0;
    }
    prev - 1
}

unsafe extern "system" fn driver_init(this: *mut c_void, sys_handle: *mut c_void) -> ASIOBool {
    if this.is_null() {
        return ASIO_FALSE;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(mut state) = drv.state.lock() else {
        return ASIO_FALSE;
    };
    state.sys_hwnd = sys_handle as isize;
    if state.shm.is_none() {
        match ShmBridge::open() {
            Ok(shm) => {
                state.sample_rate = shm.codec_sample_rate();
                state.shm = Some(shm);
            }
            Err(code) => {
                state.control.set_error(&format!(
                    "Failed to open BlueCaster Shared Memory (Win32 error {code})"
                ));
                return ASIO_FALSE;
            }
        }
    } else if let Some(shm) = &state.shm {
        state.sample_rate = shm.codec_sample_rate();
    }
    ASIO_TRUE
}

unsafe extern "system" fn driver_get_driver_name(_this: *mut c_void, name: *mut c_char) {
    write_c_str(name, 32, DRIVER_DESC);
}

unsafe extern "system" fn driver_get_driver_version(_this: *mut c_void) -> c_long {
    2
}

unsafe extern "system" fn driver_get_error_message(this: *mut c_void, string: *mut c_char) {
    if this.is_null() {
        write_c_str(string, 124, "Invalid driver instance");
        return;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    if let Ok(state) = drv.state.lock()
        && let Ok(err) = state.control.last_error.lock()
    {
        write_c_str(string, 124, &err);
    }
}

unsafe extern "system" fn driver_get_channels(
    _this: *mut c_void,
    num_input_channels: *mut c_long,
    num_output_channels: *mut c_long,
) -> ASIOError {
    if num_input_channels.is_null() || num_output_channels.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: Output pointers verified non-null.
    unsafe {
        *num_input_channels = 0;
        *num_output_channels = 2;
    }
    ASE_OK
}

unsafe extern "system" fn driver_get_latencies(
    this: *mut c_void,
    input_latency: *mut c_long,
    output_latency: *mut c_long,
) -> ASIOError {
    if this.is_null() || input_latency.is_null() || output_latency.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };
    let buf_frames = state
        .buffers
        .as_ref()
        .map_or((state.sample_rate / 100) as c_long, |b| b.buffer_size as c_long);
    let prefill_frames = ((state.sample_rate * 60) / 1000) as c_long;
    // SAFETY: Output pointers verified non-null.
    unsafe {
        *input_latency = 0;
        *output_latency = buf_frames + prefill_frames;
    }
    ASE_OK
}

unsafe extern "system" fn driver_get_buffer_size(
    this: *mut c_void,
    min_size: *mut c_long,
    max_size: *mut c_long,
    preferred_size: *mut c_long,
    granularity: *mut c_long,
) -> ASIOError {
    if this.is_null()
        || min_size.is_null()
        || max_size.is_null()
        || preferred_size.is_null()
        || granularity.is_null()
    {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let rate = drv.state.lock().map_or(48_000, |s| s.sample_rate);
    let pref = (rate / 100) as c_long;
    // SAFETY: Output pointers verified non-null.
    unsafe {
        *min_size = 256;
        *max_size = 4096;
        *preferred_size = pref;
        *granularity = 1;
    }
    ASE_OK
}
unsafe extern "system" fn driver_can_sample_rate(this: *mut c_void, sample_rate: c_double) -> ASIOError {
    if this.is_null() || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return ASE_NO_CLOCK;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(state) = drv.state.lock() else {
        return ASE_NO_CLOCK;
    };
    let active_rate = state.shm.as_ref().map_or(state.sample_rate, ShmBridge::codec_sample_rate);
    if (sample_rate - f64::from(active_rate)).abs() < 1.0 {
        ASE_OK
    } else {
        ASE_NO_CLOCK
    }
}

unsafe extern "system" fn driver_get_sample_rate(this: *mut c_void, sample_rate: *mut c_double) -> ASIOError {
    if this.is_null() || sample_rate.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(mut state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };
    if let Some(shm) = &state.shm {
        state.sample_rate = shm.codec_sample_rate();
    }
    // SAFETY: `sample_rate` pointer verified non-null.
    unsafe {
        *sample_rate = f64::from(state.sample_rate);
    }
    ASE_OK
}

unsafe extern "system" fn driver_set_sample_rate(this: *mut c_void, sample_rate: c_double) -> ASIOError {
    if this.is_null() || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return ASE_NO_CLOCK;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(mut state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };
    let active_rate = state.shm.as_ref().map_or(state.sample_rate, ShmBridge::codec_sample_rate);
    if (sample_rate - f64::from(active_rate)).abs() >= 1.0 {
        return ASE_NO_CLOCK;
    }
    state.sample_rate = active_rate;
    ASE_OK
}

unsafe extern "system" fn driver_get_clock_sources(
    _this: *mut c_void,
    clocks: *mut ASIOClockSource,
    num_sources: *mut c_long,
) -> ASIOError {
    if clocks.is_null() || num_sources.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `num_sources` and `clocks` point to host-allocated storage for at least 1 source.
    unsafe {
        if *num_sources >= 1 {
            let clk = &mut *clocks;
            clk.index = 0;
            clk.associated_channel = -1;
            clk.associated_group = -1;
            clk.is_current_source = ASIO_TRUE;
            write_c_str(clk.name.as_mut_ptr(), 32, "Host QPC / BlueCaster Codec");
        }
        *num_sources = 1;
    }
    ASE_OK
}

unsafe extern "system" fn driver_set_clock_source(_this: *mut c_void, reference: c_long) -> ASIOError {
    if reference == 0 { ASE_OK } else { ASE_INVALID_PARAMETER }
}

unsafe extern "system" fn driver_get_sample_position(
    this: *mut c_void,
    s_pos: *mut ASIOSamples,
    t_stamp: *mut ASIOTimeStamp,
) -> ASIOError {
    if this.is_null() || s_pos.is_null() || t_stamp.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };
    let pos = state.control.sample_pos.load(Ordering::Acquire);
    let ts = state.control.timestamp_100ns.load(Ordering::Acquire);
    // SAFETY: Output pointers verified non-null.
    unsafe {
        (*s_pos).hi = (pos >> 32) as u32;
        (*s_pos).lo = pos as u32;
        (*t_stamp).hi = (ts >> 32) as u32;
        (*t_stamp).lo = ts as u32;
    }
    ASE_OK
}

unsafe extern "system" fn driver_get_channel_info(_this: *mut c_void, info: *mut ASIOChannelInfo) -> ASIOError {
    if info.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `info` pointer verified non-null.
    let ch_info = unsafe { &mut *info };
    if ch_info.is_input != ASIO_FALSE || !(0..=1).contains(&ch_info.channel) {
        return ASE_INVALID_PARAMETER;
    }
    ch_info.is_active = ASIO_TRUE;
    ch_info.channel_group = 0;
    ch_info.sample_type = ASIOST_INT32_LSB;
    let label = if ch_info.channel == 0 { "BlueCaster Out L" } else { "BlueCaster Out R" };
    write_c_str(ch_info.name.as_mut_ptr(), 32, label);
    ASE_OK
}
unsafe extern "system" fn driver_create_buffers(
    this: *mut c_void,
    buffer_infos: *mut ASIOBufferInfo,
    num_channels: c_long,
    buffer_size: c_long,
    callbacks: *const ASIOCallbacks,
) -> ASIOError {
    if this.is_null()
        || buffer_infos.is_null()
        || callbacks.is_null()
        || !(1..=2).contains(&num_channels)
        || !(64..=16384).contains(&buffer_size)
    {
        return ASE_INVALID_PARAMETER;
    }

    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(mut state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };

    stop_worker_locked(&mut state);

    let bsize = buffer_size as usize;
    let mut planar_vec = vec![vec![0i32; bsize]; 4];

    for idx in 0..(num_channels as usize) {
        // SAFETY: `buffer_infos` has at least `num_channels` valid elements.
        let binfo = unsafe { &mut *buffer_infos.add(idx) };
        if binfo.is_input != ASIO_FALSE || !(0..=1).contains(&binfo.channel_num) {
            return ASE_INVALID_PARAMETER;
        }
        let ch = binfo.channel_num as usize;
        binfo.buffers[0] = planar_vec[ch * 2].as_mut_ptr() as *mut c_void;
        binfo.buffers[1] = planar_vec[ch * 2 + 1].as_mut_ptr() as *mut c_void;
    }
    let planar = Arc::new(planar_vec);

    // SAFETY: `callbacks` pointer verified non-null; copy host function pointers.
    let cb = unsafe { ptr::read(callbacks) };
    let supports_time_info = if let Some(msg_fn) = cb.asio_message {
        // SAFETY: Calling host `asioMessage` callback per Steinberg ASIO SDK.
        unsafe { msg_fn(K_ASIO_SUPPORTS_TIME_INFO, 0, ptr::null_mut(), ptr::null_mut()) == 1 }
    } else {
        false
    };

    state.buffers = Some(ActiveBuffers {
        buffer_size: bsize,
        planar,
        callbacks: cb,
        supports_time_info,
    });
    ASE_OK
}

unsafe extern "system" fn driver_dispose_buffers(this: *mut c_void) -> ASIOError {
    if this.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let worker = {
        let Ok(mut state) = drv.state.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        state.control.stop.store(true, Ordering::Release);
        state.worker.take()
    };
    if let Some(h) = worker {
        let _ = h.join();
    }
    if let Ok(mut state) = drv.state.lock() {
        state.buffers = None;
    }
    ASE_OK
}

unsafe extern "system" fn driver_start(this: *mut c_void) -> ASIOError {
    if this.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(mut state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };

    let (buffer_size, planar, callbacks, supports_time_info) = {
        let Some(bufs) = state.buffers.as_ref() else {
            return ASE_INVALID_MODE;
        };
        (
            bufs.buffer_size,
            bufs.planar.clone(),
            ASIOCallbacks {
                buffer_switch: bufs.callbacks.buffer_switch,
                sample_rate_did_change: bufs.callbacks.sample_rate_did_change,
                asio_message: bufs.callbacks.asio_message,
                buffer_switch_time_info: bufs.callbacks.buffer_switch_time_info,
            },
            bufs.supports_time_info,
        )
    };

    if state.shm.is_none() {
        let Ok(shm) = ShmBridge::open() else {
            return ASE_NOT_PRESENT;
        };
        state.shm = Some(shm);
    }

    let codec_rate = state.shm.as_ref().map_or(state.sample_rate, ShmBridge::codec_sample_rate);
    if codec_rate != state.sample_rate {
        if let Some(msg_fn) = callbacks.asio_message {
            // SAFETY: Calling host `asioMessage(kAsioResetRequest)` per ASIO SDK.
            unsafe {
                msg_fn(K_ASIO_RESET_REQUEST, 0, ptr::null_mut(), ptr::null_mut());
            }
        }
        return ASE_NO_CLOCK;
    }

    let Some(mut shm) = state.shm.take() else {
        return ASE_NOT_PRESENT;
    };

    let sample_rate = state.sample_rate;
    state.control.stop.store(false, Ordering::Release);
    state.control.sample_pos.store(0, Ordering::Release);
    let control = state.control.clone();
    let driver_addr = this as usize;

    let handle = thread::Builder::new()
        .name("asio-bridge-worker".into())
        .spawn(move || {
            // SAFETY: Elevate worker thread priority for low-jitter audio scheduling.
            unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }

            let Some(_stream_lock) = StreamLock::acquire() else {
                // SAFETY: `driver_addr` points to `AsioBridgeDriver` until `driver_release` joins this thread.
                let drv = unsafe { AsioBridgeDriver::from_raw(driver_addr as *mut c_void) };
                if let Ok(mut st) = drv.state.lock() {
                    st.shm = Some(shm);
                }
                return;
            };

            // SAFETY: Create high-resolution kernel waitable timer.
            let timer: HANDLE = unsafe {
                CreateWaitableTimerExW(
                    ptr::null(),
                    ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };

            let period_100ns = ((buffer_size as f64 / f64::from(sample_rate)) * 10_000_000.0).round() as i64;
            let mut db_idx: usize = 0;
            let mut total_samples: u64 = 0;

            shm.begin_stream(sample_rate);

            let mut next_due = now_100ns();
            while !control.stop.load(Ordering::Acquire) {
                let now_before_wait = now_100ns();
                let wait_100ns = next_due - now_before_wait;
                if wait_100ns > 0 && !timer.is_null() {
                    let rel_due = -wait_100ns;
                    // SAFETY: Negative `LARGE_INTEGER` arms exact relative wait in 100-ns QPC ticks.
                    unsafe {
                        if SetWaitableTimer(timer, &rel_due, 0, None, ptr::null(), 0) != 0 {
                            WaitForSingleObject(timer, 50);
                        }
                    }
                }

                if control.stop.load(Ordering::Acquire) {
                    break;
                }

                let actual = now_100ns();
                next_due += period_100ns;
                if next_due <= actual {
                    next_due = actual + period_100ns;
                }

                control.sample_pos.store(total_samples, Ordering::Release);
                control.timestamp_100ns.store(actual as u64, Ordering::Release);

                // Contract check: verify BlueCaster codec sample rate still matches stream rate
                let live_codec_rate = shm.codec_sample_rate();
                if live_codec_rate != sample_rate {
                    if let Some(msg_fn) = callbacks.asio_message {
                        // SAFETY: Notify host that codec sample rate changed.
                        unsafe {
                            msg_fn(K_ASIO_RESET_REQUEST, 0, ptr::null_mut(), ptr::null_mut());
                        }
                    }
                    break;
                }

                if supports_time_info && let Some(switch_ti) = callbacks.buffer_switch_time_info {
                    let mut ti = ASIOTime {
                        reserved: [0; 4],
                        time_info: ASIOTimeInfo {
                            speed: 1.0,
                            system_time: ASIOTimeStamp {
                                hi: (actual >> 32) as u32,
                                lo: actual as u32,
                            },
                            sample_position: ASIOSamples {
                                hi: (total_samples >> 32) as u32,
                                lo: total_samples as u32,
                            },
                            sample_rate: f64::from(sample_rate),
                            flags: 0x0F,
                            reserved: [0; 12],
                        },
                        time_code: ASIOTimeCode::default(),
                    };
                    // SAFETY: Calling host `bufferSwitchTimeInfo` with valid stack `ASIOTime`.
                    unsafe {
                        switch_ti(&mut ti, db_idx as c_long, ASIO_TRUE);
                    }
                } else if let Some(switch_fn) = callbacks.buffer_switch {
                    // SAFETY: Calling host `bufferSwitch` callback.
                    unsafe {
                        switch_fn(db_idx as c_long, ASIO_TRUE);
                    }
                }

                if control.stop.load(Ordering::Acquire) {
                    break;
                }

                let l_ptr = planar[db_idx].as_ptr();
                let r_ptr = planar[2 + db_idx].as_ptr();
                let keep_alive = control.keep_alive_lsb.load(Ordering::Relaxed);
                shm.write_planar_i32(l_ptr, r_ptr, buffer_size, keep_alive);

                total_samples += buffer_size as u64;
                db_idx ^= 1;
            }

            if !timer.is_null() {
                // SAFETY: Cancel and close valid kernel timer handle.
                unsafe {
                    CancelWaitableTimer(timer);
                    CloseHandle(timer);
                }
            }

            shm.end_stream();

            // SAFETY: `driver_addr` points to `AsioBridgeDriver` until `driver_release` joins this thread.
            let drv = unsafe { AsioBridgeDriver::from_raw(driver_addr as *mut c_void) };
            if let Ok(mut st) = drv.state.lock() {
                st.shm = Some(shm);
            }
        });

    match handle {
        Ok(h) => {
            state.worker = Some(h);
            ASE_OK
        }
        Err(_) => ASE_HW_MALFUNCTION,
    }
}
unsafe extern "system" fn driver_stop(this: *mut c_void) -> ASIOError {
    if this.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let Ok(state) = drv.state.lock() else {
        return ASE_HW_MALFUNCTION;
    };
    state.control.stop.store(true, Ordering::Release);
    ASE_OK
}

unsafe extern "system" fn driver_control_panel(this: *mut c_void) -> ASIOError {
    if this.is_null() {
        return ASE_INVALID_PARAMETER;
    }
    // SAFETY: `this` points to a valid `AsioBridgeDriver`.
    let drv = unsafe { AsioBridgeDriver::from_raw(this) };
    let (hwnd, status_text) = if let Ok(state) = drv.state.lock() {
        let info = if let Some(shm) = &state.shm {
            format!(
                "BlueCaster Core: {}\nActive Codec Grid: {} Hz / {}-bit\nASIO Session Rate: {} Hz\nRing In-Flight: {} frames\nBluetooth Queue Depth: {} packets\n\nMode: Bit-Transparent (Int32LSB -> Codec)",
                if shm.is_core_ready() {
                    "CONNECTED (Streaming)"
                } else {
                    "WAITING (Select 'ASIO Bridge' in BlueCaster)"
                },
                shm.codec_sample_rate(),
                shm.codec_bits(),
                state.sample_rate,
                shm.in_flight_frames(),
                shm.queue_depth(),
            )
        } else {
            format!(
                "BlueCaster Core: STREAMING ACTIVE\nASIO Session Rate: {} Hz\n\nMode: Bit-Transparent (Int32LSB -> Codec)",
                state.sample_rate,
            )
        };
        (state.sys_hwnd as HWND, info)
    } else {
        (ptr::null_mut(), "BlueCaster ASIO Bridge".to_string())
    };

    let title = wide_str("BlueCaster ASIO Bridge");
    let body = wide_str(&status_text);
    // SAFETY: Valid null-terminated UTF-16 strings passed to `MessageBoxW`.
    unsafe {
        MessageBoxW(hwnd, body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
    ASE_OK
}

unsafe extern "system" fn driver_future(_this: *mut c_void, _selector: c_long, _opt: *mut c_void) -> ASIOError {
    ASE_INVALID_PARAMETER
}

unsafe extern "system" fn driver_output_ready(_this: *mut c_void) -> ASIOError {
    ASE_OK
}

#[repr(C)]
struct ClassFactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> i32,
    lock_server: unsafe extern "system" fn(*mut c_void, BOOL) -> i32,
}

#[repr(C)]
struct ClassFactory {
    vtbl: *const ClassFactoryVtbl,
}

static FACTORY_VTBL: ClassFactoryVtbl = ClassFactoryVtbl {
    query_interface: factory_query_interface,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create_instance,
    lock_server: factory_lock_server,
};

// SAFETY: `ClassFactory` only holds a pointer to an immutable static vtable.
unsafe impl Sync for ClassFactory {}
static CLASS_FACTORY: ClassFactory = ClassFactory { vtbl: &FACTORY_VTBL };

unsafe extern "system" fn factory_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` verified non-null.
    unsafe {
        *ppv = ptr::null_mut();
    }
    if riid.is_null() {
        return E_NOINTERFACE;
    }
    // SAFETY: `riid` verified non-null.
    let iid = unsafe { &*riid };
    if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_ICLASS_FACTORY) {
        // SAFETY: `ppv` points to valid output slot.
        unsafe {
            *ppv = this;
        }
        return S_OK;
    }
    E_NOINTERFACE
}
unsafe extern "system" fn factory_add_ref(_this: *mut c_void) -> u32 {
    2
}

unsafe extern "system" fn factory_release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn factory_create_instance(
    _this: *mut c_void,
    punk_outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` verified non-null.
    unsafe {
        *ppv = ptr::null_mut();
    }
    if !punk_outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    let drv = AsioBridgeDriver::new() as *mut c_void;
    if drv.is_null() {
        return E_OUTOFMEMORY;
    }
    // SAFETY: `drv` is a newly allocated `AsioBridgeDriver` with `ref_count == 1`.
    let hr = unsafe { driver_query_interface(drv, riid, ppv) };
    // SAFETY: Balance initial `ref_count == 1` against `AddRef` inside `query_interface`.
    unsafe {
        driver_release(drv);
    }
    hr
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, f_lock: BOOL) -> i32 {
    if f_lock != 0 {
        LOCK_COUNT.fetch_add(1, Ordering::AcqRel);
    } else {
        LOCK_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
    S_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == 1 {
        DLL_INSTANCE.store(hinst as usize as u64, Ordering::Release);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` verified non-null.
    unsafe {
        *ppv = ptr::null_mut();
    }
    if rclsid.is_null() || riid.is_null() {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    // SAFETY: `rclsid` verified non-null.
    if !guid_eq(unsafe { &*rclsid }, &CLSID_ASIO_BRIDGE) {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory_ptr = &CLASS_FACTORY as *const ClassFactory as *mut c_void;
    // SAFETY: Delegate interface query to static `CLASS_FACTORY`.
    unsafe { factory_query_interface(factory_ptr, riid, ppv) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllCanUnloadNow() -> i32 {
    if OBJECT_COUNT.load(Ordering::Acquire) == 0 && LOCK_COUNT.load(Ordering::Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<(), i32> {
    let subkey_w = wide_str(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: Valid registry root and UTF-16 subkey string.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey_w.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(E_FAIL);
    }

    let val_w = value_name.map(wide_str);
    let data_w = wide_str(data);
    let data_bytes = (data_w.len() * 2) as u32;
    // SAFETY: `hkey` is open with `KEY_WRITE`, `data_w` is valid UTF-16.
    let write_status = unsafe {
        RegSetValueExW(
            hkey,
            val_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            0,
            REG_SZ,
            data_w.as_ptr() as *const u8,
            data_bytes,
        )
    };
    // SAFETY: Close valid registry key handle.
    unsafe {
        RegCloseKey(hkey);
    }
    if write_status == 0 { Ok(()) } else { Err(E_FAIL) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllRegisterServer() -> i32 {
    let hinst = DLL_INSTANCE.load(Ordering::Acquire) as usize as HINSTANCE;
    let mut path_buf = [0u16; MAX_PATH as usize];
    // SAFETY: Query module path for this DLL instance.
    let len = unsafe { GetModuleFileNameW(hinst, path_buf.as_mut_ptr(), MAX_PATH) } as usize;
    if len == 0 {
        return E_FAIL;
    }
    let dll_path = String::from_utf16_lossy(&path_buf[..len]);

    let clsid_key = format!(r"SOFTWARE\Classes\CLSID\{CLSID_STR}");
    let inproc_key = format!(r"SOFTWARE\Classes\CLSID\{CLSID_STR}\InprocServer32");
    let asio_key = format!(r"SOFTWARE\ASIO\{DRIVER_DESC}");

    if reg_set_sz(&clsid_key, None, DRIVER_DESC).is_err()
        || reg_set_sz(&inproc_key, None, &dll_path).is_err()
        || reg_set_sz(&inproc_key, Some("ThreadingModel"), "Both").is_err()
        || reg_set_sz(&asio_key, Some("CLSID"), CLSID_STR).is_err()
        || reg_set_sz(&asio_key, Some("Description"), DRIVER_DESC).is_err()
    {
        return E_FAIL;
    }
    S_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllUnregisterServer() -> i32 {
    let clsid_key = wide_str(&format!(r"SOFTWARE\Classes\CLSID\{CLSID_STR}"));
    let asio_key = wide_str(&format!(r"SOFTWARE\ASIO\{DRIVER_DESC}"));
    // SAFETY: Delete driver registry keys under HKLM.
    unsafe {
        RegDeleteTreeW(HKEY_LOCAL_MACHINE, clsid_key.as_ptr());
        RegDeleteTreeW(HKEY_LOCAL_MACHINE, asio_key.as_ptr());
    }
    S_OK
}
