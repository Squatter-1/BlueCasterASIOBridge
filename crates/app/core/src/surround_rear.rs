//! 5.1 on two adapters (developer mode, layout `single_5_1_pair`): the
//! BT600 takes no BIG of six BIS, so the rear and the subwoofer go out as a
//! broadcast of their own ("<name> Rear", [`SingleMode::SurroundRear`]) on
//! the second adapter, from the assistants' process there
//! ([`crate::assist_child`]), and the core sends the front ("<name> Front",
//! [`SingleMode::SurroundFront`]) on its own once the rear is up.
//!
//! The rear's process captures the same source and mixes it with the same
//! settings as the core (the matrix mixer's six outputs, of which it sends
//! the rear and the subwoofer): the core tells it the mixer and the
//! broadcast's volume as they change. Each adapter's assistants tell their
//! own receivers.
//!
//! [`SingleMode::SurroundRear`]: le_audio::broadcast::SingleMode::SurroundRear
//! [`SingleMode::SurroundFront`]: le_audio::broadcast::SingleMode::SurroundFront

use std::time::{Duration, Instant};

use bt_api::{Adapter, Host};
use le_audio::broadcast::{self, BroadcastConfig, BroadcastLayout};
use serde::{Deserialize, Serialize};

pub use auracast::rear::{REAR_WAIT, RearState, expect_rear, one_stream, own_part, own_part_of_change, rear_state};
pub(crate) use auracast::rear::{WireConfig, rear_ended, set_rear, wanted_rear};

use crate::le_stream::{LeAudioPath, LeAudioTo, le_silence_set};
use crate::matrix_mix::{self, Target};
use crate::stream::SourceRequest;

/// How long the rear's stack may take to have LE ready
const LE_READY_WAIT: Duration = Duration::from_secs(20);

/// The source on the pipe: those the rear's process can capture itself
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireSource {
    SystemLoopback,
    RenderDevice { id: String, name: String },
    InputDevice { id: String, name: String },
    TestTone,
}

impl WireSource {
    /// None: one the core alone has (what the A2DP sink tool or the PC
    /// link receive) or that a broadcast takes not at all
    fn new(s: &SourceRequest) -> Option<WireSource> {
        Some(match s {
            SourceRequest::SystemLoopback => WireSource::SystemLoopback,
            SourceRequest::VirtualDevice { id, name, .. } | SourceRequest::OutputDevice { id, name, .. } => {
                WireSource::RenderDevice { id: id.clone(), name: name.clone() }
            }
            SourceRequest::InputDevice { id, name } => WireSource::InputDevice { id: id.clone(), name: name.clone() },
            SourceRequest::TestTone => WireSource::TestTone,
            SourceRequest::Application { .. } | SourceRequest::Received | SourceRequest::PcLink | SourceRequest::AsioBridge => return None,
        })
    }

    /// As a request (the default device is the core's to switch, not this
    /// process's)
    fn request(&self) -> SourceRequest {
        match self {
            WireSource::SystemLoopback => SourceRequest::SystemLoopback,
            WireSource::RenderDevice { id, name } => {
                SourceRequest::OutputDevice { id: id.clone(), name: name.clone(), auto_switch: false }
            }
            WireSource::InputDevice { id, name } => SourceRequest::InputDevice { id: id.clone(), name: name.clone() },
            WireSource::TestTone => SourceRequest::TestTone,
        }
    }
}

/// What the rear's process is asked to broadcast
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRear {
    config: WireConfig,
    source: WireSource,
}

impl WireRear {
    /// The second adapter's assistants tell all the receivers (5.1 as 1.1
    /// + 4.0), not only those of its broadcast
    pub fn serves_all(&self) -> bool {
        self.config.layout() == Some(BroadcastLayout::Single(broadcast::SingleMode::SurroundLowCenter))
    }

    /// The rear of `config` (a layout of [`le_audio::broadcast::SingleMode::halves`])
    /// from `source`. Err: why it cannot go on the second adapter.
    pub fn new(config: &BroadcastConfig, source: &SourceRequest) -> Result<WireRear, String> {
        let rear = config.half(0).ok_or("not a layout of two broadcasts")?;
        let source = WireSource::new(source).ok_or_else(|| format!("the source {source} is the core's alone"))?;
        Ok(WireRear { config: WireConfig::new(&rear), source })
    }
}

