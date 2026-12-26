#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_double, c_long, c_void};

pub type ASIOBool = c_long;
pub const ASIO_FALSE: ASIOBool = 0;
pub const ASIO_TRUE: ASIOBool = 1;

pub type ASIOError = c_long;
pub const ASE_OK: ASIOError = 0;
pub const ASE_SUCCESS: ASIOError = 0x3f48_47a0;
pub const ASE_NOT_PRESENT: ASIOError = -1000;
pub const ASE_HW_MALFUNCTION: ASIOError = -999;
pub const ASE_INVALID_PARAMETER: ASIOError = -998;
pub const ASE_INVALID_MODE: ASIOError = -997;
pub const ASE_SP_NOT_ADVANCING: ASIOError = -996;
pub const ASE_NO_CLOCK: ASIOError = -995;
pub const ASE_NO_MEMORY: ASIOError = -994;

pub type ASIOSampleType = c_long;
pub const ASIOST_INT32_LSB: ASIOSampleType = 18;

// Selectors for host callbacks (ASIOCallbacks::asioMessage)
pub const K_ASIO_SELECTOR_SUPPORTED: c_long = 1;
pub const K_ASIO_ENGINE_VERSION: c_long = 2;
pub const K_ASIO_RESET_REQUEST: c_long = 3;
pub const K_ASIO_BUFFER_SIZE_CHANGE: c_long = 4;
pub const K_ASIO_RESYNC_REQUEST: c_long = 5;
pub const K_ASIO_LATENCIES_CHANGED: c_long = 6;
pub const K_ASIO_SUPPORTS_TIME_INFO: c_long = 7;
pub const K_ASIO_SUPPORTS_TIME_CODE: c_long = 8;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ASIOSamples {
    pub hi: u32,
    pub lo: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ASIOTimeStamp {
    pub hi: u32,
    pub lo: u32,
}

#[repr(C)]
pub struct ASIOClockSource {
    pub index: c_long,
    pub associated_channel: c_long,
    pub associated_group: c_long,
    pub is_current_source: ASIOBool,
    pub name: [c_char; 32],
}

#[repr(C)]
pub struct ASIOChannelInfo {
    pub channel: c_long,
    pub is_input: ASIOBool,
    pub is_active: ASIOBool,
    pub channel_group: c_long,
    pub sample_type: ASIOSampleType,
    pub name: [c_char; 32],
}

#[repr(C)]
pub struct ASIOBufferInfo {
    pub is_input: ASIOBool,
    pub channel_num: c_long,
    pub buffers: [*mut c_void; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ASIOTimeInfo {
    pub speed: c_double,
    pub system_time: ASIOTimeStamp,
    pub sample_position: ASIOSamples,
    pub sample_rate: c_double,
    pub flags: u32,
    pub reserved: [c_char; 12],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ASIOTimeCode {
    pub speed: c_double,
    pub time_code_samples: ASIOSamples,
    pub flags: u32,
    pub future: [c_char; 64],
}

impl Default for ASIOTimeCode {
    fn default() -> Self {
        Self {
            speed: 0.0,
            time_code_samples: ASIOSamples::default(),
            flags: 0,
            future: [0; 64],
        }
    }
}

#[repr(C)]
pub struct ASIOTime {
    pub reserved: [c_long; 4],
    pub time_info: ASIOTimeInfo,
    pub time_code: ASIOTimeCode,
}

#[repr(C)]
pub struct ASIOCallbacks {
    pub buffer_switch: Option<unsafe extern "C" fn(double_buffer_index: c_long, direct_process: ASIOBool)>,
    pub sample_rate_did_change: Option<unsafe extern "C" fn(s_rate: c_double)>,
    pub asio_message: Option<
        unsafe extern "C" fn(
            selector: c_long,
            value: c_long,
            message: *mut c_void,
            opt: *mut c_double,
        ) -> c_long,
    >,
    pub buffer_switch_time_info: Option<
        unsafe extern "C" fn(
            params: *mut ASIOTime,
            double_buffer_index: c_long,
            direct_process: ASIOBool,
        ) -> *mut ASIOTime,
    >,
}

#[repr(C)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

#[repr(C)]
pub struct IAsioVtbl {
    // IUnknown
    pub query_interface: unsafe extern "system" fn(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32,
    pub add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub release: unsafe extern "system" fn(this: *mut c_void) -> u32,

    // IASIO (Steinberg ASIO SDK 2.3)
    pub init: unsafe extern "system" fn(this: *mut c_void, sys_handle: *mut c_void) -> ASIOBool,
    pub get_driver_name: unsafe extern "system" fn(this: *mut c_void, name: *mut c_char),
    pub get_driver_version: unsafe extern "system" fn(this: *mut c_void) -> c_long,
    pub get_error_message: unsafe extern "system" fn(this: *mut c_void, string: *mut c_char),
    pub start: unsafe extern "system" fn(this: *mut c_void) -> ASIOError,
    pub stop: unsafe extern "system" fn(this: *mut c_void) -> ASIOError,
    pub get_channels: unsafe extern "system" fn(
        this: *mut c_void,
        num_input_channels: *mut c_long,
        num_output_channels: *mut c_long,
    ) -> ASIOError,
    pub get_latencies: unsafe extern "system" fn(
        this: *mut c_void,
        input_latency: *mut c_long,
        output_latency: *mut c_long,
    ) -> ASIOError,
    pub get_buffer_size: unsafe extern "system" fn(
        this: *mut c_void,
        min_size: *mut c_long,
        max_size: *mut c_long,
        preferred_size: *mut c_long,
        granularity: *mut c_long,
    ) -> ASIOError,
    pub can_sample_rate: unsafe extern "system" fn(this: *mut c_void, sample_rate: c_double) -> ASIOError,
    pub get_sample_rate: unsafe extern "system" fn(this: *mut c_void, sample_rate: *mut c_double) -> ASIOError,
    pub set_sample_rate: unsafe extern "system" fn(this: *mut c_void, sample_rate: c_double) -> ASIOError,
    pub get_clock_sources: unsafe extern "system" fn(
        this: *mut c_void,
        clocks: *mut ASIOClockSource,
        num_sources: *mut c_long,
    ) -> ASIOError,
    pub set_clock_source: unsafe extern "system" fn(this: *mut c_void, reference: c_long) -> ASIOError,
    pub get_sample_position: unsafe extern "system" fn(
        this: *mut c_void,
        s_pos: *mut ASIOSamples,
        t_stamp: *mut ASIOTimeStamp,
    ) -> ASIOError,
    pub get_channel_info: unsafe extern "system" fn(this: *mut c_void, info: *mut ASIOChannelInfo) -> ASIOError,
    pub create_buffers: unsafe extern "system" fn(
        this: *mut c_void,
        buffer_infos: *mut ASIOBufferInfo,
        num_channels: c_long,
        buffer_size: c_long,
        callbacks: *const ASIOCallbacks,
    ) -> ASIOError,
    pub dispose_buffers: unsafe extern "system" fn(this: *mut c_void) -> ASIOError,
    pub control_panel: unsafe extern "system" fn(this: *mut c_void) -> ASIOError,
    pub future: unsafe extern "system" fn(this: *mut c_void, selector: c_long, opt: *mut c_void) -> ASIOError,
    pub output_ready: unsafe extern "system" fn(this: *mut c_void) -> ASIOError,
}
