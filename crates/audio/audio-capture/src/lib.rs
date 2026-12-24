//! Audio sources for BlueCaster: WASAPI loopback of the default output device
//! or a chosen one (virtual or output device mode), per-application loopback, and the
//! test tone; plus the device list, endpoint volume and app list the UI and
//! core need around them (the device functions, the mixer and
//! [`CaptureError`] come from audio-devices and are re-exported here).
//!
//! Port of v1's wasapi_capture, audio_device_enum, app_audio, test_tone and
//! capture_mode. The sources deliver audio in their native format
//! ([`Format`]: F32, I16 or I32, any channel count) on a capture thread
//! running at MMCSS "Audio" priority; the pipeline converts and downmixes.
//! All `unsafe` Win32/COM code lives in `win-sys` or the `wasapi` crate.
//!
//! What captures from a device or an app is one module per system with the
//! same functions (`loopback`, `apps`, `thread_priority`; `src/windows/` and
//! `src/portable/` for every other system). The portable one opens nothing
//! ([`CaptureError::Unsupported`]); the generated and received sources work.

#![forbid(unsafe_code)]
// The code around the devices is shared; only a device backend calls some of
// it, and so far only Windows has one. A system that gets one leaves this.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg_attr(windows, path = "windows/apps.rs")]
#[cfg_attr(not(windows), path = "portable/apps.rs")]
mod apps;
mod audio_app;
mod format;
mod gaps;
#[cfg_attr(windows, path = "windows/loopback.rs")]
#[cfg_attr(not(windows), path = "portable/loopback.rs")]
mod loopback;
pub mod path;
pub mod received;
pub mod asio_bridge;
mod remote;
pub mod request;
mod silence;
pub mod supervise;
mod target;
#[cfg_attr(windows, path = "windows/thread_priority.rs")]
#[cfg_attr(not(windows), path = "portable/thread_priority.rs")]
mod thread_priority;
mod tone;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

#[cfg(windows)]
pub use apps::{APP_CAPTURE_MIN_BUILD, windows_build};
pub use apps::{app_capture_supported, audio_apps, find_process, process_exited};
pub use audio_app::AudioApp;
pub use audio_devices::{
    CaptureError, DeviceInfo, EndpointRole, EndpointVolume, MixFormat, MixerApp, SYSTEM_SOUNDS, capture_devices,
    default_capture_device, default_render_device, mic_capture_active, mic_recorders, mix_format, mix_rate, mixer_apps,
    paired_capture_device, render_devices, set_default_capture_device, set_default_render_device, set_mixer_app,
};
pub use format::{DEFAULT_RATE, Format, SampleFormat};
pub use remote::{
    AgentChannel, CAPTURE_RING_BYTES, CaptureAgent, CaptureWireError, CaptureWorker, Link, capture_agent_in_use,
    generate_in_agent, use_capture_agent, valid_channel,
};
pub use test_signal as signal;
pub use tone::RIGHT_HZ as TEST_TONE_RIGHT_HZ;
pub use tone::{AMPLITUDE as TEST_TONE_AMPLITUDE, LEFT_HZ as TEST_TONE_LEFT_HZ};
pub use tone::{QUAD_HZ as TEST_TONE_QUAD_HZ, set_quad as set_test_tone_quad};

use format::STEREO_MASK;
use target::Target;
pub(crate) use thread_priority::register_mmcss;