/// The core's mixer and volume as they are now, for the rear
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WireSound {
    mix: ipc::AuracastMix,
    gain: f32,
}

impl WireSound {
    pub(crate) fn now() -> WireSound {
        WireSound {
            mix: matrix_mix::to_ipc(&matrix_mix::handle(Target::Auracast).get()),
            gain: crate::broadcast_volume::gain().get(),
        }
    }
}

/// The rear broadcasting in this process (the second adapter's)
pub(crate) struct RearRun {
    audio: LeAudioPath,
    rear: WireRear,
    started: bt_api::LeStreamStarted,
    /// The end was told
    ended: bool,
}

impl RearRun {
    /// Starts the rear on `host`, with the core's sound as `sound` says
    pub(crate) fn start(host: &dyn Host, rear: &WireRear, sound: Option<&WireSound>) -> Result<RearRun, String> {
        let config = rear.config.config()?;
        if let Some(s) = sound {
            RearRun::hear(s);
        }
        let until = Instant::now() + LE_READY_WAIT;
        while !host.le_ready() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        tracing::info!("Auracast: the rear \"{}\" ({}) on this adapter", config.name, config.preset.name);
        matrix_mix::handle(Target::Auracast).set_half(true);
        let started = host.le_start_broadcast(config, &le_silence_set)?;
        let audio = RearRun::capture(host, rear, &started).inspect_err(|_| host.le_stop_broadcast())?;
        Ok(RearRun { audio, rear: rear.clone(), started, ended: false })
    }

    fn capture(host: &dyn Adapter, rear: &WireRear, started: &bt_api::LeStreamStarted) -> Result<LeAudioPath, String> {
        LeAudioPath::start(
            &rear.source.request(),
            started,
            host.stats().clone(),
            LeAudioTo::Broadcast,
            Some(matrix_mix::handle(Target::Auracast)),
            Some(crate::broadcast_volume::gain()),
            None,
        )
        .map_err(|e| format!("audio capture: {e}"))
    }

    /// Another configuration asked for (quality, latency), as the core's
    /// own broadcast takes it: the BIG set up again, the capture started
    /// again. Err: the rear ended (why).
    pub(crate) fn reconfigure(&mut self, host: &dyn Host, wanted: &WireConfig) -> Result<(), String> {
        if *wanted == self.rear.config || self.ended {
            return Ok(());
        }
        let config = wanted.config()?;
        tracing::info!("Auracast: the rear {} -> {}", self.rear.config.preset(), config.preset.name);
        self.rear.config = wanted.clone();
        self.audio.stop_now();
        match host.le_reconfigure_broadcast(config, &le_silence_set) {
            Ok(s) => self.started = s,
            Err(bt_api::LeReconfigureError::Refused(e)) => {
                tracing::warn!("Auracast: the rear keeps its configuration: {e}");
            }
            Err(bt_api::LeReconfigureError::Failed(e)) => {
                self.ended = true;
                return Err(e);
            }
        }
        match RearRun::capture(host, &self.rear, &self.started) {
            Ok(a) => {
                self.audio = a;
                Ok(())
            }
            Err(e) => {
                self.ended = true;
                Err(e)
            }
        }
    }

    /// The core's mixer and volume, from now on
    pub(crate) fn hear(sound: &WireSound) {
        matrix_mix::handle(Target::Auracast).set(matrix_mix::settings(&sound.mix));
        crate::broadcast_volume::gain().set(sound.gain);
    }

    /// The broadcast ended under it (the adapter ended it, or went away):
    /// Some(why) once
    pub(crate) fn ended(&mut self, host: &dyn Host) -> Option<String> {
        if self.ended {
            return None;
        }
        let why = if host.stalled() {
            "the adapter stopped working"
        } else if host.le_stream_lost() {
            "the adapter ended the broadcast"
        } else {
            return None;
        };
        self.ended = true;
        Some(why.into())
    }

    pub(crate) fn stop(self, host: &dyn Host) {
        self.audio.stop();
        if !host.stalled() {
            host.le_stop_broadcast();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_of_the_core_alone_stays_there() {
        assert_eq!(WireSource::new(&SourceRequest::Received), None);
        assert_eq!(WireSource::new(&SourceRequest::SystemLoopback).unwrap().request(), SourceRequest::SystemLoopback);
    }
}
