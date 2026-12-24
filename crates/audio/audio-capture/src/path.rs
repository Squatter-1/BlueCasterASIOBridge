//! The audio path of a session that captures at the rate its encoder needs:
//! the source opened at that rate, the encode thread behind it, and the
//! order they start and stop in ([`CapturePath`]). The LE Audio streams,
//! the broadcasts and the hearing aids use it.
//!
//! Nobody opens the source again while such a session runs. The A2DP
//! session does that ([`crate::supervise`]), restarts its pipeline on a new
//! format and falls back to another source, so it is not one of these.
//!
//! What the session knows and this crate does not (the test signal the user
//! chose, the developer overrides of the capture options) comes in through
//! [`PathHost`]. The encode thread is the caller's ([`Encode`]): this crate
//! knows no encoder.

use crate::request::SourceRequest;
use crate::{Capture, CaptureOptions, Format, Running, Sink, Source};

/// What a [`CapturePath`] asks the session around it, once at its start
pub trait PathHost {
    /// What a stream of the test tone captures: the tone or a test signal
    fn tone(&self) -> Source;
    /// The capture options at `rate` Hz
    fn options(&self, rate: u32, fill_silence: bool) -> CaptureOptions;
}

/// The encode thread at the end of a [`CapturePath`]
pub struct Encode<P> {
    pub thread: P,
    /// Its end that takes the captured audio
    pub input: Box<dyn Sink>,
    /// Ends the thread and waits for that
    pub stop: fn(P),
}

/// The capture source for `source` (application capture is not
/// supported with LE Audio: error.le_audio_capture before this)
fn capture_source(source: &SourceRequest, host: &dyn PathHost) -> Result<Source, String> {
    match source {
        SourceRequest::TestTone => Ok(host.tone()),
        SourceRequest::Received => Ok(Source::Received),
        SourceRequest::PcLink => Ok(Source::PcLink),
        SourceRequest::SystemLoopback => Ok(Source::SystemLoopback),
        SourceRequest::VirtualDevice { id, .. } if !id.is_empty() => Ok(Source::RenderDevice { id: id.clone() }),
        SourceRequest::VirtualDevice { .. } => Err("no virtual device selected".into()),
        SourceRequest::OutputDevice { id, .. } if !id.is_empty() => Ok(Source::RenderDevice { id: id.clone() }),
        SourceRequest::OutputDevice { .. } => Err("no output device selected".into()),
        SourceRequest::InputDevice { id, .. } if !id.is_empty() => Ok(Source::CaptureDevice { id: id.clone() }),
        SourceRequest::InputDevice { .. } => Err("no recording device selected".into()),
        SourceRequest::Application { .. } => Err("application capture is not supported with LE Audio".into()),
        SourceRequest::AsioBridge => Err("ASIO Bridge is not supported with LE Audio".into()),
    }
}

/// A capture running into its encode thread; both end when it is dropped
pub struct CapturePath<P> {
    capture: Option<Running>,
    pipeline: Option<P>,
    stop_pipeline: fn(P),
    format: Format,
    channel_mask: u32,
}

impl<P> CapturePath<P> {
    /// Opens `source` at `rate` (WASAPI converts to it), starts the encode
    /// thread for the format and speakers (dwChannelMask) it delivers with
    /// `encode`, then the capture into it
    pub fn start(
        source: &SourceRequest,
        rate: u32,
        host: &dyn PathHost,
        encode: impl FnOnce(Format, u32) -> Result<Encode<P>, String>,
    ) -> Result<CapturePath<P>, String> {
        let options = host.options(rate, !matches!(source, SourceRequest::TestTone));
        let capture = Capture::open(&capture_source(source, host)?, &options).map_err(|e| e.to_string())?;
        let (format, channel_mask) = (capture.format(), capture.channel_mask());
        let Encode { thread, input, stop } = encode(format, channel_mask)?;
        match capture.start(input) {
            Ok(r) => {
                Ok(CapturePath { capture: Some(r), pipeline: Some(thread), stop_pipeline: stop, format, channel_mask })
            }
            Err(e) => {
                stop(thread);
                Err(e.to_string())
            }
        }
    }

    /// The captured format
    pub fn format(&self) -> Format {
        self.format
    }

    /// The captured speakers (dwChannelMask)
    pub fn channel_mask(&self) -> u32 {
        self.channel_mask
    }

    /// The capture; None once stopped
    pub fn running(&self) -> Option<&Running> {
        self.capture.as_ref()
    }

    /// The encode thread; None once stopped
    pub fn pipeline(&self) -> Option<&P> {
        self.pipeline.as_ref()
    }

    /// Producer first, then the encode thread
    pub fn stop(&mut self) {
        if let Some(c) = self.capture.take() {
            c.stop();
        }
        if let Some(p) = self.pipeline.take() {
            (self.stop_pipeline)(p);
        }
    }
}

impl<P> Drop for CapturePath<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tone;

    impl PathHost for Tone {
        fn tone(&self) -> Source {
            Source::TestTone
        }

        fn options(&self, _rate: u32, _fill_silence: bool) -> CaptureOptions {
            CaptureOptions::default()
        }
    }

    #[test]
    fn app_capture_has_no_le_source() {
        assert!(capture_source(&SourceRequest::Application { exe: "x.exe".into() }, &Tone).is_err());
        assert!(
            capture_source(
                &SourceRequest::VirtualDevice { id: String::new(), name: String::new(), auto_switch: false },
                &Tone
            )
            .is_err()
        );
        assert!(matches!(capture_source(&SourceRequest::TestTone, &Tone), Ok(Source::TestTone)));
        assert_eq!(
            capture_source(
                &SourceRequest::OutputDevice { id: "{speakers}".into(), name: String::new(), auto_switch: true },
                &Tone
            )
            .unwrap(),
            Source::RenderDevice { id: "{speakers}".into() }
        );
    }
}