/// Where the audio comes from (v1 CaptureMode, plus the test tone)
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Source {
    /// Loopback of the default render device (Console role), as it is when
    /// the capture is opened. A later change of the default device is not
    /// followed; reopen to follow it.
    SystemLoopback,
    /// Loopback of this render endpoint (virtual or output device mode)
    RenderDevice { id: String },
    /// Process loopback of this process and its child processes
    /// ([`app_capture_supported`]). Float stereo at the requested
    /// rate (48 kHz by default), converted by Windows.
    Application { process_id: u32 },
    /// This capture endpoint (a microphone, line in or a cable's recording
    /// side), recorded as it is: Windows' recording level is in the audio
    CaptureDevice { id: String },
    /// 1 kHz left / 1.5 kHz right, amplitude 0.5, f32 stereo, 10 ms blocks,
    /// paced in real time (48 kHz unless a rate is given)
    TestTone,
    /// A test signal ([`signal::Signal`] in its text form) in place of the
    /// tone, delivered the same way
    Signal { text: String },
    /// Bluetooth receive (developer mode): what the A2DP sink tool decodes
    /// ([`received`]), f32 stereo at the requested rate, 10 ms blocks,
    /// silence while nothing comes. Always opened in this process.
    Received,
    /// PC audio link (developer mode): what the first PC sending to this
    /// one sends ([`received::Origin::PcLink`]), delivered as
    /// [`Source::Received`]. Always opened in this process.
    PcLink,
    /// ASIO Bridge (bit-transparent ring buffer from Shared Memory)
    AsioBridge,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaptureOptions {
    /// Capture at this rate instead of the device's mix rate (WASAPI
    /// resamples); for Application capture and the test tone, their rate.
    /// None = the device rate, or 48 kHz where there is none.
    pub preferred_rate: Option<u32>,
    /// Deliver silence ([`Sink::silence`]) while a loopback source plays
    /// nothing, so the stream keeps flowing. Without it a silent device
    /// delivers nothing at all.
    pub fill_silence: bool,
    /// A recording device as it is: a raw stream, past Windows' processing
    /// (noise suppression, levelling), where the device allows it. For
    /// measurements.
    #[serde(default)]
    pub raw: bool,
    /// The silence fill runs half a device period behind (developer mode):
    /// the first packet after a silent stretch holds the period before it,
    /// which a fill up to the moment has covered already
    #[serde(default)]
    pub silence_behind: bool,
    /// A recording device at the shortest period its driver offers in
    /// shared mode (developer mode), where Windows need not convert the
    /// format; the usual 10 ms otherwise. Loopback keeps 10 ms whatever is
    /// asked: Windows refuses a shorter one for it.
    #[serde(default)]
    pub low_latency: bool,
}

/// Receives the audio. Called on the capture thread, which runs at MMCSS
/// "Audio" priority: must be cheap (it copies into a lock-free ring) and
/// must not block.
pub trait Sink: Send + 'static {
    /// Captured audio: `frames` frames of `format`, interleaved
    fn audio(&mut self, data: &[u8], frames: usize, format: Format);
    /// `frames` frames of silence the source synthesised because nothing was
    /// playing (only with fill_silence). Separate so the caller can tell real
    /// audio from fill (AVRCP playback status uses "audio arrives = playing").
    fn silence(&mut self, frames: usize, format: Format);
    /// Windows reported a gap in the captured audio (a data discontinuity,
    /// not the expected ones right after the start), before the packet that
    /// follows it. `lost_frames`: how much audio the gap took, when the
    /// device position tells (None: not known).
    fn discontinuity(&mut self, lost_frames: Option<u64>) {
        let _ = lost_frames;
    }
    /// Packets currently waiting in the downstream media sink queue.
    fn queue_depth(&self) -> u32 {
        0
    }
}

/// Why a running capture ended on its own (see [`Running::ended`])
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The device was removed or disabled, or its format changed
    /// (AUDCLNT_E_DEVICE_INVALIDATED)
    DeviceInvalidated,
    /// The captured application exited
    ProcessExited,
    /// The Windows audio service stopped (AUDCLNT_E_SERVICE_NOT_RUNNING)
    ServiceStopped,
    /// Another capture error (HRESULT, 0 if none)
    Error(u32),
    /// The sink panicked
    Panicked,
    /// The session agent that ran the source was lost (see
    /// [`use_capture_agent`]); opening the source again uses the next one
    AgentLost,
}

/// State shared between a capture thread and its [`Running`]
#[derive(Debug, Default)]
pub(crate) struct Shared {
    stop: AtomicBool,
    ended: AtomicBool,
    end_reason: OnceLock<EndReason>,
    frames: AtomicU64,
    silence_frames: AtomicU64,
    discontinuities: AtomicU64,
    /// Frames lost in those discontinuities, where the device position told
    lost_frames: AtomicU64,
    /// Of `silence_frames`: what the silence fill added because no packet
    /// came (not the packets the engine flagged as silent)
    filled_frames: AtomicU64,
    /// Longest wait between two captured packets since the owner last
    /// took it (µs)
    packet_gap_us: AtomicU64,
    /// The audio one packet of the source holds (µs; 0 = not known yet)
    period_us: AtomicU64,
}

