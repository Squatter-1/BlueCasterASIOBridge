use std::sync::Arc;
use std::sync::atomic::Ordering;
use win_sys::shm::{Event, SharedMemory};

use crate::{CaptureError, EndReason, Format, SampleFormat, Shared, Sink};

pub const SHM_NAME: &str = r"Local\BlueCasterAsioBridge";
pub const DATA_EVENT_NAME: &str = r"Local\BlueCasterAsioEvent";
pub const MAGIC: u64 = 0x4243_4153_494F_0002; // "BCASIO\0\2" (frame-indexed)
pub const RING_BYTES: usize = 512 * 1024;

// Header words (64-bit atomics in first 512 bytes):
// Producer -> Core:
pub const W_MAGIC: usize = 0;
pub const W_RATE: usize = 1;
pub const W_CHANNELS: usize = 2;
pub const W_FORMAT: usize = 3; // 1 = I16, 2 = I32, 3 = F32
pub const W_GENERATION: usize = 4;
pub const W_WRITE_POS: usize = 5; // Monotonic frame counter

// Core -> Producer:
pub const W_READ_POS: usize = 6;    // Monotonic frame counter
pub const W_DEVICE_RATE: usize = 7; // Active codec sample rate (Hz)
pub const W_DEVICE_BITS: usize = 8; // Active codec bit depth (16/24)
pub const W_CORE_READY: usize = 9;  // 1 = stream active, 0 = stopped
pub const W_QUEUE_DEPTH: usize = 10; // Packets waiting in MediaSink

pub struct Opened {
    pub format: Format,
    shm: SharedMemory,
    data_event: Event,
    generation: u64,
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.shm.word(W_CORE_READY).store(0, Ordering::Release);
    }
}

pub fn publish_codec_format(sample_rate: u32, bits: u32) {
    if let Ok(shm) = open_or_create_shm() {
        shm.word(W_DEVICE_RATE).store(sample_rate as u64, Ordering::Release);
        shm.word(W_DEVICE_BITS).store(bits as u64, Ordering::Release);
    }
}

pub fn current_mix() -> Option<crate::MixFormat> {
    let shm = SharedMemory::open(SHM_NAME).ok()?;
    if shm.word(W_MAGIC).load(Ordering::Acquire) != MAGIC {
        return None;
    }
    let rate = shm.word(W_RATE).load(Ordering::Acquire) as u32;
    let channels = shm.word(W_CHANNELS).load(Ordering::Acquire) as u16;
    let fmt_code = shm.word(W_FORMAT).load(Ordering::Acquire);
    if !(8000..=384_000).contains(&rate) {
        return None;
    }
    let channels = if (1..=8).contains(&channels) { channels } else { 2 };
    let bits = match fmt_code {
        1 => 16,
        2 | 3 => 24,
        _ => 24,
    };
    Some(crate::MixFormat { rate, channels, bits })
}

fn open_or_create_shm() -> Result<SharedMemory, CaptureError> {
    SharedMemory::open(SHM_NAME)
        .or_else(|_| SharedMemory::create(SHM_NAME, SharedMemory::HEADER + RING_BYTES))
        .map_err(|e| CaptureError::Wasapi { context: "asio_bridge shm", message: e.to_string() })
}

fn open_or_create_event(name: &str, ctx: &'static str) -> Result<Event, CaptureError> {
    Event::open(name)
        .or_else(|_| Event::create(name))
        .map_err(|e| CaptureError::Wasapi { context: ctx, message: e.to_string() })
}

fn read_format(shm: &SharedMemory, fallback_rate: u32) -> (Format, u64) {
    let magic = shm.word(W_MAGIC).load(Ordering::Acquire);
    let generation = shm.word(W_GENERATION).load(Ordering::Acquire);
    if magic != MAGIC {
        return (Format { sample_rate: fallback_rate, channels: 2, sample_format: SampleFormat::I32 }, generation);
    }

    let rate = shm.word(W_RATE).load(Ordering::Acquire) as u32;
    let channels = shm.word(W_CHANNELS).load(Ordering::Acquire) as u16;
    let fmt_code = shm.word(W_FORMAT).load(Ordering::Acquire);

    let sample_rate = if (8000..=384_000).contains(&rate) { rate } else { fallback_rate };
    let channels = if (1..=8).contains(&channels) { channels } else { 2 };
    let sample_format = match fmt_code {
        1 => SampleFormat::I16,
        3 => SampleFormat::F32,
        _ => SampleFormat::I32,
    };

    (Format { sample_rate, channels, sample_format }, generation)
}