impl Shared {
    fn end(&self, reason: EndReason) {
        let _ = self.end_reason.set(reason);
        self.ended.store(true, Ordering::Release);
    }
}

/// Marks the capture as ended if its thread unwinds (a panicking sink), so
/// the owner notices instead of waiting for audio that never comes
struct PanicGuard(Arc<Shared>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.end(EndReason::Panicked);
        }
    }
}

enum Backend {
    Loopback(loopback::Opened),
    /// The test tone, or a test signal in its place
    Tone(Option<signal::Signal>),
    /// Opened in the session agent (another process)
    Remote(Box<dyn AgentChannel>),
    /// Bluetooth receive, or the PC audio link
    Received(received::Origin),
    AsioBridge(asio_bridge::Opened),
}

/// An opened source, not started yet: the format is known, nothing is
/// delivered. Dropping it closes the source.
pub struct Capture {
    format: Format,
    channel_mask: u32,
    backend: Option<Backend>,
}

/// Whether `source` always opens in this process, even with a session agent
/// installed: the received audio is decoded here, and the test tone and the
/// measurement signals are generated here. A service without a signed-in
/// user can then still play them. Tests can send the generated ones
/// through the agent (`generated_in_agent`, [`generate_in_agent`]).
fn opens_here(source: &Source, generated_in_agent: bool) -> bool {
    match source {
        Source::Received | Source::PcLink | Source::AsioBridge => true,
        Source::TestTone | Source::Signal { .. } => !generated_in_agent,
        _ => false,
    }
}

impl Capture {
    /// Opens `source`: in the session agent once one is installed
    /// ([`use_capture_agent`]), else in this process
    pub fn open(source: &Source, options: &CaptureOptions) -> Result<Capture, CaptureError> {
        if let Some(agent) = remote::agent().filter(|_| !opens_here(source, remote::generated_in_agent())) {
            let (format, channel_mask, channel) = agent.open(source, options)?;
            return Ok(Capture { format, channel_mask, backend: Some(Backend::Remote(channel)) });
        }
        Capture::open_local(source, options)
    }

    /// Opens `source` in this process, whether or not an agent is installed
    pub fn open_local(source: &Source, options: &CaptureOptions) -> Result<Capture, CaptureError> {
        let (format, channel_mask, backend) = match source {
            Source::SystemLoopback => {
                let o = loopback::Opened::open(Target::Device(None), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::RenderDevice { id } => {
                if id.is_empty() {
                    return Err(CaptureError::DeviceNotFound(String::new()));
                }
                let o = loopback::Opened::open(Target::Device(Some(id.clone())), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::Application { process_id } => {
                let o = loopback::Opened::open(Target::Process(*process_id), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::CaptureDevice { id } => {
                if id.is_empty() {
                    return Err(CaptureError::DeviceNotFound(String::new()));
                }
                let o = loopback::Opened::open(Target::Input(id.clone()), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::TestTone => {
                let rate = options.preferred_rate.filter(|&r| r >= 100).unwrap_or(DEFAULT_RATE);
                tracing::debug!("audio source: test tone, requested {:?}, using {rate} Hz", options.preferred_rate);
                let mask = if tone::quad() { tone::QUAD_MASK } else { STEREO_MASK };
                (tone::format(rate), mask, Backend::Tone(None))
            }
            Source::Signal { text } => {
                let s = signal::Signal::parse(text).map_err(CaptureError::Signal)?;
                let rate = options.preferred_rate.filter(|&r| r >= 1000).unwrap_or(DEFAULT_RATE);
                tracing::debug!(
                    "audio source: test signal {s}, requested {:?}, using {rate} Hz",
                    options.preferred_rate
                );
                let fmt = Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::F32 };
                (fmt, STEREO_MASK, Backend::Tone(Some(s)))
            }
            Source::Received | Source::PcLink => {
                let rate = options.preferred_rate.filter(|&r| r >= 8000).unwrap_or(DEFAULT_RATE);
                let origin = match source {
                    Source::PcLink => received::Origin::PcLink,
                    _ => received::Origin::Bluetooth,
                };
                (received::format(rate), STEREO_MASK, Backend::Received(origin))
            }
            Source::AsioBridge => {
                let rate = options.preferred_rate.filter(|&r| r >= 8000).unwrap_or(DEFAULT_RATE);
                let o = asio_bridge::Opened::open(rate)?;
                let mask = if o.format.channels == 1 { 0x4 } else { 0x3 };
                (o.format, mask, Backend::AsioBridge(o))
            }
        };
        Ok(Capture { format, channel_mask, backend: Some(backend) })
    }

    /// A source the session agent opened ([`CaptureAgent::open`]), not
    /// started yet. `channel_mask`: as [`Capture::channel_mask`].
    pub fn from_agent(format: Format, channel_mask: u32, channel: Box<dyn AgentChannel>) -> Capture {
        Capture { format, channel_mask, backend: Some(Backend::Remote(channel)) }
    }

    /// The format the source will deliver
    pub fn format(&self) -> Format {
        self.format
    }

    /// The speakers of the delivered channels, in their interleaved order
    /// (WAVEFORMATEXTENSIBLE dwChannelMask bits; 0 = not stated)
    pub fn channel_mask(&self) -> u32 {
        self.channel_mask
    }

    /// Start delivering to `sink` on the capture thread
    pub fn start(mut self, sink: Box<dyn Sink>) -> Result<Running, CaptureError> {
        let format = self.format;
        let (thread, shared) = match self.backend.take().expect("backend present until start") {
            Backend::Loopback(o) => o.start(sink)?,
            Backend::Remote(channel) => return remote::start(channel, format, sink),
            Backend::Tone(signal) => {
                let shared = Arc::new(Shared::default());
                let thread_shared = shared.clone();
                let rate = format.sample_rate;
                match &signal {
                    Some(s) => tracing::info!("audio source: test signal {s} at {rate} Hz"),
                    None => tracing::info!("audio source: test tone at {rate} Hz"),
                }
                let thread = thread::Builder::new()
                    .name("test-tone".into())
                    .spawn(move || {
                        let _guard = PanicGuard(thread_shared.clone());
                        tone::run(rate, signal, sink, thread_shared)
                    })
                    .map_err(|e| CaptureError::Thread(e.to_string()))?;
                (thread, shared)
            }
            Backend::Received(origin) => {
                let shared = Arc::new(Shared::default());
                let thread_shared = shared.clone();
                let rate = format.sample_rate;
                let name = match origin {
                    received::Origin::Bluetooth => "bt-receive",
                    received::Origin::PcLink => "pc-link-receive",
                };
                let thread = thread::Builder::new()
                    .name(name.into())
                    .spawn(move || {
                        let _guard = PanicGuard(thread_shared.clone());
                        received::run(origin, rate, sink, thread_shared)
                    })
                    .map_err(|e| CaptureError::Thread(e.to_string()))?;
                (thread, shared)
            }
            Backend::AsioBridge(o) => {
                let shared = Arc::new(Shared::default());
                let thread_shared = shared.clone();
                let thread = thread::Builder::new()
                    .name("asio-bridge".into())
                    .spawn(move || {
                        let _guard = PanicGuard(thread_shared.clone());
                        o.run(sink, thread_shared)
                    })
                    .map_err(|e| CaptureError::Thread(e.to_string()))?;
                (thread, shared)
            }
        };
        Ok(Running { format, shared, thread: Some(thread), remote: None })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(Backend::Loopback(o)) = self.backend.take() {
            o.close();
        }
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").field("format", &self.format).finish()
    }
}

/// A started source: the capture thread is delivering to the sink.
/// Dropping it (or [`Running::stop`]) stops the thread and joins it.
#[derive(Debug)]
pub struct Running {
    format: Format,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// The agent's channel, closed after the pump thread is joined
    remote: Option<Box<dyn AgentChannel>>,
}

impl Running {
    /// Stop and join the capture thread
    pub fn stop(self) {}

    /// The source went away (app exited, device removed/invalidated); the
    /// thread has finished and nothing more will be delivered
    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    /// Why it ended, once [`Running::ended`] is true
    pub fn end_reason(&self) -> Option<EndReason> {
        self.shared.end_reason.get().copied()
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Captured frames delivered through [`Sink::audio`] so far
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// Fill frames delivered through [`Sink::silence`] so far
    pub fn silence_frames(&self) -> u64 {
        self.shared.silence_frames.load(Ordering::Relaxed)
    }

    /// Gaps WASAPI reported in the captured audio (data discontinuities,
    /// not counting the expected ones right after the start). v1 logged
    /// these from the capture thread; here the owner reads and logs them.
    pub fn discontinuities(&self) -> u64 {
        self.shared.discontinuities.load(Ordering::Relaxed)
    }

    /// Frames lost in [`Running::discontinuities`], from the device
    /// position (only the ones where it is reliable)
    pub fn lost_frames(&self) -> u64 {
        self.shared.lost_frames.load(Ordering::Relaxed)
    }

    /// Of [`Running::silence_frames`]: the silence the fill added because
    /// no packet came for two periods (a loopback capture whose device
    /// plays nothing, or a capture thread held back)
    pub fn filled_frames(&self) -> u64 {
        self.shared.filled_frames.load(Ordering::Relaxed)
    }

    /// The longest wait between two captured packets since the last call
    /// (zero for the test tone, which has no packets)
    pub fn take_packet_gap(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.shared.packet_gap_us.swap(0, Ordering::Relaxed))
    }

    /// The audio one captured packet holds: what the capture adds to the
    /// latency at most. None where the source does not tell.
    pub fn period(&self) -> Option<std::time::Duration> {
        match self.shared.period_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(std::time::Duration::from_micros(us)),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let started = std::time::Instant::now();
            // The thread notices within one period (≤ 100 ms)
            let _ = t.join();
            tracing::debug!(
                "audio capture: thread joined in {} ms, ended {:?}",
                started.elapsed().as_millis(),
                self.shared.end_reason.get()
            );
        }
        // Then the agent's channel (its capture stops there)
        drop(self.remote.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Default)]
    struct Counts {
        frames: usize,
        silence: usize,
        calls: usize,
        first: Vec<u8>,
    }

    struct TestSink(Arc<Mutex<Counts>>);

    impl Sink for TestSink {
        fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
            assert_eq!(data.len(), frames * format.bytes_per_frame());
            let mut c = self.0.lock().unwrap();
            if c.calls == 0 {
                c.first = data.to_vec();
            }
            c.frames += frames;
            c.calls += 1;
        }
        fn silence(&mut self, frames: usize, _format: Format) {
            self.0.lock().unwrap().silence += frames;
        }
    }

    #[test]
    fn generated_and_received_sources_never_need_the_session_agent() {
        assert!(opens_here(&Source::TestTone, false));
        assert!(opens_here(&Source::Signal { text: "sweep".into() }, false));
        assert!(opens_here(&Source::Received, false));
        assert!(opens_here(&Source::PcLink, false));
        // What Windows plays is only reachable in the user's session
        assert!(!opens_here(&Source::SystemLoopback, false));
        assert!(!opens_here(&Source::RenderDevice { id: "x".into() }, false));
        assert!(!opens_here(&Source::CaptureDevice { id: "x".into() }, false));
        assert!(!opens_here(&Source::Application { process_id: 1 }, false));
    }

    #[test]
    fn tests_can_send_the_generated_sources_through_the_agent() {
        assert!(!opens_here(&Source::TestTone, true));
        assert!(!opens_here(&Source::Signal { text: "sweep".into() }, true));
        // The received audio is decoded here all the same
        assert!(opens_here(&Source::Received, true));
        assert!(opens_here(&Source::PcLink, true));
    }

    #[test]
    fn test_tone_runs_in_real_time() {
        let opts = CaptureOptions {
            preferred_rate: Some(44_100),
            fill_silence: false,
            raw: false,
            silence_behind: false,
            low_latency: false,
        };
        let cap = Capture::open(&Source::TestTone, &opts).unwrap();
        assert_eq!(cap.format(), Format { sample_rate: 44_100, channels: 2, sample_format: SampleFormat::F32 });
        let counts = Arc::new(Mutex::new(Counts::default()));
        let running = cap.start(Box::new(TestSink(counts.clone()))).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(!running.ended());
        let frames = running.frames();
        running.stop();
        let c = counts.lock().unwrap();
        // One more block may arrive between reading the counter and stopping
        assert!(c.frames as u64 == frames || c.frames as u64 == frames + 441, "{} vs {frames}", c.frames);
        // 10 ms blocks of 441 frames, about 50 of them in 500 ms
        assert_eq!(c.frames % 441, 0);
        assert!((40..=60).contains(&c.calls), "{} blocks", c.calls);
        assert_eq!(c.silence, 0);
        // The first sample pair is sin(0) = 0 on both channels
        assert_eq!(&c.first[..8], &[0u8; 8]);
    }

    #[test]
    fn handles_move_between_threads() {
        // core opens a source on one thread and owns it from another
        fn send<T: Send>() {}
        send::<Capture>();
        send::<Running>();
        send::<CaptureError>();
    }

    #[test]
    fn test_tone_default_rate() {
        let cap = Capture::open(&Source::TestTone, &CaptureOptions::default()).unwrap();
        assert_eq!(cap.format().sample_rate, 48_000);
    }

    #[test]
    fn empty_device_id_is_rejected() {
        let err = Capture::open(&Source::RenderDevice { id: String::new() }, &CaptureOptions::default()).unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)));
    }

    #[cfg(windows)]
    #[test]
    fn unknown_device_id_is_not_found() {
        let err = Capture::open(
            &Source::RenderDevice { id: "{0.0.0.00000000}.{00000000-0000-0000-0000-000000000000}".into() },
            &CaptureOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn a_recording_device_needs_a_recording_id() {
        let open = |id: &str| Capture::open(&Source::CaptureDevice { id: id.into() }, &CaptureOptions::default());
        assert!(matches!(open("").unwrap_err(), CaptureError::DeviceNotFound(_)));
        let err = open("{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}").unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
        // An output device is not recorded from
        if let Some(output) = default_render_device() {
            let err = open(&output).unwrap_err();
            assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn missing_process_is_reported() {
        // PIDs are multiples of 4; this one is never in use
        let err = Capture::open(&Source::Application { process_id: 3 }, &CaptureOptions::default()).unwrap_err();
        assert!(matches!(err, CaptureError::ProcessNotFound(3) | CaptureError::UnsupportedBuild(_)), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn application_capture_ends_when_the_app_exits() {
        if !app_capture_supported() {
            return;
        }
        // A process without audio: the capture delivers only silence fill,
        // and ends once the process is gone
        // CREATE_NO_WINDOW: no terminal window pops up on the desktop
        let mut child = std::os::windows::process::CommandExt::creation_flags(
            std::process::Command::new("cmd").args(["/C", "ping -n 2 127.0.0.1 >NUL"]),
            0x0800_0000,
        )
        .spawn()
        .unwrap();
        let opts = CaptureOptions {
            preferred_rate: Some(44_100),
            fill_silence: true,
            raw: false,
            silence_behind: false,
            low_latency: false,
        };
        let cap = Capture::open(&Source::Application { process_id: child.id() }, &opts).unwrap();
        assert_eq!(cap.format(), Format { sample_rate: 44_100, channels: 2, sample_format: SampleFormat::F32 });
        let counts = Arc::new(Mutex::new(Counts::default()));
        let running = cap.start(Box::new(TestSink(counts.clone()))).unwrap();
        child.wait().unwrap();
        // Windows reports the exit late on a busy machine
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !running.ended() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(running.ended());
        assert_eq!(running.end_reason(), Some(EndReason::ProcessExited));
        // Something flowed all along. (Process loopback delivers zero-filled
        // packets, not flagged silent, even for an app that plays nothing,
        // so they count as audio; the fill covers any gap.)
        let c = counts.lock().unwrap();
        assert!(c.frames + c.silence > 0);
        assert_eq!(c.silence as u64, running.silence_frames());
        assert_eq!(c.frames as u64, running.frames());
    }

    #[cfg(not(windows))]
    #[test]
    fn device_and_app_sources_are_not_supported_yet() {
        let id = "x".to_owned();
        for source in [
            Source::SystemLoopback,
            Source::RenderDevice { id: id.clone() },
            Source::CaptureDevice { id },
            Source::Application { process_id: 1 },
        ] {
            let err = Capture::open(&source, &CaptureOptions::default()).unwrap_err();
            assert!(matches!(err, CaptureError::Unsupported(_)), "{source:?}: {err}");
        }
        assert!(!app_capture_supported());
    }

    #[test]
    fn error_codes() {
        let e = CaptureError::windows("x", 0x8889_0004u32 as i32, "gone".into());
        assert_eq!(e.hresult(), Some(0x8889_0004));
        assert!(e.to_string().contains("0x88890004"));
        assert_eq!(CaptureError::NoDevice.hresult(), None);
    }
}