impl Opened {
    pub fn open(fallback_rate: u32) -> Result<Self, CaptureError> {
        let shm = open_or_create_shm()?;
        let data_event = open_or_create_event(DATA_EVENT_NAME, "asio_bridge data_event")?;
        let (format, generation) = read_format(&shm, fallback_rate);

        let write_pos = shm.word(W_WRITE_POS).load(Ordering::Acquire);
        shm.word(W_READ_POS).store(write_pos, Ordering::Release);
        shm.word(W_CORE_READY).store(1, Ordering::Release);

        Ok(Self { format, shm, data_event, generation })
    }

    pub(crate) fn run(self, mut sink: Box<dyn Sink>, shared: Arc<Shared>) {
        let _mmcss = crate::register_mmcss();
        let format = self.format;
        let bpf = format.bytes_per_frame();
        let ring_frames = (self.shm.data_len() / bpf) as u64;
        let ring_bytes = (ring_frames as usize) * bpf;
        let silence_frames = (format.sample_rate / 100) as usize;
        let max_chunk_frames = (65536 / bpf) as u64;
        let mut buf = vec![0u8; (max_chunk_frames as usize) * bpf];

        tracing::info!(
            "asio bridge: listening at {} Hz, {} ch, {:?} (ring: {} frames)",
            format.sample_rate,
            format.channels,
            format.sample_format,
            ring_frames
        );

        while !shared.stop.load(Ordering::Acquire) {
            self.shm.word(W_QUEUE_DEPTH).store(u64::from(sink.queue_depth()), Ordering::Release);
            let (cur_fmt, cur_gen) = read_format(&self.shm, format.sample_rate);
            if cur_fmt != format || cur_gen != self.generation {
                tracing::info!("asio bridge: format/generation changed ({format:?} -> {cur_fmt:?}), restarting pipeline");
                shared.end(EndReason::DeviceInvalidated);
                return;
            }

            let write_pos = self.shm.word(W_WRITE_POS).load(Ordering::Acquire);
            let read_pos = self.shm.word(W_READ_POS).load(Ordering::Acquire);
            let avail_frames = write_pos.saturating_sub(read_pos);

            if avail_frames > ring_frames {
                let skip_frames = avail_frames - (ring_frames / 2);
                self.shm.word(W_READ_POS).store(read_pos + skip_frames, Ordering::Release);
                continue;
            }

            if avail_frames > 0 {
                let frames_to_read = avail_frames.min(max_chunk_frames);
                let bytes_to_read = (frames_to_read as usize) * bpf;
                let byte_offset = ((read_pos % ring_frames) as usize) * bpf;
                let first_chunk = bytes_to_read.min(ring_bytes - byte_offset);

                self.shm.read(byte_offset, &mut buf[..first_chunk]);
                if first_chunk < bytes_to_read {
                    self.shm.read(0, &mut buf[first_chunk..bytes_to_read]);
                }

                self.shm.word(W_READ_POS).store(read_pos + frames_to_read, Ordering::Release);

                let frames = frames_to_read as usize;
                sink.audio(&buf[..bytes_to_read], frames, format);
                shared.frames.fetch_add(frames as u64, Ordering::Relaxed);
            } else if !self.data_event.wait(10) {
                let magic = self.shm.word(W_MAGIC).load(Ordering::Acquire);
                if write_pos == 0 || magic != MAGIC {
                    sink.silence(silence_frames, format);
                    shared.silence_frames.fetch_add(silence_frames as u64, Ordering::Relaxed);
                    shared.filled_frames.fetch_add(silence_frames as u64, Ordering::Relaxed);
                }
            }
        }
    }
}
