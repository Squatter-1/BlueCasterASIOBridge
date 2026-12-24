//! A streaming session: connect, pick the codec, set up capture, encoder and
//! stream, then keep streaming and reconnect when the link drops — v1's
//! A2dpService::streaming_thread_func_inner, on the session thread of
//! [`crate::Service`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use audio_capture::request::{SourceInfo, SourceRequest};
use audio_capture::supervise::{AppHost, AppSource, DeviceSource, open_or_recording_side};
use audio_capture::{Capture, CaptureError, CaptureOptions, Format, Running, SampleFormat, Sink, Source};
use bt_api::{
    A2dpSource, Adapter, ConfigureError, ConnectFailure, HeadsetMic, Host, Links, ReconnectError, Sdp, SdpRecord,
};
use codec::caps::{self, ConfigError, Configuration, RemoteCaps, Unavailable};
use codec::{CodecKind, Encoder, EncoderConfig, PeerParams, Quality};
use media_queue::MediaSink;
use pipeline::{BufferPreset, CaptureInput, InputFormat, Pipeline, PipelineConfig, SampleType};

use crate::health::{CaptureReading, StreamHealth};
use crate::messages::{CodecStopKind, Msg};
use crate::mute_output::OutputMute;
use crate::report::SessionReport;
use crate::service::Inner;
use crate::settings::AwayReconnect;
use crate::vendor;

/// What to stream (from a profile, or the command line)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRequest {
    pub device: [u8; 6],
    pub device_name: String,
    /// None = Auto
    pub codec: Option<CodecKind>,
    pub codec_fallback: bool,
    /// `codec` was chosen though the device did not offer it: it is asked
    /// for anyway, with no fallback (the profile's `codec_forced`)
    pub codec_forced: bool,
    /// `codec`'s settings are not held to what the device lists (the
    /// profile's `unlisted_options`)
    pub unlisted_options: bool,
    /// The codecs of developer mode ([`CodecKind::developer_only`]) may be
    /// used (developer mode with Features > Opus (PipeWire) codec on,
    /// Settings::developer_codecs): off, the device's are left out as if it
    /// did not offer them and a chosen one falls back
    pub developer_codecs: bool,
    /// The device's codec order (the profile's `codec_order`; the default
    /// under Auto-select): what Auto picks first, and what a chosen codec
    /// the device does not offer falls back to (the first one it offers)
    pub auto_order: codec::AutoOrder,
    pub quality: Quality,
    pub abr: bool,
    /// Huawei earbuds: their low latency mode turned on at the connection
    /// (issue #842)
    pub earbuds_low_latency: bool,
    /// Every codec's options, by their profile keys ([`codec::options`]):
    /// LHDC V5's low latency, aptX Adaptive's source-timed, the SBC and
    /// SBC XQ bitpools and SBC's frame setup ([`StreamRequest::sbc_params`]),
    /// and those of later codecs, which only their codecs read
    pub options: codec::CodecOptions,
    /// None = the device's rate
    pub sample_rate: Option<u32>,
    /// None = auto (24-bit where the codec carries it)
    pub bit_depth: Option<u8>,
    /// Under Auto-select, each codec's own settings (the profile's): used
    /// for the codec Auto picks while `DevOverrides::auto_codec_settings`
    /// is on (developer mode), else not
    pub codec_values: Vec<(CodecKind, crate::profiles::CodecValues)>,
    pub source: SourceRequest,
    pub volume_sync: VolumeSync,
    /// The default output device is muted while streaming
    /// (`Settings::mutes_output`)
    pub mute_output: bool,
    pub max_media_payload: u16,
    /// LE Audio (experimental) instead of A2DP: the le_stream session
    /// streams to `device` and these extra devices. None: A2DP.
    pub le: Option<crate::le_request::LeRequest>,
    /// Hearing aids (ASHA, a proof of concept): `device` is one (the
    /// asha_stream session), or one plays beside the A2DP stream to
    /// `device`. None: no hearing aid.
    pub asha: Option<AshaRequest>,
    /// Headset mode (developer mode, docs/headset-mic-dev.md): the
    /// headphones' microphone goes to `mic_output`. Classic devices switch
    /// to the HFP voice link once streaming ([`crate::voice`]); Auto: only
    /// while an application records from the output's capture side.
    pub headset_mic: HeadsetMic,
    /// Where the microphone goes: a render endpoint id (the profile's
    /// `mic_device_id`), from the command line also a friendly-name part or
    /// a path ending in ".wav" (written instead of rendered). None or
    /// empty: the default output device.
    pub mic_output: Option<String>,
    /// The best call codec the voice link may use (the profile's
    /// `voice_codec` with Auto-select off, `--voice-codec`); None: Auto,
    /// the best both sides have. One the headphones lack falls back to the
    /// next lower one.
    pub voice_codec: Option<voice_link::VoiceCodec>,
    /// What is done to the microphone (the profile's `mic_processing`);
    /// [`crate::Service::set_mic_processing`] changes it while streaming
    pub mic_processing: ipc::MicProcessing,
}

/// How long a status of the stream stays before the hearing aid's state
/// replaces it ("Reconnected", then "Connected, with the hearing aid")
const BESIDE_STATUS_HOLD: Duration = Duration::from_secs(2);

/// What a stream does with hearing aids ([`StreamRequest::asha`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AshaRequest {
    /// The stream's device is a hearing aid, or one of a pair: both play
    Device,
    /// This hearing aid plays its own side beside the A2DP stream (bimodal),
    /// this many milliseconds later, at this volume (-128 muted to 0)
    Beside { aid: [u8; 6], delay_ms: u32, volume: i8 },
}

/// The bitpools of a request ([`crate::profiles::Profile::bitpools`]; 0 = Auto)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bitpools {
    pub sbc: u8,
    pub sbcxq: u8,
    pub sbc_min: u8,
    pub sbcxq_min: u8,
}

impl StreamRequest {
    /// The request for the log: its addresses zeroed and an Auracast
    /// broadcast code left out. As numbers, the addresses escaped the
    /// diagnostic bundle's masking (a tester's bundle had them).
    pub fn redacted(&self) -> StreamRequest {
        let mut r = self.clone();
        r.device = [0; 6];
        if let Some(le) = r.le.as_mut() {
            le.extra_devices.iter_mut().for_each(|a| *a = [0; 6]);
            if let Some(code) = le.broadcast.as_mut().and_then(|b| b.code.as_mut()) {
                *code = "<code>".into();
            }
        }
        r
    }

    /// The bitpools, as a profile saved while streaming has them
    pub fn set_bitpools(&mut self, b: Bitpools) {
        self.options.set_u8("sbc_bitpool", b.sbc);
        self.options.set_u8("sbcxq_bitpool", b.sbcxq);
        self.options.set_u8("sbc_min_bitpool", b.sbc_min);
        self.options.set_u8("sbcxq_min_bitpool", b.sbcxq_min);
    }

    /// The SBC / SBC XQ bitpools wanted (0 = Auto)
    pub fn bitpools(&self) -> Bitpools {
        Bitpools {
            sbc: self.options.u8("sbc_bitpool"),
            sbcxq: self.options.u8("sbcxq_bitpool"),
            sbc_min: self.options.u8("sbc_min_bitpool"),
            sbcxq_min: self.options.u8("sbcxq_min_bitpool"),
        }
    }

    /// SBC / SBC XQ: blocks, subbands, allocation, channel mode wanted (the
    /// defaults when not set; what the device does not list falls back),
    /// without bitpools ([`StreamRequest::sbc_params`] has them)
    pub fn sbc_frame(&self) -> codec::sbc::SbcParams {
        codec::sbc::SbcParams {
            blocks: self.options.u8("sbc_blocks"),
            subbands: self.options.u8("sbc_subbands"),
            allocation: codec::sbc::Allocation::from_key(self.options.text("sbc_allocation")),
            channel_mode: codec::sbc::ChannelMode::from_key(self.options.text("sbc_channel_mode")),
            min_bitpool: 0,
            max_bitpool: 0,
        }
    }

    /// Replaces the SBC frame setup wanted ([`StreamRequest::sbc_frame`])
    pub fn set_sbc_frame(&mut self, frame: codec::sbc::SbcParams) {
        self.options.set_u8("sbc_blocks", frame.blocks);
        self.options.set_u8("sbc_subbands", frame.subbands);
        self.options.set_text("sbc_allocation", frame.allocation.map_or("", |a| a.key()));
        self.options.set_text("sbc_channel_mode", frame.channel_mode.map_or("", |m| m.key()));
    }

    /// The SBC setup of a `kind` stream (SBC or SBC XQ): the frame setup
    /// with that codec's minimum bitpool, as the SET_CONFIGURATION and the
    /// encoder take it
    pub fn sbc_params(&self, kind: CodecKind) -> codec::sbc::SbcParams {
        let b = self.bitpools();
        let (min_bitpool, max_bitpool) = match kind {
            CodecKind::Sbc => (b.sbc_min, b.sbc),
            CodecKind::SbcXq => (b.sbcxq_min, b.sbcxq),
            _ => (0, 0),
        };
        codec::sbc::SbcParams { min_bitpool, max_bitpool, ..self.sbc_frame() }
    }

    /// Whether a session capturing `source` mutes the default output device
    /// (not for the test tone, a recording device or the received audio:
    /// nothing it plays is the stream's)
    pub fn mutes_output(&self, source: &SourceRequest) -> bool {
        self.mute_output
            && !matches!(
                source,
                SourceRequest::TestTone
                    | SourceRequest::InputDevice { .. }
                    | SourceRequest::Received
                    | SourceRequest::PcLink
                    | SourceRequest::AsioBridge
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeSync {
    Off,
    /// The device the audio comes from (the default output in application
    /// mode)
    Auto,
    Device(String),
}

/// What the session reports about the stream
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StreamInfo {
    pub codec: String,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u32,
    /// Bits per sample the codec carries (16, 24); 0: not reported (LE
    /// Audio)
    pub bits: u32,
    pub source_sample_rate: u32,
    pub source_channels: u32,
    pub source_bits: u32,
    /// The profile's codec the device did not offer (codec fallback)
    pub requested_codec: Option<String>,
    /// ... maybe because another device streams on its endpoint
    pub requested_in_use: bool,
    /// Adaptive bit rate on (LDAC, LHDC V5, SBC and SBC XQ)
    pub abr: bool,
    /// The device's maximum bit rate lowered the profile's (LHDC V5)
    pub bitrate_capped: bool,
    /// OPPO earbuds turned Hi-Res on for this connection, after one
    /// reconnect for it (issue #237)
    pub hi_res_set: bool,
    /// LHDC V5 low latency is in the configuration in use (asked for by the
    /// settings and accepted with the stream)
    pub low_latency: bool,
    /// Where the audio comes from (sent again when an application capture
    /// starts or stops waiting for the app)
    pub source: SourceInfo,
    /// What the codec runs with (A2DP; None for LE Audio)
    pub details: Option<Box<CodecDetails>>,
}

/// What an A2DP stream's codec runs with beyond the summary (Diagnostics)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CodecDetails {
    /// Bytes a packet may carry after its RTP header: media payload
    /// header and codec data (codecs without an RTP header use those 12
    /// bytes too; FastStream and aptX LL packets are shorter by design)
    pub mtu: u32,
    /// Packets start with an RTP header (not classic aptX, aptX LL,
    /// FastStream)
    pub rtp: bool,
    /// Bytes of the media payload header (frame count ...)
    pub media_header: u32,
    /// PCM frames one codec frame stands for
    pub frame_samples: u32,
    /// Bytes of every codec frame, when they all have the same length
    pub frame_bytes: Option<u32>,
    /// Codec frames per packet, when that follows from the frame length
    pub frames_per_packet: Option<u32>,
    pub sbc: Option<SbcDetails>,
    pub aac: Option<AacDetails>,
    /// Any other codec: what the device's endpoint of it lists, as SBC and
    /// AAC say theirs (issue #86)
    pub device: Option<CodecDeviceCaps>,
    /// aptX Adaptive: its version and how its packets are timed
    pub aptx_adaptive: Option<AptxAdaptiveDetails>,
}

/// aptX Adaptive beyond the summary
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct AptxAdaptiveDetails {
    /// The sink is R2 (capability extension), else R1
    pub r2: bool,
    /// Source-timed: each packet carries its time to play on the piconet
    /// clock (the Bose QC Ultra); else host-timed, the sink paces itself
    pub source_timed: bool,
}

/// SBC, SBC XQ and FastStream frames
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SbcDetails {
    /// "mono", "dual_channel", "stereo", "joint_stereo"
    pub channel_mode: String,
    pub blocks: u32,
    pub subbands: u32,
    /// "loudness", "snr"
    pub allocation: String,
    /// The bitpool the encoder uses
    pub bitpool: u32,
    /// The bitpool range of the configuration (SET_CONFIGURATION); None
    /// for FastStream (its codec information has none)
    pub config_bitpool: Option<(u32, u32)>,
    /// What the device's SBC endpoint offers, when it said
    pub device: Option<SbcDeviceCaps>,
    /// SBC / SBC XQ under ABR: the range the bitpool moves in (floor,
    /// ceiling); `bitpool` is then the one in use now
    pub abr_bitpool: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SbcDeviceCaps {
    pub sample_rates: Vec<u32>,
    pub channel_modes: Vec<String>,
    pub blocks: Vec<u32>,
    pub subbands: Vec<u32>,
    pub allocations: Vec<String>,
    pub min_bitpool: u32,
    pub max_bitpool: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AacDetails {
    /// "MPEG-2 AAC-LC" or "MPEG-4 AAC-LC"
    pub object_type: String,
    /// Constant bit rate (the encoder never uses VBR)
    pub bit_rate: u32,
    /// What the device's AAC endpoint offers, when it said
    pub device: Option<AacDeviceCaps>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AacDeviceCaps {
    pub object_types: Vec<String>,
    pub sample_rates: Vec<u32>,
    pub channels: Vec<u32>,
    /// Its peak bit rate in bps (0 = not said)
    pub max_bitrate: u32,
    pub vbr: bool,
}

fn channel_mode_key(m: codec::sbc::ChannelMode) -> String {
    use codec::sbc::ChannelMode::*;
    match m {
        Mono => "mono",
        DualChannel => "dual_channel",
        Stereo => "stereo",
        JointStereo => "joint_stereo",
    }
    .into()
}

fn allocation_key(a: codec::sbc::Allocation) -> String {
    match a {
        codec::sbc::Allocation::Loudness => "loudness",
        codec::sbc::Allocation::Snr => "snr",
    }
    .into()
}

/// What a device's SBC endpoint offers, as Diagnostics and the profile
/// editor show it
pub fn sbc_device_caps(d: &caps::SbcCapabilities) -> SbcDeviceCaps {
    SbcDeviceCaps {
        sample_rates: d.sample_rates(),
        channel_modes: d.channel_modes().into_iter().map(channel_mode_key).collect(),
        blocks: d.block_lengths().into_iter().map(u32::from).collect(),
        subbands: d.subband_counts().into_iter().map(u32::from).collect(),
        allocations: d.allocations().into_iter().map(allocation_key).collect(),
        min_bitpool: d.min_bitpool.into(),
        max_bitpool: d.max_bitpool.into(),
    }
}

/// What the stream's codec runs with: the configuration sent, what the
/// device offered and the encoder's setup
pub fn codec_details(
    kind: CodecKind,
    config: &Configuration,
    remote: &RemoteCaps,
    encoder: &dyn Encoder,
    mtu: u16,
    sample_rate: u32,
) -> CodecDetails {
    let e = encoder.details();
    let rules = encoder.packet_rules();
    let packets = rules.layout();
    let raw = pipeline::packetizer::max_raw(&*rules, mtu, sample_rate) as u32;
    // Within the codec's frame limit (SBC counts frames in 4 bits)
    let frames_per_packet = e.frame_bytes.filter(|&b| b > 0).map(|b| (raw / b).min(packets.max_frames));
    let sbc = e.sbc.map(|c| SbcDetails {
        channel_mode: channel_mode_key(c.channel_mode),
        blocks: c.blocks.into(),
        subbands: c.subbands.into(),
        allocation: allocation_key(c.allocation),
        bitpool: c.bitpool.into(),
        config_bitpool: match config.request {
            caps::ConfigRequest::Sbc { min_bitpool, max_bitpool, .. } => Some((min_bitpool.into(), max_bitpool.into())),
            _ => None,
        },
        device: remote.sbc_caps().filter(|_| kind != CodecKind::FastStream).as_ref().map(sbc_device_caps),
        abr_bitpool: e.sbc_abr.map(|(lo, hi)| (lo.into(), hi.into())),
    });
    let aac = match config.request {
        caps::ConfigRequest::Aac { object_type, bit_rate, .. } => Some(AacDetails {
            object_type: object_type.name().into(),
            bit_rate,
            device: remote.aac_caps().map(|d| AacDeviceCaps {
                object_types: d.object_type_names().into_iter().map(String::from).collect(),
                sample_rates: d.sample_rates(),
                channels: d.channel_counts().into_iter().map(u32::from).collect(),
                max_bitrate: d.bit_rate,
                vbr: d.vbr,
            }),
        }),
        _ => None,
    };
    let device = (!matches!(kind, CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Aac | CodecKind::FastStream))
        .then(|| codec_device_caps(remote).into_iter().find(|c| c.codec == kind.key()))
        .flatten();
    let aptx_adaptive = (kind == CodecKind::AptxAdaptive)
        .then(|| AptxAdaptiveDetails { r2: remote.aptxad_r2(), source_timed: config.aptxad_source_timed() });
    CodecDetails {
        mtu: raw + packets.header_len as u32,
        rtp: packets.rtp,
        media_header: packets.header_len as u32,
        frame_samples: encoder.pcm_frames_per_codec_frame() as u32,
        frame_bytes: e.frame_bytes,
        frames_per_packet,
        sbc,
        aac,
        device,
        aptx_adaptive,
    }
}

/// What a device offered at its last connection (kept in
/// device_codecs.json, [`crate::devices::load_codecs`])
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KnownCodecs {
    /// Codec keys ([`codec_keys`])
    pub keys: Vec<String>,
    /// Its SBC endpoint's capabilities, when it said
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbc: Option<SbcDeviceCaps>,
    /// What each codec it offered lists (the codec settings offer only
    /// that, issue #86); empty when last recorded by an older version
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<CodecDeviceCaps>,
    /// OPPO earbuds took the Hi-Res request once, or earbuds checked for the
    /// Enco X3 reported another product: not asked again until this record
    /// is cleared (issue #237)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hi_res_asked: bool,
    /// Looked at once whether vivo's game mode brings LE Audio, or found not
    /// to be vivo earbuds (issue #814). No longer read: the look's own record
    /// ([`KnownCodecs::le_gatt`]) decides, also vivo's game mode.
    /// Kept under a key of its own: 3.1.5-beta.2's "le_audio_asked" took the
    /// TWS 5 Pro for another maker's earbuds (their Device ID names their
    /// chip's maker), and is not read, so such earbuds are looked at again.
    #[serde(default, rename = "vivo_checked", skip_serializing_if = "std::ops::Not::not")]
    pub le_audio_asked: bool,
    /// Its LE side looked at for LE Audio it does not advertise
    /// ([`crate::le_gatt_check`], issue #814): not again until this record
    /// is cleared or its LE keys change
    #[serde(default, rename = "le_gatt_checked", skip_serializing_if = "Option::is_none")]
    pub le_gatt: Option<crate::le_gatt_check::Record>,
    /// The vendor ([`vendor::Vendor::id`]) its Device ID record gave, or,
    /// while it gave none or only its chip maker's, the vendor of a codec of
    /// that maker's own it lists ([`vendor::of_vendor_codecs`])
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Its Device ID record named a maker other than a chip maker and none
    /// of [`vendor::VENDORS`]: a vendor's codec it lists does not make it
    /// that vendor's ([`KnownCodecs::vendor`] stays empty)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub other_maker: bool,
    /// The vendor ([`vendor::Vendor::id`]) whose probe these earbuds
    /// answered as theirs ([`vendor::probe`]): tried first, as claimed, on
    /// the next connections
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed: Option<String>,
    /// Codec keys it does not list but streams with: one asked for anyway
    /// that played for a while ([`ASSUMED_AFTER`]), or one the user marked
    /// on its card. Each connection takes those it does not list then as
    /// listed ([`with_assumed`]), so Auto and Home's list have them too; one
    /// it refuses loses the mark ([`run`]). Sony WF-1000XM6 in their LE Audio
    /// mode list SBC and AAC only, yet take LDAC on the SBC endpoint; after a
    /// reset they list LDAC again only once each of their connection modes
    /// (Quality, Stability, LE Audio) was chosen in Sony's app. Kept until
    /// the record is cleared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumed: Vec<String>,
    /// Codec keys a maker's setting was asked for ([`vendor::CodecSwitch`])
    /// that it did not bring, or that the setting had already: not asked
    /// again until this record is cleared
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switch_asked: Vec<String>,
}

/// The device's caps with the codecs it streams with but does not list
/// ([`KnownCodecs::assumed`]) added as if it listed them
pub fn with_assumed(remote: RemoteCaps, assumed: &[CodecKind]) -> RemoteCaps {
    assumed.iter().fold(remote, |r, &k| match r.forcing(k).filter(|_| !r.has(k)) {
        Some(caps) => {
            tracing::info!("codec: {} taken as listed: the device streamed with it before", k.name());
            caps
        }
        None => r,
    })
}

impl KnownCodecs {
    /// `kind` taken as listed (`on`), or no longer; whether it changed. Not
    /// before the device's codecs are known, never SBC (every device's), and
    /// never a codec it lists: a mark kept from before stays for when it
    /// stops listing it again (a change of its connection mode)
    pub fn set_assumed(&mut self, kind: CodecKind, on: bool) -> bool {
        let key = kind.key();
        if self.keys.is_empty() || kind == CodecKind::Sbc || self.keys.iter().any(|k| k == key) {
            return false;
        }
        if self.assumed.iter().any(|c| c == key) == on {
            return false;
        }
        self.assumed.retain(|c| c != key);
        if on {
            self.assumed.push(key.to_string());
        }
        true
    }

    /// The codecs it does not list but streams with: a mark on one it lists
    /// now is left out
    pub fn assumed_unlisted(&self) -> Vec<String> {
        self.assumed.iter().filter(|a| !self.keys.contains(a)).cloned().collect()
    }

    /// What a device offered, from its capabilities
    pub fn of(remote: &caps::RemoteCaps) -> KnownCodecs {
        KnownCodecs {
            keys: codec_keys(remote),
            sbc: remote.sbc_caps().as_ref().map(sbc_device_caps),
            caps: codec_device_caps(remote),
            hi_res_asked: false,
            le_audio_asked: false,
            le_gatt: None,
            vendor: vendor::of_vendor_codecs(&remote.vendor_codec_ids).map(|v| v.id.to_owned()),
            other_maker: false,
            probed: None,
            assumed: Vec::new(),
            switch_asked: Vec::new(),
        }
    }

    /// Huawei and Honor earbuds list LDAC only after it was asked for (the
    /// stream does)
    pub fn ldac_on_request(&self) -> bool {
        self.vendor.as_deref() == Some(vendor::HUAWEI)
    }
}

/// What a device's endpoint of one codec lists, as far as the codec
/// settings need it
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodecDeviceCaps {
    /// Codec key ([`codec_keys`])
    pub codec: String,
    /// Sample rates it lists, lowest first (empty: not said)
    #[serde(default)]
    pub sample_rates: Vec<u32>,
    /// Bit depths it lists (empty: not said, or no choice)
    #[serde(default)]
    pub bit_depths: Vec<u32>,
    /// Its largest bit rate in bps (0 = not said)
    #[serde(default)]
    pub max_bitrate: u32,
    /// LHDC V5: it lists low latency (P9[6], issue #543)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lhdcv5_low_latency: bool,
}

/// What each codec a device offered lists
pub fn codec_device_caps(remote: &caps::RemoteCaps) -> Vec<CodecDeviceCaps> {
    CodecKind::ALL
        .into_iter()
        .filter(|&k| remote.has(k))
        .map(|k| CodecDeviceCaps {
            codec: k.key().to_string(),
            sample_rates: remote.listed_sample_rates(k),
            bit_depths: remote.listed_bit_depths(k),
            max_bitrate: remote.listed_max_bitrate(k),
            lhdcv5_low_latency: k == CodecKind::LhdcV5 && remote.lhdcv5_lists_low_latency(),
        })
        .collect()
}

/// Codec keys ("ldac", "sbc", ...) of what a device offered
pub fn codec_keys(remote: &caps::RemoteCaps) -> Vec<String> {
    CodecKind::ALL.into_iter().filter(|&k| remote.has(k)).map(|k| k.key().to_string()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum StreamState {
    Idle,
    Connecting,
    Streaming,
    Reconnecting,
    Error,
}

/// Feeds captured audio into the pipeline. Shared so an application
/// capture can be replaced (the app quits and starts again) while the
/// pipeline keeps running; only one capture writes at a time, so the lock is
/// never contended.
#[derive(Clone)]
struct SharedInput(Arc<Mutex<CaptureInput>>);

impl Sink for SharedInput {
    fn audio(&mut self, data: &[u8], _frames: usize, format: Format) {
        if let Ok(mut input) = self.0.try_lock()
            && !crate::multi_out::primary_audio(&mut input, data, 0, format)
        {
            input.push(data);
        }
        // Hearing aids beside this stream (bimodal, a proof of concept)
        crate::asha::tap_audio(data, format);
        // More headphones (developer mode)
        crate::multi_out::tap_audio(data, 0, format);
    }

    fn silence(&mut self, frames: usize, format: Format) {
        if let Ok(mut input) = self.0.try_lock()
            && !crate::multi_out::primary_audio(&mut input, &[], frames, format)
        {
            input.push_silence(frames);
        }
        crate::asha::tap_silence(frames, format);
        crate::multi_out::tap_audio(&[], frames, format);
    }

    fn discontinuity(&mut self, lost_frames: Option<u64>) {
        if let Ok(mut input) = self.0.try_lock() {
            input.discontinuity(lost_frames);
        }
    }

    fn queue_depth(&self) -> u32 {
        self.0.try_lock().map(|input| input.queue_depth()).unwrap_or(0)
    }
}

/// What an application capture asks the session: the processes as the
/// session host sees them, the names the log may show, and the capture
/// options with the developer overrides in force at each attach
struct SessionApps;

impl AppHost for SessionApps {
    fn find_process(&self, exe: &str) -> Option<u32> {
        session_host::activity::find_process(exe)
    }

    fn process_exited(&self, process_id: u32) -> bool {
        session_host::activity::process_exited(process_id)
    }

    fn log_name<'a>(&self, name: &'a str) -> &'a str {
        crate::diag::log_name(name)
    }

    fn options(&self, rate: u32) -> CaptureOptions {
        CaptureOptions {
            preferred_rate: Some(rate),
            fill_silence: true,
            raw: false,
            silence_behind: codec::dev::overrides().silence_behind,
            low_latency: codec::dev::overrides().low_latency_capture,
        }
    }
}

pub(crate) fn input_format(f: Format) -> InputFormat {
    InputFormat {
        sample_rate: f.sample_rate,
        channels: f.channels,
        sample: match f.sample_format {
            SampleFormat::F32 => SampleType::F32,
            SampleFormat::I16 => SampleType::I16,
            SampleFormat::I32 => SampleType::I32,
        },
    }
}

enum ActiveSource {
    Capture(DeviceSource),
    App(AppSource),
}

impl ActiveSource {
    /// Nothing to capture for now: an application capture whose app is not
    /// running, or a device another app holds exclusively
    fn waiting(&self) -> bool {
        match self {
            ActiveSource::Capture(d) => d.waiting(),
            ActiveSource::App(a) => a.running().is_none(),
        }
    }

    fn running(&self) -> Option<&Running> {
        match self {
            ActiveSource::Capture(d) => d.running(),
            ActiveSource::App(a) => a.running(),
        }
    }

    /// For the stream health log (takes the capture's packet gap)
    fn health(&self) -> CaptureReading {
        self.running().map_or_else(CaptureReading::default, |r| CaptureReading {
            filled_frames: r.filled_frames(),
            packet_gap: r.take_packet_gap(),
        })
    }

    fn stop(&mut self) {
        match self {
            ActiveSource::Capture(d) => d.detach(),
            ActiveSource::App(a) => a.detach(),
        }
    }
}

/// Application capture on a Windows too old for it
#[cfg(windows)]
fn app_capture_unsupported() -> Msg {
    Msg::with("error.app_capture_unsupported", &[&audio_capture::windows_build()])
}

/// Elsewhere the general message: the one above asks for a newer Windows
#[cfg(not(windows))]
fn app_capture_unsupported() -> Msg {
    Msg::new("error.wasapi_init")
}

/// Opens a source at the stream's rate, not started yet: a device's capture,
/// or None for an application ([`start_source`] attaches to it). The error is
/// what ends the session.
fn open_source(request: &SourceRequest, rate: u32) -> Result<Option<(DeviceSource, Capture)>, Msg> {
    let source = match request {
        SourceRequest::TestTone => crate::measure::tone_source(),
        SourceRequest::Received => Source::Received,
        SourceRequest::PcLink => Source::PcLink,
        SourceRequest::AsioBridge => Source::AsioBridge,
        SourceRequest::SystemLoopback => Source::SystemLoopback,
        SourceRequest::VirtualDevice { id, .. } => {
            if id.is_empty() {
                return Err(Msg::new("error.no_virtual_device_selected"));
            }
            Source::RenderDevice { id: id.clone() }
        }
        // Empty only in a hand-edited request (Profile::source gives System
        // Loopback for an output device profile without one)
        SourceRequest::OutputDevice { id, .. } if id.is_empty() => return Err(Msg::new("error.wasapi_init")),
        SourceRequest::OutputDevice { id, .. } => Source::RenderDevice { id: id.clone() },
        SourceRequest::InputDevice { id, .. } if id.is_empty() => return Err(Msg::new("error.wasapi_init")),
        SourceRequest::InputDevice { id, .. } => Source::CaptureDevice { id: id.clone() },
        SourceRequest::Application { exe } => {
            if !audio_capture::app_capture_supported() {
                return Err(app_capture_unsupported());
            }
            if exe.is_empty() {
                return Err(Msg::new("error.no_app_selected"));
            }
            return Ok(None);
        }
    };
    let options = CaptureOptions {
        preferred_rate: Some(rate),
        fill_silence: *request != SourceRequest::TestTone,
        raw: false,
        silence_behind: codec::dev::overrides().silence_behind,
        low_latency: codec::dev::overrides().low_latency_capture,
    };
    match open_or_recording_side(&source, &options) {
        Ok((c, side)) => Ok(Some((DeviceSource::new(source, options, side), c))),
        Err(e) => {
            tracing::error!("audio capture: {e}");
            let key = if matches!(request, SourceRequest::VirtualDevice { .. }) {
                "error.virtual_capture_init"
            } else if matches!(e, CaptureError::NoDevice) {
                // System Loopback on a PC where Windows has no output device
                // at all (no speakers, no virtual cable): #982
                "error.no_output_device"
            } else {
                "error.wasapi_init"
            };
            Err(Msg::new(key))
        }
    }
}

/// System Loopback may stand in when `source` cannot be opened: a chosen
/// virtual or output device only (removed, disabled, held by another app),
/// an empty choice stays the error it is
fn loopback_may_replace(source: &SourceRequest) -> bool {
    matches!(source, SourceRequest::VirtualDevice { id, .. } | SourceRequest::OutputDevice { id, .. } if !id.is_empty())
}

/// What the source [`open_source`] opened delivers. Application capture:
/// float stereo at the requested rate, known before the app runs.
fn source_format(opened: &Option<(DeviceSource, Capture)>, rate: u32) -> Format {
    opened
        .as_ref()
        .map_or(Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::F32 }, |(_, c)| c.format())
}

/// The speakers of what [`open_source`] opened (dwChannelMask; 0 = the
/// usual ones of the channel count, as for application capture)
fn source_mask(opened: &Option<(DeviceSource, Capture)>) -> u32 {
    opened.as_ref().map_or(0, |(_, c)| c.channel_mask())
}

/// Whether a source's new format or speakers need the pipeline anew. A
/// mask not stated is the usual one of the channel count, so application
/// capture and a stereo device count as the same
fn source_changed(old: (Format, u32), new: (Format, u32)) -> bool {
    old.0 != new.0 || !pipeline::mix::same_speakers(usize::from(new.0.channels), old.1, new.1)
}

/// Starts what [`open_source`] opened, into the running pipeline
fn start_source(
    opened: Option<(DeviceSource, Capture)>,
    request: &SourceRequest,
    rate: u32,
    input: &SharedInput,
) -> Option<ActiveSource> {
    match (opened, request) {
        (Some((mut device, capture)), _) => match capture.start(Box::new(input.clone())) {
            Ok(r) => {
                device.set_running(r);
                Some(ActiveSource::Capture(device))
            }
            Err(e) => {
                tracing::error!("audio capture start: {e}");
                None
            }
        },
        (None, SourceRequest::Application { exe }) => {
            let mut app = AppSource::new(exe.clone(), rate, Box::new(SessionApps));
            if !app.attach(input) {
                // Not running yet is fine: the capture attaches once it is up
                tracing::info!("{exe} is not running yet, waiting for it");
            }
            Some(ActiveSource::App(app))
        }
        _ => None,
    }
}

/// The capture's format changed under a running stream: a new encoder and
/// pipeline take over, with the same stream settings. Without a pipeline
/// (between reconnects) the next one is started with the new format. The
/// error is what ends the session.
fn restart_pipeline(
    pipeline: &mut Option<Pipeline>,
    kind: CodecKind,
    encoder_config: &EncoderConfig,
    (format, mask): (Format, u32),
    channels: u32,
    input: &SharedInput,
    host: &dyn Host,
    bypass_dsp: bool,
) -> Result<(), Msg> {
    let Some(p) = pipeline.take() else { return Ok(()) };
    let Some(sink) = p.stop() else { return Err(Msg::new("error.encode_thread")) };
    let encoder = match codec::create(kind, encoder_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("encoder: {e}");
            host.return_media_sink(sink);
            return Err(Msg::new("error.encoder_init"));
        }
    };
    let (p, new_input) = start_pipeline(encoder, format, mask, channels, encoder_config.mtu, sink, host, bypass_dsp);
    if let Ok(mut i) = input.0.lock() {
        *i = new_input;
    }
    *pipeline = Some(p);
    Ok(())
}

/// Restores the default output device when the session ends (virtual or
/// output device mode switched it)
pub(crate) struct DefaultDeviceGuard(pub(crate) Option<String>);

impl DefaultDeviceGuard {
    /// Follows the session's source: its device becomes the default output
    /// when it asks for that, keeping the device to restore; any other source
    /// plays through the device from before, restored now. Before the source
    /// opens: System Loopback captures whatever is the default.
    pub(crate) fn follow(&mut self, source: &SourceRequest) {
        match source.default_switch_device() {
            Some((id, name)) => {
                let keep = self.0.take();
                *self = DefaultDeviceGuard::switch_keeping(id, name, keep);
            }
            None => *self = DefaultDeviceGuard(None),
        }
    }

    /// Makes `id` the default output device. The device before is restored
    /// at the end even when the switch failed: Windows may have switched
    /// one role (Console, Multimedia) before the other failed.
    pub(crate) fn switch_to(id: &str, name: &str) -> DefaultDeviceGuard {
        DefaultDeviceGuard::switch_keeping(id, name, None)
    }

    /// [`DefaultDeviceGuard::switch_to`], restoring `keep` at the end when
    /// it is a device to restore already. The device to restore is held by
    /// the session agent too (restored if the core goes away).
    fn switch_keeping(id: &str, name: &str, keep: Option<String>) -> DefaultDeviceGuard {
        // The session before kept it switched for this one: its device to
        // restore is this one's. So is a restore the session agent did not
        // get (it was lost).
        let handed = handover().restore.take().or_else(session_host::default_device::take_lost_restore);
        let before = session_host::devices::default_render_device();
        let name = crate::diag::quoted(crate::diag::log_name(name));
        if crate::paths::service_mode() {
            // The service's log: no device IDs
            tracing::debug!(
                "default output: switching (one before: {}, handed over: {})",
                before.is_some(),
                handed.is_some()
            );
        } else {
            tracing::debug!("default output: switching to {name} ({id}), was {before:?}, handed over {handed:?}");
        }
        let restore = keep.or(handed).or_else(|| restore_target(before, id));
        if let Err(e) = session_host::default_device::switch_render_default(id, restore.as_deref()) {
            tracing::warn!("failed to make {name} the default output device: {e}");
        }
        DefaultDeviceGuard(restore)
    }
}

/// The device to restore: the one before, unless that is the one switched to
fn restore_target(before: Option<String>, switched_to: &str) -> Option<String> {
    before.filter(|b| b != switched_to)
}

/// A session stopped for one that switches the default output to the same
/// device (its settings changed, issue #203): Windows stays on that device
/// through the reconnect instead of playing through the speakers for a few
/// seconds, and the device to restore passes to the new session
#[derive(Debug, Default, PartialEq)]
struct DefaultHandover {
    /// The device the session about to start switches to (set while the
    /// running one stops)
    next: Option<String>,
    /// The device to restore that the stopped session left to the new one
    restore: Option<String>,
}

static HANDOVER: Mutex<DefaultHandover> = Mutex::new(DefaultHandover { next: None, restore: None });

fn handover() -> std::sync::MutexGuard<'static, DefaultHandover> {
    HANDOVER.lock().unwrap_or_else(|e| e.into_inner())
}

impl DefaultHandover {
    /// A session ends with `restore` to restore while `current` is the
    /// default output: kept for the next session when it switches to the
    /// current one; otherwise the device to restore now
    fn end(&mut self, current: Option<&str>, restore: String) -> Option<String> {
        if self.next.is_some() && self.next.as_deref() == current {
            self.restore = Some(restore);
            None
        } else {
            Some(restore)
        }
    }

    /// The device left to restore that no session took over (the new one
    /// ended before switching)
    fn unclaimed(&mut self) -> Option<String> {
        if self.next.is_some() { None } else { self.restore.take() }
    }
}

/// The session about to start switches to `next` (None: it does not, or no
/// session starts): set while the running one stops
pub(crate) fn expect_default_switch(next: Option<&str>) {
    handover().next = next.map(str::to_string);
}

/// After a session ended: restores the device a stopped session left to
/// one that never switched
pub(crate) fn restore_unclaimed_default() {
    let unclaimed = handover().unclaimed();
    if let Some(id) = unclaimed {
        restore_default(&id);
    }
}

fn restore_default(id: &str) {
    tracing::debug!("default output: restoring {}", crate::diag::log_name(id));
    if let Err(e) = session_host::default_device::restore_render_default(id) {
        tracing::warn!("could not restore the default output device: {e}");
    }
}

/// Logs the gaps WASAPI reports in the captured audio as they increase, at
/// most every 2 s (v1 WasapiCapture: "Data discontinuity (count=N)"; the
/// capture already skips the ones right after it starts)
#[derive(Default)]
pub(crate) struct DiscontinuityLog {
    reported: u64,
    last: Option<Instant>,
}

const DISCONTINUITY_LOG_INTERVAL: Duration = Duration::from_secs(2);

impl DiscontinuityLog {
    /// The capture's count now; Some((count, new since the last log)) when
    /// it is time to log. A new capture (count below the last) starts over.
    pub(crate) fn check(&mut self, count: u64, now: Instant) -> Option<(u64, u64)> {
        if count < self.reported {
            self.reported = 0;
        }
        if count == self.reported
            || self.last.is_some_and(|t| now.saturating_duration_since(t) < DISCONTINUITY_LOG_INTERVAL)
        {
            return None;
        }
        let new = count - self.reported;
        self.reported = count;
        self.last = Some(now);
        Some((count, new))
    }

    pub(crate) fn tick(&mut self, count: u64) {
        if let Some((count, new)) = self.check(count, Instant::now()) {
            tracing::warn!("capture: data discontinuity (count={count}, {new} new)");
        }
    }
}

impl Drop for DefaultDeviceGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            let mut h = handover();
            let current = h.next.is_some().then(session_host::devices::default_render_device).flatten();
            let now = h.end(current.as_deref(), id);
            drop(h);
            match now {
                Some(id) => restore_default(&id),
                None => tracing::debug!("default output: kept for the next session"),
            }
        }
    }
}

/// Why a stack is restarted after sleep (also in the log and the flow)
pub(crate) const RESUMED: &str = "the PC resumed from sleep";
const ADAPTER_STOPPED: &str = "the Bluetooth adapter stopped working";

/// The capture rate a profile's Auto sample rate asks for (issue #86)
const AUTO_SAMPLE_RATE: u32 = 48000;

/// How long a packet may wait in the send queue with LHDC V5 low latency
/// (20 packets of 5 ms; normal waits stay under 30 ms; issue #543): a
/// backed-up link costs a short gap instead of ~300 ms of delay that stays
const LL_QUEUE_MAX_WAIT_MS: u32 = 100;

/// How long a packet may wait in the send queue while the controller drops
/// stale audio (bt_config::media_flush): what waited longer would reach the
/// headphones late and stay in their buffer as extra delay, as the
/// controller's flush keeps it from doing
const FLUSH_QUEUE_MAX_WAIT_MS: u32 = 100;

/// Suspends the A2DP stream and starts it again (pipeline::loss_resync after
/// heavy loss, or stream.resync by hand): the headphones start their buffer
/// from scratch, without the delay they added. The pipeline goes on; its
/// packets are dropped uncounted while the stream is suspended. A stream
/// that does not start again drops the link, so the session connects again.
fn resync_stream(host: &dyn Host, why: &str) {
    tracing::info!("stream: {why}; restarting the stream so the headphones drop the delay they added");
    let t = Instant::now();
    if host.restart_stream() {
        tracing::info!("stream: restarted in {} ms", t.elapsed().as_millis());
    } else {
        tracing::warn!("stream: did not start again after the restart, dropping the link to connect again");
        host.drop_acl_link(Duration::from_secs(2));
    }
}

/// Sets how long a packet may wait in the send queue for a `kind` encoder
/// set up with `peer`: developer mode's limit, else LL_QUEUE_MAX_WAIT_MS in
/// the codec's low latency mode (LHDC V5's, [`codec::Codec::low_latency`]),
/// else FLUSH_QUEUE_MAX_WAIT_MS with media flush on, else the queue's
/// default (0)
pub(crate) fn set_queue_max_wait(stats: &media_queue::LinkStats, kind: CodecKind, peer: &PeerParams) {
    let dev = codec::dev::overrides().queue_max_wait_ms;
    let flush = bt_config::media_flush::media_flush_ms() > 0;
    let low_latency = low_latency(kind, peer);
    let wait = if dev > 0 {
        dev
    } else if low_latency.is_some() {
        LL_QUEUE_MAX_WAIT_MS
    } else if flush {
        FLUSH_QUEUE_MAX_WAIT_MS
    } else {
        0
    };
    stats.queue_max_wait_ms.store(wait, std::sync::atomic::Ordering::Relaxed);
    if dev > 0 {
        tracing::info!("send queue: packets dropped after {wait} ms (developer mode)");
    } else if let Some(mode) = low_latency {
        tracing::info!("send queue: packets dropped after {wait} ms ({mode})");
    } else if wait > 0 {
        tracing::info!("send queue: packets dropped after {wait} ms (stale audio dropped)");
    }
}

/// A new stack (sleep, a stopped adapter): the adapter may take a while to
/// come back
const RESTART_ATTEMPTS: u32 = 10;
/// A link that faded (out of range) on a working stack: three pages right
/// away, for a link that only dropped
const LINK_LOSS_ATTEMPTS: u32 = 3;
/// The wait before each attempt of [`LINK_LOSS_ATTEMPTS`]
const RECONNECT_WAIT: Duration = Duration::from_secs(3);
/// The waits (seconds) before the pages that follow [`LINK_LOSS_ATTEMPTS`]
/// for headphones out of range, about 9 minutes in all: back in range, many
/// do not connect to the PC by themselves. Bounded, because a page would
/// take headphones from a phone they went to meanwhile. Never for
/// headphones that were turned off or switched away: those connect by
/// themselves, and a page would take them from the phone they may be meant
/// for.
const AWAY_WAITS: [u64; 10] = [15, 30, 60, 60, 60, 60, 60, 60, 60, 60];
/// How often an idle wait checks that the USB controller still answers HCI
/// commands (silent stalls set `stalled` only when a command is sent)
const IDLE_CONTROLLER_CHECK: Duration = Duration::from_secs(30);

/// The attempts in all, None: no end while reconnecting is on (`away`
/// unlimited). `back_on`: the headphones were turned off and connected
/// again; `away`: the pages after the quick attempts (the developer setting)
fn reconnect_attempts(restarted: bool, back_on: bool, away: AwayReconnect) -> Option<u32> {
    if restarted {
        Some(RESTART_ATTEMPTS)
    } else if back_on {
        Some(LINK_LOSS_ATTEMPTS)
    } else {
        match away {
            AwayReconnect::Standard => Some(LINK_LOSS_ATTEMPTS + AWAY_WAITS.len() as u32),
            AwayReconnect::Repeat { times, .. } => Some(LINK_LOSS_ATTEMPTS + times),
            AwayReconnect::Unlimited { .. } => None,
            AwayReconnect::Off => Some(LINK_LOSS_ATTEMPTS),
        }
    }
}

/// The wait before `attempt` (counted from 1), as [`reconnect_attempts`]
fn reconnect_wait(attempt: u32, restarted: bool, back_on: bool, away: AwayReconnect) -> Duration {
    if restarted || back_on {
        return RECONNECT_WAIT;
    }
    let Some(i) = attempt.checked_sub(LINK_LOSS_ATTEMPTS + 1) else {
        return RECONNECT_WAIT;
    };
    match away {
        AwayReconnect::Standard => AWAY_WAITS.get(i as usize).map_or(RECONNECT_WAIT, |&s| Duration::from_secs(s)),
        AwayReconnect::Repeat { every, .. } | AwayReconnect::Unlimited { every } => every,
        AwayReconnect::Off => RECONNECT_WAIT,
    }
}

/// What the streaming loop does about the link
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkCheck {
    Fine,
    /// The device dropped the link: connect it again on the same stack
    Reconnect,
    /// The stack cannot be used any more: start a new one first
    Restart(&'static str),
    /// The PC is going to sleep and took the adapter (or the link) with it:
    /// stop the stack and wait for the resume, spending no attempt
    SleepThrough,
}

/// What connects again only with Reconnect automatically on: the device
/// gone, by itself or through the PC's sleep. A stack that stopped working is
/// recovered either way.
fn needs_auto_reconnect(check: LinkCheck) -> bool {
    matches!(check, LinkCheck::Reconnect | LinkCheck::SleepThrough | LinkCheck::Restart(RESUMED))
}

fn check_link(lost: bool, stalled: bool, stale: bool, suspending: bool) -> LinkCheck {
    if suspending {
        // A stack left from an earlier sleep is replaced after this one;
        // while the adapter still works, the stream goes on
        return if lost || stalled { LinkCheck::SleepThrough } else { LinkCheck::Fine };
    }
    if stale {
        LinkCheck::Restart(RESUMED)
    } else if stalled {
        LinkCheck::Restart(ADAPTER_STOPPED)
    } else if lost {
        LinkCheck::Reconnect
    } else {
        LinkCheck::Fine
    }
}

struct DeviceOffWait<'a> {
    host: &'a mut Arc<dyn Host>,
    addr: &'a str,
    max_media_payload: u16,
    fresh_stack: &'a mut bool,
    pipeline: &'a mut Option<Pipeline>,
    default_guard: &'a mut DefaultDeviceGuard,
    switch_default_again: &'a mut bool,
    output_mute: &'a mut OutputMute,
}

/// Headphones turned off: release Windows audio guards, notify Idle
/// (`status.device_off`), and wait for them to reconnect to the PC.
fn wait_after_device_off(inner: &Arc<Inner>, device: [u8; 6], ctx: DeviceOffWait<'_>) -> bool {
    tracing::info!("the headphones were turned off or disconnected themselves");
    inner.notify(StreamState::Idle, Msg::new("status.device_off"));
    play_through_windows(ctx.default_guard, ctx.switch_default_again, ctx.output_mute);
    if !wait_for_device(inner, ctx.host, device, ctx.addr, ctx.max_media_payload, ctx.fresh_stack, ctx.pipeline) {
        return false;
    }
    tracing::info!("the headphones connected again, resuming");
    true
}

/// Windows plays through the device before (its speakers) while the
/// headphones are away, as after Disconnect (#132)
fn play_through_windows(
    default_guard: &mut DefaultDeviceGuard,
    switch_default_again: &mut bool,
    output_mute: &mut OutputMute,
) {
    if default_guard.0.is_some() {
        *default_guard = DefaultDeviceGuard(None);
        *switch_default_again = true;
    }
    output_mute.tick(false);
}

fn should_wait_for_late_device_off(back_on: bool, restart_why: Option<&str>, lost_to_device: bool) -> bool {
    !back_on && restart_why.is_none() && lost_to_device
}

/// The headphones ended the link themselves (turned off). Headphones that
/// switch off release A2DP first and drop the link a moment later, so a
/// release is given that moment before reconnecting.
fn device_turned_off(inner: &Inner, host: &dyn Links) -> bool {
    let until = Instant::now() + Duration::from_millis(1500);
    loop {
        if host.lost_to_the_device() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        inner.wait_tick(Duration::from_millis(100));
    }
}

/// The headphones were turned off: nothing is sent until they connect to
/// the PC again (true). Across PC sleep or a stalled/unresponsive controller
/// while waiting, the stack is restarted so listening continues even if the
/// headphones stay off for a long time. False when the session is stopped,
/// automatic reconnecting is turned off, or the adapter cannot be restarted.
/// Another saved device that connects to the PC meanwhile is announced
/// ([`ServiceEvent::OtherDeviceBack`]): the core starts its session, which
/// ends this one (issue #86: with two devices, turning on the other one
/// connected nothing).
fn wait_for_device(
    inner: &Arc<Inner>,
    host: &mut Arc<dyn Host>,
    device: [u8; 6],
    addr: &str,
    max_media_payload: u16,
    fresh_stack: &mut bool,
    pipeline: &mut Option<Pipeline>,
) -> bool {
    inner.waiting_for_device();
    host.device_came_back(device);
    if let Some(p) = pipeline.take()
        && let Some(s) = p.stop()
    {
        host.return_media_sink(s);
    }
    let t = Instant::now();
    let mut last_probe = Instant::now();
    let mut restart_failures = 0u32;
    let back = loop {
        inner.wait_tick(Duration::from_millis(200));
        if inner.stop_requested() || !inner.auto_reconnect() {
            break false;
        }
        let restart_why = if inner.power.suspending() {
            inner.shutdown_host_for_sleep();
            if !inner.wait_for_resume() || !inner.auto_reconnect() {
                break false;
            }
            Some(if inner.power.stale() { RESUMED } else { ADAPTER_STOPPED })
        } else if inner.power.stale() {
            Some(RESUMED)
        } else if host.stalled() {
            Some(ADAPTER_STOPPED)
        } else if last_probe.elapsed() >= IDLE_CONTROLLER_CHECK {
            last_probe = Instant::now();
            (!host.controller_responds(crate::service::CONTROLLER_PROBE)).then_some(ADAPTER_STOPPED)
        } else {
            None
        };
        if let Some(why) = restart_why {
            match inner.restart_host(why, max_media_payload) {
                Ok(h) => {
                    h.set_restore_volume(inner.saved_volume(addr));
                    h.set_media_keys(inner.media_keys());
                    *host = h;
                    *fresh_stack = true;
                    restart_failures = 0;
                    last_probe = Instant::now();
                }
                Err(_) if inner.power.suspending() => continue,
                Err(m) => {
                    restart_failures += 1;
                    tracing::warn!(
                        "device off: stack restart failed ({restart_failures}/{RESTART_ATTEMPTS}): {}",
                        m.english()
                    );
                    if restart_failures >= RESTART_ATTEMPTS {
                        break false;
                    }
                    inner.wait_tick(RECONNECT_WAIT);
                    continue;
                }
            }
        }
        match host.link_came_up() {
            Some(a) if a == device => break true,
            Some(a) if is_saved(inner, a) => {
                tracing::info!("device off: {} connected to the PC instead", bt_api::addr_str(&a));
                inner.other_device_back(a);
            }
            Some(a) => tracing::debug!("device off: {} connected, not a saved device", bt_api::addr_str(&a)),
            None => {}
        }
    };
    tracing::debug!("device off: waited {} s, back {back}", t.elapsed().as_secs());
    inner.done_waiting_for_device(back);
    back
}

/// A device saved on Audio Devices (classic)
fn is_saved(inner: &Inner, addr: [u8; 6]) -> bool {
    let a = bt_api::addr_str(&addr);
    crate::devices::load(inner.config_dir()).iter().any(|d| d.address.eq_ignore_ascii_case(&a))
}

/// The PC is going to sleep: the stack is shut down quietly (the pipeline's
/// media sink belongs to it) and the session waits for the resume. Returns
/// why the stack is then started anew, None when the session was stopped.
fn sleep_through(inner: &Inner, pipeline: &mut Option<Pipeline>) -> Option<&'static str> {
    tracing::info!("the PC is going to sleep, reconnecting after it resumes");
    if let Some(p) = pipeline.take() {
        let _ = p.stop();
    }
    inner.shutdown_host_for_sleep();
    let t = Instant::now();
    if !inner.wait_for_resume() {
        tracing::debug!("sleep: stopped while waiting for the resume");
        return None;
    }
    tracing::debug!("sleep: resumed after {} s, stack stale {}", t.elapsed().as_secs(), inner.power.stale());
    Some(if inner.power.stale() { RESUMED } else { ADAPTER_STOPPED })
}

/// A Bluetooth failure on a Realtek adapter that runs its ROM code is the
/// missing firmware, whatever the step that failed (issue #81: the adapter
/// opens and HCI comes up, then nothing connects or streams)
fn rom_or(host: &dyn Adapter, msg: Msg) -> Msg {
    if !host.realtek_rom_firmware() {
        return msg;
    }
    tracing::warn!("{}: the Realtek firmware is not loaded", msg.english());
    Msg::new("firmware.rom_running")
}

/// The SDP records of the device streamed to, asked once a session: for
/// the vendor checks and the device's Services tag
/// ([`Inner::learn_services`])
enum Records {
    NotAsked,
    /// The services thread asks
    Asking(std::sync::mpsc::Receiver<Option<Vec<SdpRecord>>>),
    Known(Option<Vec<SdpRecord>>),
}

impl Records {
    fn get(&mut self, host: &dyn Sdp, device: [u8; 6]) -> Option<&[SdpRecord]> {
        if let Records::Asking(rx) = self {
            let got = rx.recv_timeout(bt_config::SDP_SERVICES_DEADLINE + Duration::from_secs(3)).ok().flatten();
            // Its query failed (the link went down meanwhile): asked again
            *self = if got.is_some() { Records::Known(got) } else { Records::NotAsked };
        }
        if let Records::NotAsked = self {
            *self = Records::Known(ask_records(host, device));
        }
        match self {
            Records::Known(r) => r.as_deref(),
            _ => None,
        }
    }

    /// Whether the records were asked for and came
    fn known(&self) -> bool {
        matches!(self, Records::Known(Some(_)))
    }

    /// The records known now, taken (for the services thread)
    fn take_known(&mut self) -> Option<Vec<SdpRecord>> {
        match std::mem::replace(self, Records::NotAsked) {
            Records::Known(r) => r,
            other => {
                *self = other;
                None
            }
        }
    }
}

/// The device's SDP records; a moment's wait while the dialog's query runs
fn ask_records(host: &dyn Sdp, device: [u8; 6]) -> Option<Vec<SdpRecord>> {
    for _ in 0..5 {
        match host.device_services(device) {
            Ok(r) => return Some(r),
            Err(bt_api::ServicesError::Busy) => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => {
                tracing::info!("SDP records not known ({e:?})");
                return None;
            }
        }
    }
    tracing::info!("SDP records not known (another query runs)");
    None
}

/// The device's LE keys (None: its pairing gave none) and their bond's
/// generation ([`bt_api::LeKeys::generation`], else
/// [`crate::le_gatt_check::NO_KEYS`]) when its LE side is due a look for LE
/// Audio; None, with why at debug,
/// when not. `again`: whatever its record says (developer mode).
fn le_check_due(
    inner: &Inner,
    host: &dyn Host,
    req: &StreamRequest,
    remote: &RemoteCaps,
    again: bool,
    stopped: &dyn Fn() -> bool,
) -> Option<(Option<bt_api::LeKeys>, u32)> {
    use crate::le_gatt_check::{Gates, NO_KEYS, due};
    let addr = bt_api::addr_str(&req.device);
    let mut gates = Gates {
        le_ready: host.le_ready(),
        iso: host.le_iso_buffers().1 > 0,
        sinks_in_use: remote.audio_sinks_in_use > 0,
        stopped: stopped(),
        // Asked below, once the cheap gates passed
        keys: true,
        due: true,
        ..Gates::default()
    };
    let mut keys = None;
    if gates.blocked().is_none() {
        keys = match host.le_keys(req.device) {
            Some(Ok(k)) if k.ltk.is_some() => Some(k),
            Some(Ok(_)) => {
                tracing::debug!("LE Audio check: its LE keys have no LTK");
                None
            }
            Some(Err(why)) => {
                tracing::debug!("LE Audio check: no LE keys ({why:?})");
                None
            }
            None => None,
        };
        let bond = keys.as_ref().map_or(NO_KEYS, |k| k.generation);
        // Without keys: only the adverts of vivo earbuds (le_gatt_check::step)
        gates.other_identity = keys.as_ref().is_some_and(|k| k.identity_addr != req.device);
        gates.le_side_saved = inner.le_side_saved(&addr);
        gates.due = again || due(inner.le_gatt_record(&addr).as_ref(), bond);
        gates.le_busy = host.le_devices().iter().any(|d| d.connected) || host.le_broadcast_streaming();
    }
    if let Some(why) = gates.blocked() {
        tracing::debug!("LE Audio check: not done: {why}");
        return None;
    }
    Some((keys, keys.as_ref().map_or(NO_KEYS, |k| k.generation)))
}

/// The record of a look at the device's LE side, and its LE Audio side saved
/// when found ([`Inner::add_le_side`])
fn le_gatt_checked(inner: &Inner, addr: &str, name: &str, bond: u32, outcome: crate::le_gatt_check::Outcome) {
    use crate::le_gatt_check::{MAX_TRIES, Outcome, Record};
    let Some(record) = Record::after(inner.le_gatt_record(addr).as_ref(), bond, outcome) else { return };
    if outcome == Outcome::Failed {
        tracing::info!("LE Audio check: {} of {MAX_TRIES} tries failed", record.tries);
    }
    inner.set_le_gatt_record(addr, record);
    match outcome {
        Outcome::LeAudio => inner.add_le_side(addr, name),
        Outcome::BroadcastSink => tracing::info!(
            "LE Audio check: BASS without LE Audio streaming: an Auracast receiver only, listed for the assistant"
        ),
        _ => {}
    }
}

/// A saved classic device a scan saw advertising over LE (connectable, no
/// LE Audio service in its adverts): its LE side looked at now, with the
/// keys of its classic pairing, when its record says so. Some speakers
/// (Avantree Harmony A2: BASS only) advertise over LE only while no classic
/// link is up, so the look before a classic stream does not find them.
/// Runs on a thread of its own; never a pairing ([`crate::le_gatt_check`]).
pub(crate) fn look_from_scan(
    inner: &Arc<Inner>,
    host: &Arc<dyn Host>,
    seen: &bt_api::LeScanResult,
    saved: &[crate::devices::SavedDevice],
) {
    use crate::le_gatt_check::{due_for_bass, look};
    if !seen.connectable || !host.le_ready() {
        return;
    }
    let id = seen.identity.unwrap_or(seen.addr).addr;
    let Some(d) = saved.iter().find(|d| bt_api::parse_addr(&d.address) == Some(id)) else { return };
    let addr = d.address.to_uppercase();
    if inner.le_side_saved(&addr) {
        return;
    }
    let keys = match host.le_keys(id) {
        Some(Ok(k)) if k.ltk.is_some() && k.identity_addr == id => k,
        _ => return,
    };
    if !due_for_bass(inner.le_gatt_record(&addr).as_ref(), keys.generation) {
        return;
    }
    if host.le_devices().iter().any(|d| d.connected) || host.le_broadcast_streaming() {
        tracing::info!("LE scan: {addr}'s LE side not looked at: another LE link is in use");
        return;
    }
    let (inner, host, name, at) = (inner.clone(), host.clone(), d.name.clone(), seen.addr);
    let spawned = std::thread::Builder::new().name("le-side-look".into()).spawn(move || {
        tracing::info!("LE scan: {} seen over LE, its LE side looked at", crate::diag::quoted(&name));
        let outcome = look(&*host, &keys, Some(at), &|| false);
        le_gatt_checked(&inner, &addr, &name, keys.generation, outcome);
    });
    if let Err(e) = spawned {
        tracing::warn!("LE scan: cannot start the look at an LE side: {e}");
    }
}

/// Earbuds of a vendor's protocol by [`vendor::Vendor::claim_with`], never
/// by their name. Developer mode may say always or never.
/// `kept`: the vendor remembered from an earlier connection.
fn vendor_made(
    host: &dyn Sdp,
    req: &StreamRequest,
    records: &mut Records,
    kept: Option<&str>,
    vendor_codec_ids: &[u32],
    id: &str,
) -> bool {
    vendor_told(host, req, records, kept, vendor_codec_ids, id, true)
}

/// As [`vendor_made`]; `log_others`: also logs the Device ID of earbuds
/// that are not the vendor's
fn vendor_told(
    host: &dyn Sdp,
    req: &StreamRequest,
    records: &mut Records,
    kept: Option<&str>,
    vendor_codec_ids: &[u32],
    id: &str,
    log_others: bool,
) -> bool {
    let Some(v) = vendor::vendor(id) else { return false };
    match vendor::mode(id) {
        vendor::Mode::Never => {
            tracing::info!("{}: left alone (developer mode)", v.name);
            return false;
        }
        vendor::Mode::Always => {
            tracing::info!("{}: its protocol whatever the Device ID (developer mode)", v.name);
            return true;
        }
        vendor::Mode::Auto => {}
    }
    let listed = records.get(host, req.device);
    let d = listed.and_then(bt_api::device_id);
    // Earbuds whose Device ID names their chip's maker (vivo TWS 5 Pro:
    // Bestechnic, issue #814) are theirs by their own service, for the
    // vendors that say so (Vendor::service_over_device_id)
    let claim = v.claim_with(req.device, d, listed.is_some_and(|r| v.lists_own_service(r)), kept, vendor_codec_ids);
    match d {
        _ if !claim.theirs() && !log_others => {}
        _ if claim == vendor::Claim::AddressBlock => tracing::info!("{}: address block theirs", v.name),
        None if claim == vendor::Claim::VendorCodec => {
            tracing::info!("{}: no Device ID from the device, their vendor codec listed", v.name)
        }
        None if claim == vendor::Claim::EarlierDeviceId => {
            tracing::info!("{}: no Device ID from the device this time, theirs by an earlier connection", v.name)
        }
        None if claim.theirs() => {
            tracing::info!("{}: no Device ID from the device, their own service listed", v.name)
        }
        None => tracing::info!("{}: no Device ID from the device, left alone", v.name),
        Some(d) => tracing::info!(
            "{}: Device ID {}:{:04X}:{:04X} ({})",
            v.name,
            d.source,
            d.vendor,
            d.product,
            match claim {
                vendor::Claim::DeviceId => "theirs",
                vendor::Claim::VendorCodec => "another maker's, their vendor codec listed",
                vendor::Claim::ServiceOverDeviceId => "another maker's, their own service listed",
                _ => "not theirs",
            }
        ),
    }
    claim.theirs()
}

/// Whether the vendor claims the device or only developer mode's Always
/// selected it. Logs nothing.
fn control_pick(
    host: &dyn Sdp,
    req: &StreamRequest,
    records: &mut Records,
    kept: Option<&str>,
    vendor_codec_ids: &[u32],
    v: &vendor::Vendor,
) -> vendor::control::Pick {
    if vendor::mode(v.id) != vendor::Mode::Always {
        return vendor::control::Pick::Claimed;
    }
    let listed = records.get(host, req.device);
    let d = listed.and_then(bt_api::device_id);
    if v.claim_with(req.device, d, listed.is_some_and(|r| v.lists_own_service(r)), kept, vendor_codec_ids).theirs() {
        vendor::control::Pick::Claimed
    } else {
        vendor::control::Pick::Always
    }
}

/// Earbuds no maker's Device ID or own service claims: the makers of
/// [`vendor::probe::PROBES`] whose earbuds these may be, added to `list` to
/// be probed in turn ([`vendor::control::Pick::Probed`]), unless their
/// protocol is used only in developer mode and that is off. The one an
/// earlier connection's probe found goes first, as claimed. How many were
/// added.
fn probe_makers(
    inner: &Inner,
    host: &dyn Sdp,
    req: &StreamRequest,
    records: &mut Records,
    kept: Option<&str>,
    vendor_codec_ids: &[u32],
    list: &mut Vec<(vendor::control::Pick, &'static str, &'static vendor::control::Control)>,
) -> usize {
    use vendor::control::Pick;
    if list.iter().any(|&(pick, ..)| pick == Pick::Claimed) {
        return 0;
    }
    let Some(records) = records.get(host, req.device) else { return 0 };
    let found_before = inner.kept_probed(&bt_api::addr_str(&req.device));
    let mut added = 0;
    for id in vendor::probe::candidates(req.device, records, kept, vendor_codec_ids) {
        let Some(v) = vendor::vendor(id) else { continue };
        let Some(control) = v.control_in(inner.developer()) else { continue };
        let pick = if found_before.as_deref() == Some(id) {
            tracing::info!("{}: an earlier connection's probe found the earbuds theirs", v.name);
            Pick::Claimed
        } else {
            Pick::Probed
        };
        list.push((pick, v.name, control));
        added += 1;
    }
    added
}

/// Earbuds no maker's Device ID or own service claims: the maker found by
/// its LE advertisement alone ([`vendor::probe::advertised`]) added last to
/// `list`, while LE runs and unless its protocol is used only in developer
/// mode and that is off. Its session scans once, briefly and quietly, and
/// opens nothing without a match. Whether it was added.
fn advertised_maker(
    inner: &Inner,
    host: &dyn Host,
    req: &StreamRequest,
    records: &mut Records,
    kept: Option<&str>,
    vendor_codec_ids: &[u32],
    list: &mut Vec<(vendor::control::Pick, &'static str, &'static vendor::control::Control)>,
) -> bool {
    use vendor::control::Pick;
    // A maker claims them, or developer mode's Always names one: no scan
    if list.iter().any(|&(pick, ..)| matches!(pick, Pick::Claimed | Pick::Always)) {
        return false;
    }
    let le = host.gatt_ready();
    let Some(records) = records.get(host, req.device) else { return false };
    let Some(v) = vendor::probe::advertised(req.device, records, kept, vendor_codec_ids, le).and_then(vendor::vendor)
    else {
        return false;
    };
    let Some(control) = v.control_in(inner.developer()) else { return false };
    if list.iter().any(|&(_, name, _)| name == v.name) {
        return false;
    }
    tracing::info!("{}: tried last, by its LE advertisement", v.name);
    list.push((Pick::Advertised, v.name, control));
    true
}

/// Whether the device lists a codec AirPods never offer (they list SBC and AAC)
fn lists_codec_airpods_lack(remote: &RemoteCaps) -> bool {
    CodecKind::ALL.iter().any(|&k| !matches!(k, CodecKind::Sbc | CodecKind::SbcXq | CodecKind::Aac) && remote.has(k))
}

fn connect_error(f: Option<ConnectFailure>) -> Msg {
    Msg::new(match f {
        Some(ConnectFailure::Stalled) => "error.btstack_no_answer",
        Some(ConnectFailure::NoAnswer) => "error.connect_no_answer",
        Some(ConnectFailure::LinkLost) => "error.connect_link_lost",
        Some(ConnectFailure::Refused) => "error.connect_refused",
        Some(ConnectFailure::AuthFailed) => "error.connect_auth_failed",
        _ => "error.pairing_hint",
    })
}

/// How long a source-timed stream waits for its piconet clock reading
const PICONET_CLOCK_WAIT: Duration = Duration::from_millis(1500);

/// The A2DP link's piconet clock reading. Read Clock goes out when the
/// sink's capabilities arrive (bt-host); on a busy controller its answer can
/// come after AVDTP OPEN, so this waits up to [`PICONET_CLOCK_WAIT`], unless
/// the controller does not have the command.
fn piconet_clock(host: &dyn Adapter) -> Option<(u32, Instant)> {
    let deadline = Instant::now() + PICONET_CLOCK_WAIT;
    loop {
        let link = host.stats().link();
        let reading = link.piconet_clock;
        if reading.is_none() && link.piconet_clock_unavailable {
            tracing::error!(
                "aptX Adaptive: this Bluetooth adapter does not report the piconet clock, which a source-timed \
                 stream needs: turn Source-timed off on the codec's card"
            );
            return None;
        }
        if reading.is_some() || Instant::now() >= deadline {
            if reading.is_none() {
                tracing::error!(
                    "aptX Adaptive: no piconet clock reading within {} ms, which a source-timed stream needs",
                    PICONET_CLOCK_WAIT.as_millis()
                );
            }
            return reading;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The rate a `kind` stream to `remote` runs at for the `preferred` one
/// (the codec's own pick, [`codec::Negotiate::pick_rate`])
fn picked_rate(remote: &RemoteCaps, kind: CodecKind, preferred: u32, quality: codec::Quality) -> u32 {
    codec::descriptor(kind).map_or(preferred, |c| c.pick_rate(remote.offer_or_none(kind), preferred, quality))
}

/// The bit depth of a `kind` stream to `remote` at `rate`
/// ([`codec::Negotiate::bits`]): LDAC, aptX HD and LHDC V5 (when the sink
/// has 24-bit) carry 24-bit unless 16-bit is wanted (`want_16`: the
/// profile says 16, or a 16-bit source is matched); aptX Adaptive always;
/// SSC by its mode (96 kHz 24-bit, 44.1 kHz 16-bit, 48 kHz either)
fn stream_bits(remote: &RemoteCaps, kind: CodecKind, rate: u32, want_16: bool) -> u8 {
    codec::descriptor(kind).map_or(16, |c| c.bits(remote.offer_or_none(kind), rate, want_16))
}

/// The codec's encoder has an adaptive bit rate that follows the send queue
/// (LDAC, LHDC V5, aptX Adaptive, SSC; [`codec::Negotiate::abr_capable`])
fn abr_capable(kind: CodecKind) -> bool {
    codec::descriptor(kind).is_some_and(|c| c.abr_capable())
}

/// The encoder of `kind` is built in
pub(crate) fn built_in(kind: CodecKind) -> bool {
    codec::descriptor(kind).is_some()
}

/// The low latency mode a `kind` encoder set up with `peer` runs in, which
/// wants packets to wait less in the send queue ([`codec::Codec::low_latency`])
fn low_latency(kind: CodecKind, peer: &PeerParams) -> Option<&'static str> {
    codec::descriptor(kind).and_then(|c| c.low_latency(peer))
}

/// A further headphone's stream (more headphones, developer mode,
/// [`crate::multi_out`]): the codec chosen for it where it lists that one,
/// else Auto's for several headphones ([`crate::multi_out::auto_codec`]:
/// a modest one, capped to the budget), at the stream's capture rate where
/// the codec has it. `req` is the stream's; its codec choices and settings
/// are its own headphones' and not used. ABR is on where the codec has it.
/// Returns the configuration, the encoder setup without its media payload
/// size, and the budget Auto kept to (None: the codec chosen).
pub(crate) fn extra_codec(
    host: &dyn Adapter,
    req: &StreamRequest,
    remote: &RemoteCaps,
    capture_rate: u32,
    channels: u32,
    pick: crate::multi_out::ExtraPick,
) -> Result<(Configuration, EncoderConfig, Option<crate::multi_out::Budget>), String> {
    let mut req = req.clone();
    req.codec = None;
    req.codec_forced = false;
    req.codec_values.clear();
    req.sample_rate = None;
    req.bit_depth = None;
    req.quality = Quality::High;
    req.options = codec::CodecOptions::new();
    let (remote, _) = without_developer_codecs(&req, remote.clone());
    let chosen = pick.choice.filter(|&k| built_in(k) && remote.has(k));
    if let Some(k) = pick.choice.filter(|_| chosen.is_none()) {
        tracing::info!("more headphones: {} chosen but not offered by the headphones, Auto instead", k.name());
    }
    let (kind, budget) = match chosen {
        Some(k) => (k, None),
        None => match crate::multi_out::auto_codec(&remote, pick.primary, pick.budget) {
            Some(k) => (k, Some(pick.budget)),
            None => (remote.best_in(&req.auto_order).ok_or("no codec both sides have")?, None),
        },
    };
    // Auto's budget: 48 kHz at most (96 kHz doubles aptX Adaptive's rate)
    let top = if budget.is_some() { kind.max_sample_rate().min(48000) } else { kind.max_sample_rate() };
    let rate = picked_rate(&remote, kind, capture_rate.min(top), req.quality);
    let bits = stream_bits(&remote, kind, rate, false);
    let asks = asks(&req, kind, &remote);
    let config =
        remote.configuration_with(kind, rate, channels, bits, asks, req.sbc_params(kind)).map_err(|e| e.to_string())?;
    let mut encoder = EncoderConfig {
        sample_rate: rate,
        channels,
        quality: req.quality.for_codec(kind),
        mtu: 0,
        bits_per_sample: bits,
        // One radio carries every stream: where the codec can step down when
        // its queue backs up, it does, whatever the stream's profile says
        abr: abr_capable(kind),
        peer: peer_params(host, &remote, kind, channels, &req),
    };
    if let Some(b) = budget {
        apply_budget(kind, b, &mut encoder);
    }
    tracing::info!(
        "more headphones: {} ({})",
        kind.name(),
        match budget {
            Some(b) => format!("Auto, {b:?} budget"),
            None if chosen.is_some() => "chosen".into(),
            None => "Auto, no codec within the budget".into(),
        }
    );
    Ok((config, encoder, budget))
}

/// A further headphone's `kind` stream within `budget` (more headphones):
/// the codec's own bit rate for it ([`codec::Codec::apply_budget`])
fn apply_budget(kind: CodecKind, budget: crate::multi_out::Budget, encoder: &mut EncoderConfig) {
    if let Some(c) = codec::descriptor(kind) {
        c.apply_budget(budget.level(), encoder);
    }
}

fn peer_params(
    host: &dyn Adapter,
    remote: &RemoteCaps,
    kind: CodecKind,
    channels: u32,
    req: &StreamRequest,
) -> PeerParams {
    let mut peer = peer_inputs(remote, kind, channels, req);
    if timed_by_link_clock(kind, &peer) {
        peer.link_clock = piconet_clock(host);
    }
    peer
}

/// A `kind` stream set up with `peer` is timed by the link's clock (aptX
/// Adaptive source-timed, [`codec::Codec::timed_by_link_clock`])
fn timed_by_link_clock(kind: CodecKind, peer: &PeerParams) -> bool {
    codec::descriptor(kind).is_some_and(|c| c.timed_by_link_clock(peer))
}

/// [`peer_params`] but the link clock reading: what the sink lists, and
/// the codec's own inputs ([`codec::Codec::peer`]) as the SET_CONFIGURATION
/// took them (configuration_with)
fn peer_inputs(remote: &RemoteCaps, kind: CodecKind, channels: u32, req: &StreamRequest) -> PeerParams {
    let codec = codec::descriptor(kind);
    let ignore_sink_max = codec::dev::overrides().ignore_sink_max;
    let mut peer = PeerParams::default();
    peer.listed_key = remote.listed_key(ignore_sink_max);
    if let Some(c) = codec {
        let ask = stream_ask(req, kind);
        let inputs = codec::PeerInputs {
            offer: remote.offer_or_none(kind),
            ask: &ask,
            channels,
            asks: asks(req, kind, remote),
            unlisted: remote.is_unlisted(kind),
        };
        let notes = c.peer(&inputs, &mut peer);
        for n in notes {
            tracing::warn!("{n}");
        }
    }
    tracing::debug!(
        "peer: {} sbc bitpool {}..{} (wanted {}/{} xq), aac max {} bps, lhdc v5 limits {:?}, {peer:?}",
        kind.name(),
        remote.sbc_min_bitpool(),
        remote.sbc_max_bitpool(),
        req.options.u8("sbc_bitpool"),
        req.options.u8("sbcxq_bitpool"),
        remote.aac_max_bitrate(),
        remote.lhdcv5_bitrate_limits()
    );
    // Developer mode: the encoder goes by the quality, not the sink's
    // maximum (LHDC V5's P7[5:4], AAC's bit rate, Opus 05's, the SBC
    // bitpool); the SET_CONFIGURATION still echoes the sink's (issue #237)
    if ignore_sink_max && let Some(c) = codec {
        if c.sink_max_listed(&peer) {
            tracing::warn!("{}: ignoring the sink's maximum bit rate (developer mode)", kind.name());
        }
        c.ignore_sink_max(&mut peer);
    }
    peer
}

#[derive(Debug)]
enum ConfigFailure {
    /// No configuration of the codec for this capture
    Build(ConfigError),
    /// BTstack or the device refused it, or no answer
    Host(ConfigureError),
}

/// SET_CONFIGURATION of a `kind` stream; the media payload size
#[allow(clippy::too_many_arguments)]
fn configure_stream(
    host: &dyn A2dpSource,
    remote: &RemoteCaps,
    kind: CodecKind,
    sample_rate: u32,
    channels: u32,
    bits: u8,
    asks: caps::Asks,
    sbc: codec::sbc::SbcParams,
) -> Result<(Configuration, u16), ConfigFailure> {
    let config =
        remote.configuration_with(kind, sample_rate, channels, bits, asks, sbc).map_err(ConfigFailure::Build)?;
    let mtu = host.configure(&crate::a2dp_stack::set_configuration(&config)).map_err(ConfigFailure::Host)?;
    Ok((config, mtu))
}

/// What the codec makes of a SET_CONFIGURATION with `asks` that failed as
/// `failure` ([`codec::Negotiate::on_refusal`]); only the device's (or
/// BTstack's) refusal or no answer count
fn refusal_retry(kind: CodecKind, failure: &ConfigFailure, asks: caps::Asks) -> codec::Retry {
    let refusal = match failure {
        ConfigFailure::Host(ConfigureError::Refused) => codec::Refusal::Refused,
        ConfigFailure::Host(ConfigureError::NoAnswer) => codec::Refusal::NoAnswer,
        _ => return codec::Retry::No,
    };
    codec::descriptor(kind).map_or(codec::Retry::No, |c| c.on_refusal(refusal, asks))
}

/// The codec to connect again for after `kind` was refused (SBC XQ by a
/// device that lists dual channel but does not take it: plain SBC), when
/// the codec was Auto or codec fallback is on
fn refusal_fallback(
    kind: CodecKind,
    failure: &ConfigFailure,
    asks: caps::Asks,
    requested: Option<CodecKind>,
    fallback: bool,
) -> Option<CodecKind> {
    match refusal_retry(kind, failure, asks) {
        codec::Retry::FallBackTo(to) if requested.is_none() || fallback => Some(to),
        _ => None,
    }
}

/// What was refused, when the same configuration is worth one more
/// connection (aptX Adaptive source-timed: the Bose QC Ultra refuses it now
/// and then, AVDTP error 0x81, and takes it on the next connection)
fn refusal_same_again(kind: CodecKind, failure: &ConfigFailure, asks: caps::Asks) -> Option<&'static str> {
    match refusal_retry(kind, failure, asks) {
        codec::Retry::SameAgain { what } => Some(what),
        _ => None,
    }
}

#[cfg(test)]
fn sbc_xq_fallback(kind: CodecKind, failure: &ConfigFailure, requested: Option<CodecKind>, fallback: bool) -> bool {
    refusal_fallback(kind, failure, caps::Asks::default(), requested, fallback).is_some()
}

#[cfg(test)]
fn source_timed_retry(kind: CodecKind, failure: &ConfigFailure, asks: caps::Asks) -> bool {
    refusal_same_again(kind, failure, asks).is_some()
}

/// `remote` as the profile asks for it: `forced` usable, the codec chosen
/// on its card though the device does not offer it, and `unlisted`'s
/// settings not held to what the device lists (its card's "Show only
/// supported options" off; issue #86)
/// Outside developer mode (`req.developer_codecs` off) its codecs
/// ([`CodecKind::developer_only`], issue #86) are left out of the device's,
/// as if it did not offer them. Also the one of them requested, if any.
fn without_developer_codecs(req: &StreamRequest, remote: RemoteCaps) -> (RemoteCaps, Option<CodecKind>) {
    if req.developer_codecs {
        return (remote, None);
    }
    (remote.without_developer_codecs(), req.codec.filter(|k| k.developer_only()))
}

/// The choice with the reason for a codec of developer mode left out
/// (`blocked`): developer mode, not the device
fn developer_reason(
    chosen: Result<caps::Choice, Option<(CodecKind, Unavailable)>>,
    blocked: Option<CodecKind>,
) -> Result<caps::Choice, Option<(CodecKind, Unavailable)>> {
    let why = |r: Option<(CodecKind, Unavailable)>| match r {
        Some((k, _)) if Some(k) == blocked => Some((k, Unavailable::DeveloperMode)),
        r => r,
    };
    match chosen {
        Ok(c) => Ok(caps::Choice { replaced: why(c.replaced), ..c }),
        Err(e) => Err(why(e)),
    }
}

fn as_asked(remote: RemoteCaps, forced: Option<CodecKind>, unlisted: Option<CodecKind>) -> RemoteCaps {
    let remote = match forced.map(|k| (k, remote.forcing(k))) {
        Some((kind, Some(caps))) => {
            tracing::warn!("codec: forcing {}, which the device does not list", kind.name());
            caps
        }
        _ => remote,
    };
    match unlisted {
        Some(kind) => remote.unlisted(kind),
        None => remote,
    }
}

/// What the profile asks of a `kind` stream, as the codec's own policy
/// reads it
fn stream_ask(req: &StreamRequest, kind: CodecKind) -> codec::StreamAsk<'_> {
    codec::StreamAsk {
        named: req.codec == Some(kind),
        abr: req.abr,
        wanted: caps::Asks {
            vbr: req.abr,
            lhdcv5_low_latency: req.options.bool("lhdcv5_low_latency"),
            aptxad_source_timed: req.options.bool("aptxad_source_timed"),
        },
        sbc: req.sbc_params(kind),
        sbc_bitpool: req.options.u8("sbc_bitpool"),
        sbcxq_bitpool: req.options.u8("sbcxq_bitpool"),
        options: &req.options,
    }
}

/// What the profile asks of the configuration of a `kind` stream
/// (configuration_with; peer_params takes the same): the codec's own
/// features ([`codec::Negotiate::asks`]): AAC's variable bit rate by name
/// with ABR where the sink lists it, LHDC V5's low latency (issue #543),
/// aptX Adaptive's source-timed (everyone's since issue #671)
fn asks(req: &StreamRequest, kind: CodecKind, remote: &RemoteCaps) -> caps::Asks {
    codec::descriptor(kind)
        .map_or_else(caps::Asks::default, |c| c.asks(&stream_ask(req, kind), remote.offer_or_none(kind)))
}

/// The ABR of a `kind` stream configured with `asks`
/// ([`codec::Codec::stream_abr`]): the profile's switch where the encoder
/// has one, AAC's variable bit rate, SBC's adaptive bitpool only when the
/// profile names that codec
fn stream_abr(req: &StreamRequest, kind: CodecKind, asks: caps::Asks) -> bool {
    codec::descriptor(kind).is_some_and(|c| c.stream_abr(&stream_ask(req, kind), asks))
}

/// SBC / SBC XQ adaptive bitpool: only when the profile asks for that codec
/// itself with ABR on. A profile's ABR was LDAC's and LHDC V5's: Auto, or a
/// fallback from LDAC, landing on SBC keeps today's fixed bitpool.
#[cfg(test)]
fn sbc_abr(req: &StreamRequest, kind: CodecKind) -> bool {
    matches!(kind, CodecKind::Sbc | CodecKind::SbcXq) && stream_abr(req, kind, caps::Asks::default())
}

/// The format Windows plays `source` in (the render device's), for matching
/// it (`DevOverrides::match_source`); None for the test tone or when it
/// cannot be read
fn source_mix(source: &SourceRequest) -> Option<audio_capture::MixFormat> {
    match source {
        SourceRequest::SystemLoopback | SourceRequest::Application { .. } => session_host::devices::mix_format(None),
        SourceRequest::VirtualDevice { id, .. }
        | SourceRequest::OutputDevice { id, .. }
        | SourceRequest::InputDevice { id, .. }
            if !id.is_empty() =>
        {
            session_host::devices::mix_format(Some(id))
        }
        SourceRequest::AsioBridge => audio_capture::asio_bridge::current_mix(),
        _ => None,
    }
}

/// Clears what the TWS mixer shows of a classic stream's capture when the
/// stream ends ([`start_pipeline`] sets it). Classic surround's part is
/// taken as the stream starts: what it clears is what that start set.
struct TwsLive {
    classic: bool,
}

impl TwsLive {
    fn new() -> TwsLive {
        TwsLive { classic: crate::matrix_mix::classic_part() != pipeline::mix::StereoPart::Front }
    }
}

impl Drop for TwsLive {
    fn drop(&mut self) {
        crate::matrix_mix::set_live(crate::matrix_mix::Target::Tws, None);
        if self.classic {
            crate::matrix_mix::set_live(crate::matrix_mix::Target::Auracast, None);
        }
    }
}

/// Starts the encode thread; ABR as the encoder runs it (and the TWS
/// matrix mixer when it is on)
/// What [`swap_encoder`] keeps: the link's configuration, the capture's
/// input and the host
struct SwapLink<'a> {
    config: &'a Configuration,
    remote: &'a RemoteCaps,
    input: &'a SharedInput,
    host: &'a dyn Host,
    bypass_dsp: bool,
}

/// A new encoder for `encoder_config` in place of the running one, on the
/// same link and capture (an SBC bitpool change, a bit rate test's step);
/// `info` gets its bit rate and details. Ok: ABR runs in it.
fn swap_encoder(
    pipeline: &mut Option<Pipeline>,
    kind: CodecKind,
    encoder_config: &EncoderConfig,
    (input_format, input_mask): (Format, u32),
    link: &SwapLink<'_>,
    info: &mut StreamInfo,
) -> Result<bool, Msg> {
    // The same stream goes on: the new pipeline takes over its RTP
    // timestamps and sequence
    let Some((sink, at)) = pipeline.take().and_then(Pipeline::stop_at) else {
        return Err(Msg::new("error.encode_thread"));
    };
    let encoder = match codec::create(kind, encoder_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("encoder: {e}");
            link.host.return_media_sink(sink);
            return Err(Msg::new("error.encoder_init"));
        }
    };
    let abr = encoder.abr_active();
    info.bitrate_kbps = encoder.bitrate_kbps();
    info.bitrate_capped = encoder.bitrate_capped();
    let (mtu, rate) = (encoder_config.mtu, encoder_config.sample_rate);
    info.details = Some(Box::new(codec_details(kind, link.config, link.remote, &*encoder, mtu, rate)));
    let channels = encoder_config.channels;
    let (p, new_input) =
        start_pipeline_from(encoder, input_format, input_mask, channels, mtu, (sink, Some(at)), link.host, link.bypass_dsp);
    if let Ok(mut i) = link.input.0.lock() {
        *i = new_input;
    }
    *pipeline = Some(p);
    Ok(abr)
}

/// A bit rate test's change on the encoder setup of the session: `own`
/// keeps the session's own (`req`, `config`) while a step is in place.
/// A step starts from the session's own setup with ABR off; the test's rate
/// goes to codec::dev, read when the encoder is created.
fn rate_test_apply(
    change: crate::rate_test::Change,
    own: &mut Option<(StreamRequest, EncoderConfig)>,
    kind: CodecKind,
    req: &mut StreamRequest,
    config: &mut EncoderConfig,
    peer: impl Fn(&StreamRequest) -> PeerParams,
) {
    use crate::rate_test::{Change, Step};
    let step = match change {
        Change::Restore => {
            if let Some((r, c)) = own.take() {
                *req = r;
                *config = c;
            }
            codec::dev::set_test_kbps(None);
            return;
        }
        Change::Step(step) => step,
    };
    let (own_req, own_config) = own.get_or_insert_with(|| (req.clone(), config.clone())).clone();
    *req = own_req;
    *config = own_config;
    config.abr = false;
    match step {
        Step::Kbps(kbps) => codec::dev::set_test_kbps(Some((kind, kbps))),
        Step::Quality(q) => {
            codec::dev::set_test_kbps(None);
            config.quality = q;
        }
        Step::Bitpool(b) => {
            codec::dev::set_test_kbps(None);
            let mut pools = req.bitpools();
            if kind == CodecKind::SbcXq {
                (pools.sbcxq, pools.sbcxq_min) = (b, b);
            } else {
                (pools.sbc, pools.sbc_min) = (b, b);
            }
            req.set_bitpools(pools);
            config.peer = peer(req);
        }
    }
}

fn start_pipeline(
    encoder: Box<dyn Encoder>,
    format: Format,
    mask: u32,
    channels: u32,
    mtu: u16,
    sink: MediaSink,
    host: &dyn Host,
    bypass_dsp: bool,
) -> (Pipeline, CaptureInput) {
    start_pipeline_from(encoder, format, mask, channels, mtu, (sink, None), host, bypass_dsp)
}

/// [`start_pipeline`] going on from where the stream's last pipeline
/// stopped (`sink`'s continuation, [`Pipeline::stop_at`]): its RTP
/// timestamps and sequence go on, as on the same stream they must
fn start_pipeline_from(
    encoder: Box<dyn Encoder>,
    format: Format,
    mask: u32,
    channels: u32,
    mtu: u16,
    (sink, from): (MediaSink, Option<pipeline::packetizer::Continuation>),
    host: &dyn Host,
    bypass_dsp: bool,
) -> (Pipeline, CaptureInput) {
    // The queue guard takes the queue depth as ABR does
    let abr = encoder.abr_active() || encoder.queue_guard_active();
    let hold = codec::dev::overrides().encode_at_send;
    if hold {
        tracing::info!("encode at send time: audio waits unencoded while the send queue is backed up (developer mode)");
    }
    // The TWS matrix mixer (developer mode, Features > TWS), when turned on: with two
    // outputs, for the source's channels as their count has them. Classic
    // surround: the Auracast mixer's fronts or rear (4.0).
    let mix = crate::matrix_mix::a2dp_mix(&crate::paths::config_dir());
    let classic = mix.as_ref().is_some_and(|(_, t)| *t == crate::matrix_mix::Target::Auracast);
    crate::matrix_mix::set_live(
        mix.as_ref().map_or(crate::matrix_mix::Target::Tws, |(_, t)| *t),
        mix.as_ref().map(|_| crate::matrix_mix::Live {
            channels: usize::from(format.channels),
            mask,
            rear: classic,
            sub: ipc::AuracastSub::None,
        }),
    );
    let mix = mix.map(|(h, _)| h);
    Pipeline::start_from(
        PipelineConfig {
            encoder,
            input: input_format(format),
            channels,
            mtu,
            abr,
            buffer: BufferPreset::Standard,
            hold,
            mute: if bypass_dsp {
                None
            } else {
                Some(Box::new({
                    let volume = host.volume_watch();
                    move || volume.is_zero() || crate::mute_output::key_silenced()
                }))
            },
            media_eq: if bypass_dsp { None } else { Some(crate::media_eq::handle()) },
            crossfeed: if bypass_dsp { None } else { Some(crate::crossfeed::handle()) },
            swap: if bypass_dsp { None } else { Some(crate::le_channels::handle()) },
            map: if bypass_dsp { None } else { Some(crate::multi_out::primary_map()) },
            mix: if bypass_dsp { None } else { mix },
            channel_mask: mask,
        },
        sink,
        host.stats().clone(),
        from,
    )
}

/// The A2DP side of headset mode ([`crate::voice::A2dp`]): what the session
/// stops and starts around the voice link
struct A2dpSide<'a> {
    inner: &'a Inner,
    host: &'a dyn Host,
    pipeline: &'a mut Option<Pipeline>,
    active: &'a mut ActiveSource,
    input: &'a SharedInput,
    input_format: &'a mut Format,
    input_mask: &'a mut u32,
    info: &'a mut StreamInfo,
    source: &'a SourceRequest,
    kind: CodecKind,
    encoder_config: &'a EncoderConfig,
    channels: u32,
    rate: u32,
}

impl crate::voice::A2dp for A2dpSide<'_> {
    fn suspend(&mut self) {
        self.active.stop();
        if let Some(p) = self.pipeline.take()
            && let Some(s) = p.stop()
        {
            self.host.return_media_sink(s);
        }
        self.host.stop_stream();
        tracing::debug!("voice: A2DP suspended");
    }

    fn resume(&mut self) -> Result<(), Msg> {
        if !self.host.start_stream() {
            tracing::warn!("voice: A2DP did not start again");
            return Err(Msg::new("error.stream_start"));
        }
        let opened = open_source(self.source, self.rate)?;
        let format = source_format(&opened, self.rate);
        let mask = source_mask(&opened);
        let Some(sink) = self.host.take_media_sink() else { return Err(Msg::new("error.encode_thread")) };
        let encoder = match codec::create(self.kind, self.encoder_config) {
            Ok(e) => e,
            Err(e) => {
                tracing::error!("encoder: {e}");
                self.host.return_media_sink(sink);
                return Err(Msg::new("error.encoder_init"));
            }
        };
        self.info.bitrate_kbps = encoder.bitrate_kbps();
        let (p, new_input) = start_pipeline(
            encoder,
            format,
            mask,
            self.channels,
            self.encoder_config.mtu,
            sink,
            self.host,
            matches!(self.source, SourceRequest::AsioBridge),
        );
        if let Ok(mut i) = self.input.0.lock() {
            *i = new_input;
        }
        *self.pipeline = Some(p);
        *self.input_mask = mask;
        if format != *self.input_format {
            tracing::debug!("voice: capture format {:?} -> {format:?}", *self.input_format);
            *self.input_format = format;
            self.info.source_channels = format.channels as u32;
            self.info.source_bits = (format.sample_format.bytes_per_sample() * 8) as u32;
        }
        let Some(active) = start_source(opened, self.source, self.rate, self.input) else {
            return Err(Msg::new("error.audio_capture_start"));
        };
        *self.active = active;
        self.info.source.waiting = self.active.waiting();
        self.inner.stream_info(self.info.clone());
        tracing::info!("voice: A2DP resumed ({} {} kbps)", self.kind.name(), self.info.bitrate_kbps);
        Ok(())
    }
}

/// Marks the stack as having carried a stream to the device when the
/// session ends (after any restart during it)
struct StreamedMark<'a>(&'a Inner, [u8; 6]);

/// Ends the earbuds' control channel with the session
struct EarbudsMark<'a>(&'a Inner);

struct HuaweiMark<'a>(&'a Inner);

impl Drop for HuaweiMark<'_> {
    fn drop(&mut self) {
        self.0.stop_huawei();
    }
}

impl Drop for EarbudsMark<'_> {
    fn drop(&mut self) {
        self.0.stop_earbuds();
    }
}

impl Drop for StreamedMark<'_> {
    fn drop(&mut self) {
        self.0.mark_streamed(self.1);
    }
}

/// The session thread. Returns when stopped or on an error (state reported).
/// A device that refused a codec it does not list but was taken as listed
/// ([`KnownCodecs::assumed`]) loses the mark and is connected again with
/// the codecs it lists: each round clears one mark, so this ends.
pub(crate) fn run(inner: &Arc<Inner>, req: StreamRequest) {
    let again = std::cell::Cell::new(false);
    loop {
        session(inner, req.clone(), &again);
        if !again.take() {
            break;
        }
        if inner.stop_requested() {
            inner.notify(StreamState::Idle, Msg::new("status.ready"));
            break;
        }
    }
}

/// How long a codec taken though not listed streams before it counts as one
/// the device plays ([`KnownCodecs::assumed`]). A sink may accept the
/// configuration and START yet play nothing: the user stops such a stream
/// soon, so a stop without an error does not count by itself.
const ASSUMED_AFTER: Duration = Duration::from_secs(30);

/// A codec asked for though not listed ([`KnownCodecs::assumed`]) that
/// waits to be recorded: once it has streamed [`ASSUMED_AFTER`] without a
/// break (a lost connection starts the count again)
#[derive(Debug)]
struct AssumedOnce {
    kind: Option<CodecKind>,
    since: Option<Instant>,
}

impl AssumedOnce {
    fn new(kind: Option<CodecKind>, now: Instant) -> Self {
        AssumedOnce { kind, since: Some(now) }
    }

    /// The codec to record, once
    fn tick(&mut self, streaming: bool, now: Instant) -> Option<CodecKind> {
        if !streaming {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < ASSUMED_AFTER {
            return None;
        }
        self.kind.take()
    }
}

/// Whether a failed configuration says the device does not take a codec
/// that was taken as listed (`taken`): only its refusal does. No answer in
/// time or a link that went down keeps the mark for the next connection.
fn assumed_refused(taken: bool, failure: &ConfigFailure) -> bool {
    taken && matches!(failure, ConfigFailure::Host(ConfigureError::Refused))
}

/// How long a new connection is tried after a maker's setting was written
/// ([`vendor::CodecSwitch`]): headphones may restart for it, and take a few
/// seconds before they accept one
const SWITCH_RECONNECT: Duration = Duration::from_secs(15);

/// The hint when `wanted` falls back on headphones whose maker's app may
/// hide it ([`vendor::app_hint_for`]): by the Device ID record, or by a
/// service only that maker's headphones list
fn app_hint_text(listed: Option<&[SdpRecord]>, wanted: CodecKind) -> Option<Msg> {
    let app = vendor::app_hint_for(listed?, wanted)?;
    tracing::info!("codec fallback: {app}'s app may have {} turned off", wanted.name());
    Some(Msg::with("status.connected_fallback_app", &[&wanted.name(), &app]))
}

/// One connection of [`run`]; `again` set: connect anew
fn session(inner: &Arc<Inner>, req: StreamRequest, again: &std::cell::Cell<bool>) {
    // The bit rate test's rate and setup go with the session, however it ends
    let rate_test = crate::rate_test::SessionGuard::new(inner);
    let addr = bt_api::addr_str(&req.device);
    tracing::info!(
        "stream: device {addr} codec {} quality {:?} bit depth {} rate {} source {}",
        req.codec.map_or("auto", |c| c.name()),
        req.quality,
        req.bit_depth.map_or("auto".into(), |b| format!("{b}-bit")),
        req.sample_rate.map_or("device's".into(), |r| format!("{r} Hz")),
        req.source
    );
    tracing::debug!("stream: request {:?}", req.redacted());
    let stopped = || inner.stop_requested();
    let session_start = Instant::now();

    inner.notify(StreamState::Connecting, Msg::new("status.initializing_btstack"));
    let mut host = match inner.host_for_stream(req.device) {
        Ok(h) => h,
        Err(m) => {
            tracing::debug!("stream: no stack after {} ms: {}", session_start.elapsed().as_millis(), m.english());
            return inner.notify(StreamState::Error, m);
        }
    };
    tracing::debug!(
        "stream: stack ready in {} ms, media payload limit {}",
        session_start.elapsed().as_millis(),
        req.max_media_payload
    );
    host.set_media_payload_limit(req.max_media_payload);
    if stopped() {
        return inner.notify(StreamState::Idle, Msg::new("status.ready"));
    }

    // Media keys now, the device's remembered volume below
    host.set_media_keys(inner.media_keys());

    // Remembered headphone volume, set as soon as AVRCP connects
    let restore = inner.saved_volume(&addr);
    tracing::debug!("stream: volume to restore {restore:?}");
    host.set_restore_volume(restore);

    // ---- connect ----
    inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
    let connect = |h: &dyn Host| {
        let t = Instant::now();
        let r = h.connect_retrying(req.device, &stopped, &mut |attempt, attempts| {
            tracing::debug!("connect: retry {attempt}/{attempts} after {} ms", t.elapsed().as_millis());
            inner.notify(StreamState::Connecting, Msg::with("status.connecting_retry", &[&attempt, &attempts]));
        });
        match &r {
            Ok(_) => tracing::debug!("connect: {addr} connected in {} ms", t.elapsed().as_millis()),
            Err(f) => tracing::debug!(
                "connect: {addr} failed after {} ms: {f:?} (last failure {:?})",
                t.elapsed().as_millis(),
                h.last_connect_failure()
            ),
        }
        r.map(|seps| crate::a2dp_stack::remote_caps(&seps))
    };
    let mut result = connect(&*host);
    if result.is_err() && !stopped() && host.last_connect_failure() == Some(ConnectFailure::Stalled) {
        tracing::debug!("connect: the stack stalled, restarting it and connecting again");
        // Not the device: the stack it went through stopped working
        inner.notify(StreamState::Connecting, Msg::new("status.initializing_btstack"));
        host = match inner.restart_host("the Bluetooth adapter stopped working", req.max_media_payload) {
            Ok(h) => h,
            Err(m) => return inner.notify(StreamState::Error, m),
        };
        if stopped() {
            return inner.notify(StreamState::Idle, Msg::new("status.ready"));
        }
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        result = connect(&*host);
    }
    let mut remote = match result {
        Ok(caps) => caps,
        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
        Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
    };
    // However the session ends, the next one starts on a new stack
    let _streamed = StreamedMark(inner, req.device);
    let connect_again = || {
        host.disconnect();
        for _ in 0..10 {
            if !stopped() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        connect(&*host)
    };
    let mut records = Records::NotAsked;
    // The vendor an earlier connection's Device ID (or vendor codec) gave:
    // earbuds that leave the record out now and then stay theirs (issue #842)
    let kept = inner.kept_vendor(&bt_api::addr_str(&req.device));
    // Earbuds another vendor's protocol took are not AirPods
    let mut other_vendor = false;
    // Huawei earbuds that do not list LDAC: asked for, not for Auto, as the
    // mode stays set on them and trades connection stability for it. No LDAC
    // from it: earbuds that had it off get it back, and a connection after it.
    if req.codec == Some(CodecKind::Ldac)
        && !remote.has(CodecKind::Ldac)
        && remote.audio_sinks_in_use == 0
        && !stopped()
        && vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::HUAWEI)
    {
        other_vendor = true;
        inner.notify(StreamState::Connecting, Msg::with("status.asking_codec", &[&CodecKind::Ldac.name()]));
        if let Some(before) = vendor::huawei::ask_for_ldac(&*host, req.device) {
            let mut result = connect_again();
            if before == 0
                && result.as_ref().is_ok_and(|caps| !caps.has(CodecKind::Ldac))
                && !stopped()
                && vendor::huawei::set_connection_first(&*host, req.device)
            {
                result = connect_again();
            }
            remote = match result {
                Ok(caps) => caps,
                Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
            };
        }
    }
    // Huawei earbuds' low latency (issue #842): turned on when the profile
    // asks for it, and shown on Home to change while connected. Developer
    // mode only until it was tried with real earbuds.
    let mut _huawei = None;
    if !stopped()
        && inner.developer()
        && vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::HUAWEI)
    {
        other_vendor = true;
        if let Some(on) = vendor::huawei::low_latency(&*host, req.device, req.earbuds_low_latency.then_some(true)) {
            inner.huawei_low_latency(host.clone(), req.device, on);
            _huawei = Some(HuaweiMark(inner));
        }
    }
    // OPPO earbuds that cap LHDC V5: asked for Hi-Res when LHDC V5 streams,
    // chosen or by Auto, above the 400 kbps they may give anyway. They list
    // what it brought only on a new connection: one is made for it. Once per
    // earbuds, kept with what they offered: the next connections go by what
    // they list, until that record is cleared (issue #237).
    let mut hi_res_set = false;
    let lhdc_streams = match req.codec {
        Some(k) => k == CodecKind::LhdcV5,
        None => remote.best_in(&req.auto_order) == Some(CodecKind::LhdcV5),
    };
    let oppo_blocked = if !lhdc_streams {
        Some("LHDC V5 does not stream")
    } else if req.quality == Quality::Mobile {
        Some("quality is Low")
    } else if req.abr {
        Some("ABR is on")
    } else if remote.listed_max_bitrate(CodecKind::LhdcV5) == 0 {
        Some("they list no peak bit rate")
    } else if remote.audio_sinks_in_use > 0 {
        Some("another device streams to them")
    } else {
        None
    };
    let ask_again = vendor::option(vendor::OPPO, vendor::OPPO_EVERY_CONNECTION);
    let oppo_candidate = remote.has(CodecKind::LhdcV5) && (ask_again || !inner.hi_res_asked(&addr)) && !stopped();
    if oppo_candidate
        && let Some(why) = oppo_blocked
        && vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::OPPO)
    {
        other_vendor = true;
        tracing::info!("OPPO: Hi-Res not asked for: {why}");
    }
    let oppo_target = if !oppo_candidate || oppo_blocked.is_some() {
        None
    } else if vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::OPPO) {
        Some(vendor::oppo::HiResTarget::Known)
    } else if vendor::mode(vendor::OPPO) == vendor::Mode::Auto
        && records.get(&*host, req.device).is_some_and(vendor::oppo::x3_candidate)
    {
        Some(vendor::oppo::HiResTarget::CheckEncoX3)
    } else {
        None
    };
    if let Some(target) = oppo_target {
        // Earbuds that may be the Enco X3 get the Hi-Res status only once
        // their product read says so: other earbuds with the same Device ID
        // and service are not told OPPO's Hi-Res is asked for
        let known = target == vendor::oppo::HiResTarget::Known;
        other_vendor |= known;
        if known {
            inner.notify(StreamState::Connecting, Msg::new("status.oppo_hi_res"));
        }
        let asked = vendor::oppo::ask_for_hi_res(&*host, req.device, target);
        if asked == Err(vendor::oppo::NotAsked::OtherProduct) {
            // Not the Enco X3: no product read on the next connections
            inner.set_hi_res_asked(&addr);
        }
        // Whether they kept the link or not, a new connection follows
        if let Ok((before, _)) = asked {
            other_vendor = true;
            if !known {
                inner.notify(StreamState::Connecting, Msg::new("status.oppo_hi_res"));
            }
            inner.set_hi_res_asked(&addr);
            let listed = remote.listed_max_bitrate(CodecKind::LhdcV5);
            tracing::info!("OPPO: connecting again for Hi-Res");
            remote = match connect_again() {
                Ok(caps) => caps,
                Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
            };
            let now = remote.listed_max_bitrate(CodecKind::LhdcV5);
            if now != listed {
                tracing::info!("OPPO: LHDC V5's maximum went from {listed} to {now} bps with Hi-Res");
                hi_res_set = true;
            } else if before == 0 && !stopped() {
                // Nothing gained: earbuds that had it off get it back (a new
                // connection only when they end the link for it)
                tracing::info!("OPPO: Hi-Res changed nothing, setting it back off");
                if vendor::oppo::set_hi_res_off(&*host, req.device) == Some(vendor::oppo::Taken::LinkClosed) {
                    remote = match connect_again() {
                        Ok(caps) => caps,
                        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                        Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
                    };
                }
            } else {
                tracing::info!("OPPO: Hi-Res changed nothing, it stays on as it was");
            }
        }
    }
    // A classic device whose pairing gave LE keys: its LE side looked at
    // for LE Audio it does not advertise, before the stream starts (issue
    // #814), while its record says so (crate::le_gatt_check). vivo earbuds
    // first get game mode on, which their LE Audio seems to come with, then
    // the same look: never the look alone, which could record "no LE Audio"
    // without game mode. Their old once-only mark (vivo_checked) no longer
    // counts: a look that failed with 3.1.7-beta.1 is made again.
    let vivo_again = vendor::option(vendor::VIVO, vendor::VIVO_EVERY_CONNECTION);
    let due = le_check_due(inner, &*host, &req, &remote, false, &stopped);
    let forced =
        if due.is_none() && vivo_again { le_check_due(inner, &*host, &req, &remote, true, &stopped) } else { None };
    let check = due.or(forced);
    let looking = check.is_some();
    let keys = check.as_ref().is_some_and(|(k, _)| k.is_some());
    let step = crate::le_gatt_check::step(due.is_some(), forced.is_some(), keys, || {
        vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::VIVO)
    });
    use crate::le_gatt_check::{NO_KEYS, Outcome, Step};
    if let (Step::Vivo | Step::VivoAdverts, Some((keys, bond))) = (step, check) {
        other_vendor = true;
        inner.notify(StreamState::Connecting, Msg::new("status.le_audio_check"));
        // Without keys only their adverts: game mode stays on when they show
        // LE Audio, which then lists them as any LE Audio device (a failed
        // try all the same; keys from a later pairing start anew)
        let checked = std::cell::Cell::new(None);
        let services = |keys: &bt_api::LeKeys, at| {
            let outcome = crate::le_gatt_check::look(&*host, keys, at, &stopped);
            checked.set(Some(outcome));
            outcome == Outcome::LeAudio
        };
        let looked = vendor::vivo::look_for_le_audio(&*host, req.device, keys.as_ref(), &services);
        // Earbuds that did not answer, or were not seen over LE: a failed try
        let outcome = checked.get().unwrap_or(Outcome::Failed);
        le_gatt_checked(inner, &addr, &req.device_name, bond, outcome);
        if let Some(looked) = looked {
            // Game mode set back off on the new connection, when the earbuds
            // ended the link before that: one more connection when they end
            // it for that write too
            let mut reconnect = looked.link_closed;
            let mut set_back = looked.set_back;
            while reconnect && !stopped() {
                tracing::info!("vivo: connecting again");
                remote = match connect_again() {
                    Ok(caps) => caps,
                    Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                    Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
                };
                reconnect =
                    std::mem::take(&mut set_back) && vendor::vivo::set_game_off(&*host, req.device).unwrap_or(false);
            }
        }
    } else if let (Step::General, Some((Some(keys), bond))) = (step, check) {
        inner.notify(StreamState::Connecting, Msg::new("status.le_audio_check"));
        let outcome = crate::le_gatt_check::look(&*host, &keys, None, &stopped);
        le_gatt_checked(inner, &addr, &req.device_name, bond, outcome);
    } else if let (Step::None, Some((None, NO_KEYS))) = (step, due) {
        // Not vivo's, no keys: nothing to look at, and their records are
        // not asked for this again on every connection
        if records.known() {
            le_gatt_checked(inner, &addr, &req.device_name, NO_KEYS, Outcome::NoLeAudio);
        }
    }
    // vivo earbuds whose LE Audio side is saved: game mode kept on, as their
    // LE Audio comes with it. With game mode off, their LE Audio side failed
    // on every connection, and no look ran again to turn it back on: the
    // record said it was done (issue #947)
    if !looking
        && host.le_ready()
        && remote.audio_sinks_in_use == 0
        && !stopped()
        && inner.le_side_used(&addr)
        && vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::VIVO)
    {
        other_vendor = true;
        if vendor::vivo::keep_game_on(&*host, req.device) == Some(true) && !stopped() {
            tracing::info!("vivo: connecting again");
            remote = match connect_again() {
                Ok(caps) => caps,
                Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
            };
        }
    }
    // A maker's setting that makes the headphones offer the codec asked for
    // (vendor::CodecSwitch), not for Auto: read, written when it is not as
    // wanted, then a new connection, tried for a while as headphones may
    // restart for the write. Still not offered: the setting goes back. A
    // codec it did not bring is not asked for again (switch_asked).
    let reconnect_after_switch = || {
        let until = Instant::now() + SWITCH_RECONNECT;
        loop {
            let r = connect_again();
            if r.is_ok() || stopped() || Instant::now() >= until {
                return r;
            }
            tracing::info!("vendor: no connection yet after the setting changed, trying again");
            for _ in 0..10 {
                if !stopped() {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    };
    // The vendors the codec switch asked vendor_made about, and its answer
    let mut vendors_checked: Vec<(&str, bool)> = Vec::new();
    if let Some(wanted) = req.codec.filter(|&k| !remote.has(k))
        && remote.audio_sinks_in_use == 0
        && !stopped()
        && !inner.switch_asked(&addr, wanted)
        && !inner.assumed_codecs(&addr).contains(&wanted)
    {
        for v in vendor::VENDORS.iter() {
            let Some(switch) = v.switch.as_ref().filter(|s| s.codecs.contains(&wanted)) else { continue };
            if v.untested && !inner.developer() {
                tracing::info!(
                    "{}: its protocol is used only in developer mode (not tried with real headphones)",
                    v.name
                );
                continue;
            }
            if stopped() {
                continue;
            }
            let theirs = vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, v.id);
            vendors_checked.push((v.id, theirs));
            if !theirs {
                continue;
            }
            other_vendor = true;
            inner.notify(StreamState::Connecting, Msg::with("status.asking_codec", &[&wanted.name()]));
            match (switch.ask)(&*host, req.device, wanted) {
                vendor::Asked::Written(before) => {
                    tracing::info!("{}: connecting again for {}", v.name, wanted.name());
                    let mut result = reconnect_after_switch();
                    if result.as_ref().is_ok_and(|caps| !caps.has(wanted)) && !stopped() {
                        tracing::info!("{}: {} still not offered, setting the headphones back", v.name, wanted.name());
                        inner.set_switch_asked(&addr, wanted);
                        if (switch.set_back)(&*host, req.device, before) {
                            result = reconnect_after_switch();
                        }
                    }
                    remote = match result {
                        Ok(caps) => caps,
                        Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
                        Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
                    };
                }
                vendor::Asked::AlreadySet => {
                    tracing::info!("{}: the setting is as wanted already, {} still not offered", v.name, wanted.name());
                    inner.set_switch_asked(&addr, wanted);
                }
                vendor::Asked::Nothing => {}
            }
            break;
        }
    }
    inner.record_codecs(&addr, KnownCodecs::of(&remote));
    records = Records::Asking(inner.learn_services(host.clone(), req.device, records.take_known()));
    tracing::info!("device connected, choosing the codec");
    tracing::debug!(
        "codec: device offers [{}], best {:?}, audio sinks {} ({} in use), aptX Adaptive {}",
        codec_keys(&remote).join(", "),
        remote.best().map(CodecKind::name),
        remote.audio_sinks,
        remote.audio_sinks_in_use,
        remote.aptx_adaptive()
    );
    tracing::trace!("codec: device capabilities {remote:?}");
    // What it streamed with before though it does not list it: logged
    // apart from what it lists (with_assumed)
    let assumed: Vec<CodecKind> = inner.assumed_codecs(&addr).into_iter().filter(|&k| !remote.has(k)).collect();
    remote = with_assumed(remote, &assumed);
    if stopped() {
        host.disconnect();
        return inner.notify(StreamState::Idle, Msg::new("status.ready"));
    }

    // ---- codec ----
    // A codec chosen on its card that the device did not offer: asked for
    // anyway, and no fallback (issue #86: without Auto-select the choice is
    // the user's; it stops with an error if the device refuses it)
    // Outside developer mode its codecs are neither asked for nor used: one
    // chosen falls back, under Auto-select or not (its card is not shown)
    let blocked;
    (remote, blocked) = without_developer_codecs(&req, remote);
    if let Some(k) = blocked {
        tracing::info!("codec: {} is used only in developer mode", k.name());
    }
    let forced = req.codec.filter(|&k| blocked.is_none() && req.codec_forced && built_in(k) && !remote.has(k));
    let fallback = req.codec_fallback && (!req.codec_forced || blocked.is_some());
    remote = as_asked(remote, forced, None);
    if !req.auto_order.is_default() {
        tracing::info!("codec: the device's order set by the user: {}", req.auto_order.names());
    }
    let chosen = caps::choose_in(&remote, req.codec, fallback, &req.auto_order);
    let choice = match developer_reason(chosen, blocked) {
        Ok(c) => c,
        Err(why) => {
            tracing::debug!(
                "codec: no codec for request {:?} (fallback {}): {why:?}",
                req.codec.map(CodecKind::name),
                fallback
            );
            host.disconnect();
            let msg = match why {
                None => Msg::new("error.no_compatible_codec"),
                Some((codec, Unavailable::SepInUse { .. })) => {
                    Msg::codec_stop("error.codec_sep_in_use", codec, CodecStopKind::InUse)
                }
                Some((codec, Unavailable::AdaptiveOnly)) => {
                    Msg::codec_stop("error.codec_adaptive_only", codec, CodecStopKind::Unsupported)
                }
                Some((codec, Unavailable::NotSupported)) => {
                    Msg::codec_stop("error.codec_not_supported", codec, CodecStopKind::Unsupported)
                }
                Some((codec, Unavailable::DeveloperMode)) => Msg::with("error.codec_developer_only", &[&codec.name()]),
            };
            return inner.notify(StreamState::Error, msg);
        }
    };
    let mut kind = choice.kind;
    let mut replaced = choice.replaced;
    if let Some((wanted, why)) = &replaced {
        tracing::warn!("codec fallback: {} not available ({why:?}), using {}", wanted.name(), kind.name());
    }
    tracing::info!("codec selected: {}", kind.name());
    // The codec chosen with its card's "Show only supported options" off:
    // its settings go by what BlueCaster has, not by what the device lists
    // (never under Auto-select, which keeps to what streams)
    let mut unlisted = (req.unlisted_options && req.codec == Some(kind)).then_some(kind);
    // What the device lists, to tell later whether the switch matters
    // ([`Inner::unlisted_keeps`])
    let mut listed_remote = remote.clone();
    if unlisted.is_some() {
        tracing::warn!("codec: {} settings beyond what the device lists (the user's choice)", kind.name());
        remote = as_asked(remote, None, unlisted);
    }
    // Developer mode: Auto-select with the picked codec's own settings
    let own = req.codec_values.iter().find(|(k, _)| *k == kind).map(|(_, v)| v.clone());
    let req = match own.filter(|_| req.codec.is_none() && codec::dev::overrides().auto_codec_settings) {
        Some(v) => {
            tracing::info!("codec: {} with its own settings under Auto-select (developer mode): {v:?}", kind.name());
            // A copy: the connect closure keeps the request borrowed
            let mut r = req.clone();
            v.apply_to(&mut r);
            r
        }
        None => req.clone(),
    };
    tracing::debug!(
        "codec: requested {:?} (fallback {}), chose {} ({})",
        req.codec.map(CodecKind::name),
        fallback,
        kind.name(),
        if req.codec.is_none() {
            "auto: best the device offers"
        } else if replaced.is_some() {
            "fallback"
        } else {
            "as requested"
        }
    );

    // ---- audio source ----
    inner.notify(StreamState::Connecting, Msg::new("status.initializing_audio"));
    // The rate on Auto (the profile's 0, Auto-select too): 48 kHz, each
    // codec's picker below going to the best the device lists without it
    // (44.1 kHz, say). Not the highest it lists nor the Windows mix rate
    // (issue #86: 96 kHz brought latency and trouble with no audible gain,
    // and Windows mixes at 48 kHz); 96 kHz when chosen. WASAPI resamples.
    // Developer mode: Auto follows the captured output's format instead, as
    // near as the rates the device lists for the codec go
    let mix = (codec::dev::overrides().match_source && (req.sample_rate.is_none() || req.bit_depth.is_none()))
        .then(|| source_mix(&req.source))
        .flatten();
    let matched = mix.map(|m| remote.match_sample_rate(kind, m.rate));
    if let (Some(m), Some(r)) = (mix, matched) {
        tracing::info!(
            "codec: matching the source (developer mode): {} Hz, {}-bit; {r} Hz of {:?} listed",
            m.rate,
            m.bits,
            remote.listed_sample_rates(kind)
        );
    }
    let mut preferred = req.sample_rate.or(matched).unwrap_or(AUTO_SAMPLE_RATE);
    tracing::debug!(
        "capture rate: {preferred} Hz preferred ({})",
        if req.sample_rate.is_some() {
            "profile"
        } else if mix.is_some() {
            "the source's"
        } else {
            "Auto"
        }
    );
    if preferred > kind.max_sample_rate() {
        tracing::info!(
            "limiting the capture rate from {preferred} to {} Hz for {}",
            kind.max_sample_rate(),
            kind.name()
        );
        preferred = kind.max_sample_rate();
    }
    // aptX family, AAC: 44.1 / 48 kHz as the sink lists them; LHDC V5, LDAC:
    // their rates;
    // Opus, Opus 05: 48 kHz only; aptX Adaptive: 48 kHz, 96 kHz when the
    // profile asks for it (HQ, an R2 sink that lists it); SSC: 44.1 / 48 /
    // 96 kHz as the sink lists its modes. WASAPI resamples to the requested
    // rate.
    let picked = picked_rate(&remote, kind, preferred, req.quality);
    if picked != preferred {
        tracing::info!("{}: capturing at {picked} Hz instead of {preferred} Hz (supported rate)", kind.name());
        preferred = picked;
    }

    let mut default_guard = DefaultDeviceGuard(None);
    // Restored while the headphones are off: switched again when they are back
    let mut switch_default_again = false;
    default_guard.follow(&req.source);
    // A virtual device that cannot be opened (another app may hold it), or
    // an output device that is gone: this session sends what Windows plays,
    // the profile stays as it is; the source line shows it, the status
    // stays a plain Connected (issue #86)
    let mut source = req.source.clone();
    let opened = match open_source(&source, preferred) {
        Ok(o) => o,
        Err(m) => {
            let stand_in = loopback_may_replace(&source).then(|| {
                tracing::warn!("audio source: {source} cannot be opened, capturing System Loopback instead");
                default_guard.follow(&SourceRequest::SystemLoopback);
                open_source(&SourceRequest::SystemLoopback, preferred).ok()
            });
            let Some(o) = stand_in.flatten() else {
                host.disconnect();
                return inner.notify(StreamState::Error, m);
            };
            source = SourceRequest::SystemLoopback;
            o
        }
    };
    let format = source_format(&opened, preferred);
    let mask = source_mask(&opened);
    let channels = (format.channels as u32).min(2);
    tracing::info!(
        "capture: {} Hz, {} channel(s), {:?} -> {channels} channel(s)",
        format.sample_rate,
        format.channels,
        format.sample_format
    );

    // LDAC, aptX HD and LHDC V5 carry 24-bit unless the profile says 16
    // (LHDC V5 only when the sink has 24-bit); aptX Adaptive always; SSC by
    // its mode (96 kHz 24-bit, 44.1 kHz 16-bit, 48 kHz either). Developer
    // mode may match a 16-bit source.
    let source_16bit = req.bit_depth.is_none() && mix.is_some_and(|m| m.bits <= 16);
    let bits = stream_bits(&remote, kind, format.sample_rate, req.bit_depth == Some(16) || source_16bit);

    let asks = asks(&req, kind, &remote);
    let vbr = asks.vbr;
    tracing::debug!(
        "codec: {bits}-bit (profile {:?}), aac vbr {vbr} (abr {}, device vbr {})",
        req.bit_depth,
        req.abr,
        remote.aac_vbr()
    );

    // ---- stream configuration ----
    let t = Instant::now();
    let mut configured =
        configure_stream(&*host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
    if let Err(failure) = &configured {
        tracing::debug!("configure: {} failed after {} ms: {failure:?}", kind.name(), t.elapsed().as_millis());
    }
    if let Err(failure) = &configured
        && !stopped()
        && forced.is_none()
        && let Some(to) = refusal_fallback(kind, failure, asks, req.codec, fallback)
    {
        // SBC XQ: the sink lists dual channel but refuses it. BTstack's A2DP
        // setup of this connection ends with the refusal: connect again and
        // take plain SBC (SBC XQ is a dual-channel SBC: same rates, channels
        // and bits)
        tracing::warn!(
            "{}: the device refused its configuration ({failure:?}), connecting again for {}",
            kind.name(),
            to.name()
        );
        host.disconnect();
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        remote = match connect(&*host) {
            Ok(caps) => caps,
            Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
            Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
        };
        listed_remote = remote.clone();
        let refused = kind;
        kind = to;
        unlisted = None;
        if req.codec.is_some() && replaced.is_none() {
            replaced = Some((refused, Unavailable::NotSupported));
        }
        configured =
            configure_stream(&*host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
        if let Err(failure) = &configured {
            tracing::debug!("configure: {} after {} failed: {failure:?}", kind.name(), refused.name());
        }
    }
    if let Err(failure) = &configured
        && !stopped()
        && let Some(what) = refusal_same_again(kind, failure, asks)
    {
        // As above, the refusal ends BTstack's A2DP setup of this
        // connection: connect again for the same configuration
        tracing::warn!("{}: the device refused {what}, connecting again", kind.name());
        host.disconnect();
        inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
        let caps = match connect(&*host) {
            Ok(caps) => caps,
            Err(_) if stopped() => return inner.notify(StreamState::Idle, Msg::new("status.ready")),
            Err(f) => return inner.notify(StreamState::Error, rom_or(&*host, connect_error(Some(f)))),
        };
        let caps = with_assumed(caps, &assumed);
        listed_remote = as_asked(caps.clone(), forced, None);
        remote = as_asked(caps, forced, unlisted);
        configured =
            configure_stream(&*host, &remote, kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind));
        if let Err(failure) = &configured {
            tracing::debug!("configure: {} after the refusal failed: {failure:?}", kind.name());
        }
    }
    let (mut config, mtu) = match configured {
        Ok(c) => {
            tracing::debug!("configure: {:?} in {} ms, media payload {}", c.0, t.elapsed().as_millis(), c.1);
            c
        }
        Err(e) => {
            if let ConfigFailure::Build(e) = &e {
                tracing::error!("{e}");
            }
            host.disconnect();
            // A codec it does not list, taken as listed, that it refused: it
            // is no longer, and the next connection goes by what the device
            // lists. No answer or a lost link says nothing of the codec.
            let taken = assumed.contains(&kind);
            if assumed_refused(taken, &e) && !stopped() && inner.set_assumed(&addr, kind, false) {
                tracing::warn!(
                    "codec: the device refused {}, which it does not list; connecting again with the codecs it lists",
                    kind.name()
                );
                again.set(true);
                return inner.notify(StreamState::Connecting, Msg::new("status.connecting_device"));
            }
            // What the user chose beyond what the device lists: say so, and
            // how to get sound back (issue #86)
            let msg = if forced.is_some() || taken {
                Msg::codec_stop("error.codec_unsupported_refused", kind, CodecStopKind::Unsupported)
            } else if unlisted.is_some() {
                Msg::codec_stop("error.codec_unlisted_refused", kind, CodecStopKind::SettingsUnsupported)
            } else if matches!(e, ConfigFailure::Host(ConfigureError::Refused)) {
                // The device (or BTstack) refused a codec it lists
                Msg::codec_stop("error.codec_configure", kind, CodecStopKind::Refused)
            } else {
                Msg::new("error.codec_configure")
            };
            return if stopped() {
                inner.notify(StreamState::Idle, Msg::new("status.ready"))
            } else {
                inner.notify(StreamState::Error, rom_or(&*host, msg))
            };
        }
    };
    let kind = kind;
    // Whether "Show only options it supports" on or off sets up this very
    // stream: then turning it gives no reconnect (issue #86)
    let keeps = |on: bool| {
        let u = (on && req.codec == Some(kind)).then_some(kind);
        as_asked(listed_remote.clone(), None, u)
            .configuration_with(kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind))
            .is_ok_and(|c| c == config)
    };
    inner.set_unlisted_keeps([keeps(false), keeps(true)]);
    // Not offered by headphones whose maker's app may hide it: where to turn
    // it on, in place of the plain reason
    let app_hint = match &replaced {
        Some((wanted, Unavailable::NotSupported)) if !stopped() => {
            app_hint_text(records.get(&*host, req.device), *wanted)
        }
        _ => None,
    };
    let fallback_text = replaced.as_ref().map(|(wanted, why)| {
        let key = match why {
            Unavailable::SepInUse { .. } => "status.connected_fallback_in_use",
            Unavailable::DeveloperMode => "status.connected_fallback_developer",
            _ => "status.connected_fallback",
        };
        app_hint.clone().unwrap_or_else(|| Msg::with(key, &[&wanted.name(), &kind.name()]))
    });
    // The qualities each codec offers (issue #86): one it does not (a
    // profile saved before) is High, the codec's highest bit rate
    let quality = req.quality.for_codec(kind);
    if quality != req.quality {
        tracing::info!("{}: quality {:?} is not one of its own, using {quality:?}", kind.name(), req.quality);
    }
    let mut encoder_config = EncoderConfig {
        sample_rate: format.sample_rate,
        channels,
        quality,
        mtu,
        bits_per_sample: bits,
        // For AAC: variable bit rate, where the sink lists it
        abr: stream_abr(&req, kind, asks),
        peer: peer_params(&*host, &remote, kind, channels, &req),
    };
    // What the encoder goes by: `req` with the bitpools chosen during the stream
    let mut encoder_req = req.clone();
    tracing::debug!("encoder config: {encoder_config:?}");
    let encoder = match codec::create(kind, &encoder_config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("encoder: {e}");
            host.disconnect();
            return inner.notify(StreamState::Error, Msg::new("error.encoder_init"));
        }
    };
    let bitrate = encoder.bitrate_kbps();
    let bitrate_capped = encoder.bitrate_capped();
    // ABR as the encoder runs it (LDAC keeps a fixed quality when its ABR
    // module fails to start)
    let abr = encoder.abr_active() || vbr;
    tracing::info!("encoder ready: {} {bitrate} kbps, mtu {mtu}, {bits}-bit, ABR {abr}", kind.name());

    if !host.start_stream() {
        tracing::debug!("stream: start failed (stop requested {})", stopped());
        host.disconnect();
        return if stopped() {
            inner.notify(StreamState::Idle, Msg::new("status.ready"))
        } else {
            inner.notify(StreamState::Error, rom_or(&*host, Msg::new("error.stream_start")))
        };
    }

    tracing::debug!("stream: started {} ms after the request", session_start.elapsed().as_millis());
    // Asked for though not listed: taken as listed from now on (Home's list,
    // Auto) once it has played for a while, not on START
    let mut assumed_once = AssumedOnce::new(forced.filter(|&k| k == kind), Instant::now());
    inner.notify(StreamState::Streaming, fallback_text.clone().unwrap_or_else(|| Msg::new("status.connected")));
    let mut info = StreamInfo {
        codec: kind.name().into(),
        bitrate_kbps: bitrate,
        sample_rate: format.sample_rate,
        channels,
        bits: bits as u32,
        source_sample_rate: format.sample_rate,
        source_channels: format.channels as u32,
        source_bits: (format.sample_format.bytes_per_sample() * 8) as u32,
        requested_codec: replaced.as_ref().map(|(w, _)| w.name().to_string()),
        requested_in_use: matches!(replaced, Some((_, Unavailable::SepInUse { .. }))),
        abr,
        bitrate_capped,
        hi_res_set,
        low_latency: low_latency(kind, &encoder_config.peer).is_some(),
        source: source.info(),
        details: Some(Box::new(codec_details(kind, &config, &remote, &*encoder, mtu, format.sample_rate))),
    };
    inner.save_device(&addr, &req.device_name);

    // ---- pipeline and capture ----
    let Some(sink) = host.take_media_sink() else {
        host.disconnect();
        return inner.notify(StreamState::Error, Msg::new("error.encode_thread"));
    };
    // The TWS mixer in developer mode only; what it shows of the capture
    // goes when the stream does
    crate::matrix_mix::set_tws_in_force(inner.tws_mixer());
    let _tws_live = TwsLive::new();
    let (pipeline, input) = start_pipeline(
        encoder,
        format,
        mask,
        channels,
        mtu,
        sink,
        &*host,
        matches!(source, SourceRequest::AsioBridge),
    );
    let publish_asio = |source: &SourceRequest, info: &StreamInfo| {
        if matches!(source, SourceRequest::AsioBridge) {
            audio_capture::asio_bridge::publish_codec_format(info.sample_rate, info.bits);
        }
    };
    let input = SharedInput(Arc::new(Mutex::new(input)));
    let Some(mut active) = start_source(opened, &source, preferred, &input) else {
        if let Some(s) = pipeline.stop() {
            host.return_media_sink(s);
        }
        host.disconnect();
        return inner.notify(StreamState::Error, Msg::new("error.audio_capture_start"));
    };
    info.source.waiting = active.waiting();
    inner.stream_info(info.clone());
    publish_asio(&source, &info);

    // AirPods: each bud's battery and noise control over their own channel,
    // for as long as the session streams (after a reconnect anew). Developer
    // mode only until it was tried with real AirPods (issue #595).
    // AirPods list only SBC and AAC. Other earbuds are not checked for it,
    // unless developer mode says always.
    let maybe_airpods = !other_vendor && !lists_codec_airpods_lack(&remote);
    let airpods = !stopped()
        && inner.developer()
        && (maybe_airpods || vendor::mode(vendor::APPLE) == vendor::Mode::Always)
        && vendor_made(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, vendor::APPLE);
    // Apple's product id in the Device ID record: Beats models are told by
    // it, as they report no model number of Apple's
    let apple_product = if airpods {
        records
            .get(&*host, req.device)
            .and_then(bt_api::device_id)
            .filter(|d| (d.source, d.vendor) == (bt_api::ID_SOURCE_BLUETOOTH, vendor::apple::COMPANY))
            .map(|d| d.product)
    } else {
        None
    };
    if airpods {
        inner.start_apple(host.clone(), req.device, apple_product);
    }
    // Other makers' earbuds: noise control over their own control service
    // ([`vendor::control`]), of every maker whose earbuds these may be: those
    // their Device ID or own service tells first, then, when none does, those
    // a probe may tell (vendor::probe), then those developer mode's Always
    // names, each tried until one answers. Makers not tried with real
    // earbuds: developer mode only.
    let makers = if airpods || stopped() {
        None
    } else {
        let mut list = Vec::new();
        let mut asked = 0;
        for v in vendor::VENDORS {
            let Some(control) = v.control_in(inner.developer()) else { continue };
            let theirs = match vendors_checked.iter().find(|(id, _)| *id == v.id) {
                // Told already (its codec switch): not asked, nor logged, again
                Some(&(_, theirs)) => theirs,
                None => {
                    asked += 1;
                    vendor_told(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, v.id, false)
                }
            };
            if theirs {
                list.push((
                    control_pick(&*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, v),
                    v.name,
                    control,
                ));
            }
        }
        let probed =
            probe_makers(inner, &*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, &mut list);
        advertised_maker(inner, &*host, &req, &mut records, kept.as_deref(), &remote.vendor_codec_ids, &mut list);
        let found_by = inner.clone();
        let device = addr.clone();
        let makers =
            vendor::control::Makers::new(list).map(|m| m.on_found(move |name| found_by.record_probed(&device, name)));
        match &makers {
            Some(m) if m.names().len() > 1 || probed > 0 => {
                tracing::info!("earbuds control: makers tried in turn: {} ({probed} by a probe)", m.names().join(", "))
            }
            None if asked > 0 => {
                tracing::info!("earbuds control: not the earbuds of any of {asked} makers with noise control")
            }
            _ => {}
        }
        makers
    };
    if let Some(m) = &makers {
        inner.start_earbuds_control(m.clone(), host.clone(), req.device);
    }
    let _earbuds = EarbudsMark(inner);

    // Headphone volume and a Windows volume act as one (volume_sync.rs)
    let mut volume_choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &source);
    let mut volume = volume_choice.clone().map(crate::volume_sync::VolumeSyncer::new);
    let mut output_mute = OutputMute::new();
    output_mute.tick(req.mutes_output(&source));

    // A reconnect builds the configuration anew from what the device lists
    // then (v1 read its capabilities again)
    let rebuild = |r: &RemoteCaps| match as_asked(with_assumed(r.clone(), &assumed), forced, unlisted)
        .configuration_with(kind, format.sample_rate, channels, bits, asks, req.sbc_params(kind))
    {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("reconnect: {e}");
            None
        }
    };

    // ---- streaming ----
    let mut pipeline = Some(pipeline);
    // What the session captures: the request's until another source is chosen
    let mut current_source = source;
    let mut app_ticks = 0u32;
    // What the capture delivers now: a device opened again may come back
    // with other channels or samples (the rate is the stream's, converted
    // by Windows)
    let mut input_format = format;
    let mut input_mask = mask;
    let mut reopen_ticks = 0u32;
    let mut side_ticks = 0u32;
    let mut lost_for_good = false;
    let mut discontinuities = DiscontinuityLog::default();
    // The bit rate test (developer mode, issue #897): the setup it plans
    // for, and the session's own while a step runs
    inner.rate_test().publish(crate::rate_test::Setup {
        kind,
        config: encoder_config.clone(),
        session: rate_test.session,
    });
    let mut rate_own: Option<(StreamRequest, EncoderConfig)> = None;
    set_queue_max_wait(host.stats(), kind, &encoder_config.peer);
    let mut health = StreamHealth::start(host.stats().clone(), format.sample_rate, active.health());
    let mut idle = pipeline::idle_suspend::IdleSuspend::new(codec::dev::overrides().idle_suspend_secs);
    let mut resync = pipeline::loss_resync::LossResync::from_env();
    if resync.pct() > 0 {
        tracing::info!(
            "stream: restarts after losing {}% of the audio over 10 s, once the link is clean",
            resync.pct()
        );
    } else {
        tracing::info!("stream: restart after heavy loss off (BLUECASTER_RESYNC_LOSS_PCT=0)");
    }
    // Headset mode (developer mode): the voice link instead of A2DP
    let mut headset = crate::voice::HeadsetMode::new(req.headset_mic, req.mic_output.clone(), req.voice_codec)
        .with_waker({
            let inner = Arc::downgrade(inner);
            crate::voice::Waker::new(move || {
                if let Some(i) = inner.upgrade() {
                    i.wake_tick();
                }
            })
        });
    headset.offer_codecs(&*host);
    // A hearing aid for the other ear (bimodal, a proof of concept): it
    // joins on its own thread and hears this stream's capture
    let beside = match req.asha {
        Some(AshaRequest::Beside { aid, delay_ms, volume }) => {
            Some(crate::asha::Beside::start(host.clone(), aid, delay_ms, volume, inner.asha_wanted()))
        }
        _ => None,
    };
    // More headphones (developer mode): those added play beside this stream,
    // each on its own connection, fed from this capture. Not set up unless
    // its tool is on in developer mode or one was added (the command line).
    let _more_headphones = (inner.multi_output() || inner.multi_out.allowed())
        .then(|| inner.multi_out.attach(host.clone(), &req, kind, format, mask, inner.event_sender()));
    // What the status says of the hearing aid (None: to be said), and
    // until when another status of this stream stays before it
    let mut shown_beside = None;
    let mut beside_after = Instant::now();
    while !stopped() {
        let suspended = idle.as_ref().is_some_and(|i| i.suspended());
        inner.wait_tick(Duration::from_millis(if suspended { 20 } else { 200 }));
        if stopped() {
            break;
        }
        // The status tells whether the hearing aid plays too. Only while
        // this stream itself plays: a lost connection has its own status,
        // and "Reconnected" stays for a moment before it is said again.
        if let Some(b) = &beside
            && inner.state() == StreamState::Streaming
            && Instant::now() >= beside_after
        {
            let now = b.state();
            if shown_beside != Some(now) {
                shown_beside = Some(now);
                inner.notify(StreamState::Streaming, Msg::new(now.status_key()));
            }
        }
        if let Some(v) = volume.as_mut() {
            v.tick(true, &crate::volume_sync::AvrcpHeadphones(&*host));
        }
        if let Some(k) = assumed_once.tick(inner.state() == StreamState::Streaming, Instant::now()) {
            inner.set_assumed(&addr, k, true);
        }
        output_mute.tick(req.mutes_output(&current_source));
        inner.remember_volume(&addr, host.remote_volume());

        // Another source chosen: only the capture changes, the encoder (at
        // the same rate) and the link go on. A source that cannot start ends
        // the session as it would at its start.
        if headset.active()
            && let Some(next) = inner.take_source_change()
        {
            // The voice link's uplink captures it; A2DP takes it on resuming
            tracing::info!("audio source: {current_source} -> {next} (headset mode)");
            default_guard.follow(&next);
            headset.change_source(&next);
            let choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &next);
            if choice != volume_choice {
                if let Some(mut v) = volume.take() {
                    v.stop();
                }
                volume = choice.clone().map(crate::volume_sync::VolumeSyncer::new);
                volume_choice = choice;
            }
            info.source = next.info();
            inner.stream_info(info.clone());
            current_source = next;
            publish_asio(&current_source, &info);
        } else if let Some(next) = inner.take_source_change() {
            tracing::info!("audio source: {current_source} -> {next}");
            // Stopped first: a driver's endpoints may not capture side by side
            active.stop();
            default_guard.follow(&next);
            let opened = match open_source(&next, format.sample_rate) {
                Ok(o) => o,
                Err(m) => {
                    inner.notify(StreamState::Error, m);
                    lost_for_good = true;
                    break;
                }
            };
            let new_format = source_format(&opened, format.sample_rate);
            let new_mask = source_mask(&opened);
            let bypass_changed = matches!(current_source, SourceRequest::AsioBridge)
                != matches!(next, SourceRequest::AsioBridge);
            if source_changed((input_format, input_mask), (new_format, new_mask)) || bypass_changed {
                tracing::debug!(
                    "audio source: format {input_format:?} (mask 0x{input_mask:x}) -> {new_format:?} (mask 0x{new_mask:x}), starting the pipeline anew"
                );
                input_format = new_format;
                input_mask = new_mask;
                info.source_channels = new_format.channels as u32;
                info.source_bits = (new_format.sample_format.bytes_per_sample() * 8) as u32;
                let renewed = restart_pipeline(
                    &mut pipeline,
                    kind,
                    &encoder_config,
                    (input_format, input_mask),
                    channels,
                    &input,
                    &*host,
                    matches!(next, SourceRequest::AsioBridge),
                );
                if let Err(m) = renewed {
                    inner.notify(StreamState::Error, m);
                    lost_for_good = true;
                    break;
                }
            }
            let Some(started) = start_source(opened, &next, format.sample_rate, &input) else {
                inner.notify(StreamState::Error, Msg::new("error.audio_capture_start"));
                lost_for_good = true;
                break;
            };
            active = started;
            reopen_ticks = 0;
            let choice = crate::volume_sync::EndpointChoice::for_stream(&req.volume_sync, &next);
            if choice != volume_choice {
                if let Some(mut v) = volume.take() {
                    v.stop();
                }
                volume = choice.clone().map(crate::volume_sync::VolumeSyncer::new);
                volume_choice = choice;
            }
            info.source = next.info();
            info.source.waiting = active.waiting();
            inner.stream_info(info.clone());
            current_source = next;
            publish_asio(&current_source, &info);
        }

        // Other bitpools chosen: the link allows the whole range, so only
        // the encoder changes (issue #86: the slider is heard as it moves)
        if headset.active()
            && let Some(b) = inner.take_bitpool_change()
        {
            // Taken by the encoder A2DP resumes with
            encoder_req.set_bitpools(b);
            encoder_config.peer = peer_params(&*host, &remote, kind, channels, &encoder_req);
        } else if let Some(b) = inner.take_bitpool_change() {
            encoder_req.set_bitpools(b);
            encoder_config.peer = peer_params(&*host, &remote, kind, channels, &encoder_req);
            let link = SwapLink { config: &config, remote: &remote, input: &input, host: &*host, bypass_dsp: matches!(current_source, SourceRequest::AsioBridge) };
            if let Err(m) =
                swap_encoder(&mut pipeline, kind, &encoder_config, (input_format, input_mask), &link, &mut info)
            {
                inner.notify(StreamState::Error, m);
                lost_for_good = true;
                break;
            }
            tracing::info!("{}: bitpool changed, now {} kbps", kind.name(), info.bitrate_kbps);
            inner.stream_info(info.clone());
            publish_asio(&current_source, &info);// if swap_encoder changes sample_rate / bits
        }

        // The bit rate test: a step's encoder in place of the session's own,
        // or its own again, on the same link (the capture goes on)
        if let Some((id, change)) = inner.rate_test().take_change() {
            if headset.active() {
                inner.rate_test().applied(id, Err(crate::rate_test::End::Voice));
            } else {
                rate_test_apply(change, &mut rate_own, kind, &mut encoder_req, &mut encoder_config, |r| {
                    peer_params(&*host, &remote, kind, channels, r)
                });
                let link = SwapLink { config: &config, remote: &remote, input: &input, host: &*host, bypass_dsp: matches!(current_source, SourceRequest::AsioBridge) };
                match swap_encoder(&mut pipeline, kind, &encoder_config, (input_format, input_mask), &link, &mut info) {
                    Ok(abr) => {
                        info.abr = abr || (vbr && encoder_config.abr);
                        inner.stream_info(info.clone());
                        publish_asio(&current_source, &info);
                        // LHDC V5's frames vary in length: at a set rate its
                        // encoder's own sizing says how many fit
                        let frames_per_packet = info.details.as_ref().and_then(|d| d.frames_per_packet).or_else(|| {
                            codec::dev::test_kbps()
                                .and_then(|_| codec::descriptor(kind))
                                .and_then(|c| c.frames_per_packet_at(&encoder_config, info.bitrate_kbps))
                        });
                        let applied = crate::rate_test::Applied { kbps: info.bitrate_kbps, frames_per_packet };
                        inner.rate_test().applied(id, Ok(applied));
                    }
                    Err(m) => {
                        inner.rate_test().applied(id, Err(crate::rate_test::End::Encoder));
                        inner.notify(StreamState::Error, m);
                        lost_for_good = true;
                        break;
                    }
                }
            }
        }

        // Application capture follows the app: it may quit and start again
        // (A2DP's capture: stopped while the voice link runs)
        if let ActiveSource::App(app) = &mut active
            && !headset.active()
        {
            if app.exited() {
                tracing::info!("{} exited, waiting for it to start again", app.exe());
                app.detach();
            }
            app_ticks += 1;
            if app.running().is_none() && app_ticks.is_multiple_of(5) {
                app.attach(&input);
            }
        }
        // Device capture that Windows ended (device removed, disabled, its
        // format changed or taken in exclusive mode) is opened again: at
        // once, every second for ten tries, then every ten seconds (every
        // second while another app holds it exclusively). While a cable's
        // recording side stands in for a device held exclusively, the device
        // itself is tried every second.
        if let ActiveSource::Capture(dev) = &mut active
            && !headset.active()
        {
            if dev.ended() {
                let why = dev.running().and_then(Running::end_reason);
                tracing::warn!("audio capture ended ({why:?}), opening the device again");
                dev.detach();
                reopen_ticks = 0;
            }
            let mut next = None;
            if dev.running().is_none() {
                reopen_ticks += 1;
                // Held exclusively: back within a second of the app letting go
                let every = if reopen_ticks <= 50 || dev.held() { 5 } else { 50 };
                if reopen_ticks % every == 1 {
                    next = dev.reopen();
                }
            } else if dev.on_recording_side() {
                side_ticks += 1;
                if side_ticks.is_multiple_of(5) {
                    next = dev.device_free();
                }
            }
            if let Some(capture) = next {
                // The recording side stops before the device starts again
                dev.detach();
                let new_format = capture.format();
                let new_mask = capture.channel_mask();
                if source_changed((input_format, input_mask), (new_format, new_mask)) {
                    tracing::info!(
                        "audio capture: format {} Hz {} ch {:?} (mask 0x{input_mask:x}) -> {} Hz {} ch {:?} (mask 0x{new_mask:x}), starting the pipeline anew",
                        input_format.sample_rate,
                        input_format.channels,
                        input_format.sample_format,
                        new_format.sample_rate,
                        new_format.channels,
                        new_format.sample_format
                    );
                    input_format = new_format;
                    input_mask = new_mask;
                    info.source_channels = new_format.channels as u32;
                    info.source_bits = (new_format.sample_format.bytes_per_sample() * 8) as u32;
                    let renewed = restart_pipeline(
                        &mut pipeline,
                        kind,
                        &encoder_config,
                        (input_format, input_mask),
                        channels,
                        &input,
                        &*host,
                        matches!(current_source, SourceRequest::AsioBridge),
                    );
                    if let Err(m) = renewed {
                        inner.notify(StreamState::Error, m);
                        lost_for_good = true;
                        break;
                    }
                    inner.stream_info(info.clone());
                    publish_asio(&current_source, &info);
                }
                dev.start(capture, &input);
            }
        }
        if active.waiting() != info.source.waiting {
            info.source.waiting = active.waiting();
            inner.stream_info(info.clone());
        }
        discontinuities.tick(active.running().map_or(0, Running::discontinuities));
        let period = active.running().and_then(Running::period).map_or(0, |p| p.as_micros() as u32);
        host.stats().capture_period_us.store(period, std::sync::atomic::Ordering::Relaxed);
        health.tick(|| active.health());

        // Sleep, or an adapter that stopped working, leaves a stack that
        // reports no disconnect: it is started anew and the device connected
        // again on it
        let lost = host.check_disconnected();
        let check = check_link(lost, host.stalled(), inner.power.stale(), inner.power.suspending());
        if check != LinkCheck::Fine
            && let Some(timer) = idle.as_mut()
        {
            timer.reset();
            if let Some(p) = pipeline.as_ref() {
                p.hold_for_idle(false);
            }
        }
        if check == LinkCheck::Fine {
            let mut side = A2dpSide {
                inner,
                host: &*host,
                pipeline: &mut pipeline,
                active: &mut active,
                input: &input,
                input_format: &mut input_format,
                input_mask: &mut input_mask,
                info: &mut info,
                source: &current_source,
                kind,
                encoder_config: &encoder_config,
                channels,
                rate: format.sample_rate,
            };
            let was_in_call = headset.active();
            if let Err(m) = headset.tick(inner, &*host, &current_source, &mut side) {
                inner.notify(StreamState::Error, m);
                lost_for_good = true;
                break;
            }
            if let Some(timer) = idle.as_mut() {
                let eligible = !headset.active()
                    && beside.is_none()
                    && !inner.multi_out.has_outputs()
                    && matches!(
                        current_source,
                        SourceRequest::SystemLoopback
                            | SourceRequest::VirtualDevice { .. }
                            | SourceRequest::OutputDevice { .. }
                            | SourceRequest::Application { .. }
                    );
                let now = Instant::now();
                if was_in_call || headset.active() {
                    timer.reset();
                    if let Some(p) = pipeline.as_ref() {
                        p.hold_for_idle(false);
                    }
                } else if let Some(p) = pipeline.as_ref() {
                    if timer.suspended() {
                        use pipeline::idle_suspend::Resume;
                        let action = timer.resume(now, host.is_streaming(), eligible && p.waiting_for_audio());
                        let release = match action {
                            Resume::Wait => false,
                            Resume::Release => true,
                            Resume::Start if stopped() || !host.is_connected() => false,
                            Resume::Start => {
                                if timer.take_stale() {
                                    // Audio held through the pause is too old to play
                                    p.reset();
                                }
                                if host.start_stream() || host.is_streaming() {
                                    true
                                } else {
                                    if host.is_connected() && !stopped() && !timer.retry(Instant::now()) {
                                        // Busy with another source (a phone playing): stay
                                        // suspended and wait for new audio after a pause
                                        p.hold_for_idle(true);
                                        tracing::warn!(
                                            "A2DP: the headphones refused to start 3 times, trying again in {} s",
                                            pipeline::idle_suspend::GIVE_UP_PAUSE.as_secs()
                                        );
                                    }
                                    false
                                }
                            }
                        };
                        if release {
                            p.hold_for_idle(false);
                            timer.reset();
                            tracing::info!("A2DP: resumed after silence");
                        }
                    } else {
                        let capture = active.running().filter(|_| eligible && host.is_streaming());
                        if timer.due(now, capture.map(|r| (r.frames(), r.silence_frames()))) {
                            p.hold_for_idle(true);
                            if host.suspend_idle_stream() {
                                timer.suspend();
                                tracing::info!("A2DP: suspended after silence");
                            } else {
                                p.hold_for_idle(false);
                                tracing::warn!("A2DP: idle suspend failed, disabling it for this session");
                                idle = None;
                            }
                        }
                    }
                }
            }
            if !headset.active() {
                let stats = host.stats();
                let drops = stats.queue_drops.load(std::sync::atomic::Ordering::Relaxed);
                let lost = drops + stats.controller_flushes.load(std::sync::atomic::Ordering::Relaxed);
                let made = drops + stats.packets_sent.load(std::sync::atomic::Ordering::Relaxed);
                // Keep the loss window current. Do not restart an intentionally
                // suspended stream or consume a pending manual restart.
                if idle.as_ref().is_some_and(|i| i.suspended()) {
                    let _ = resync.tick(Instant::now(), lost, made);
                } else if inner.take_resync_request() {
                    resync_stream(&*host, "asked for by hand");
                } else if let Some(share) = resync.tick(Instant::now(), lost, made) {
                    resync_stream(&*host, &format!("the link is clean again after losing {share}% of the audio"));
                }
            }
        } else if headset.link_lost(inner) {
            // A2DP's capture again, for the pipeline the reconnect starts
            match open_source(&current_source, format.sample_rate) {
                Ok(opened) => {
                    input_format = source_format(&opened, format.sample_rate);
                    input_mask = source_mask(&opened);
                    if let Some(a) = start_source(opened, &current_source, format.sample_rate, &input) {
                        active = a;
                    }
                }
                Err(m) => tracing::warn!("voice: the capture does not open again: {}", m.english()),
            }
        }
        if needs_auto_reconnect(check) && !inner.auto_reconnect() {
            tracing::info!("link check {check:?}: reconnecting is off, the session ends");
            if check == LinkCheck::SleepThrough {
                if let Some(p) = pipeline.take() {
                    let _ = p.stop();
                }
                inner.shutdown_host_for_sleep();
            }
            // Not connected again by a Bluetooth restart either
            inner.waiting_for_device();
            inner.done_waiting_for_device(false);
            inner.notify(StreamState::Idle, Msg::new("status.device_off"));
            lost_for_good = true;
            break;
        }
        // Headphones turned back on: connecting to them is no failure
        let mut back_on = false;
        let mut fresh_stack = false;
        let mut restart_why = match check {
            LinkCheck::Fine => continue,
            LinkCheck::Reconnect if device_turned_off(inner, &*host) => {
                // As Windows and Android: the headphones went off, nothing
                // to retry; when they are back on they connect to the PC
                // and the stream resumes
                if !wait_after_device_off(
                    inner,
                    req.device,
                    DeviceOffWait {
                        host: &mut host,
                        addr: &addr,
                        max_media_payload: req.max_media_payload,
                        fresh_stack: &mut fresh_stack,
                        pipeline: &mut pipeline,
                        default_guard: &mut default_guard,
                        switch_default_again: &mut switch_default_again,
                        output_mute: &mut output_mute,
                    },
                ) {
                    lost_for_good = true;
                    break;
                }
                back_on = true;
                None
            }
            LinkCheck::Reconnect => {
                tracing::warn!("connection lost, reconnecting");
                None
            }
            LinkCheck::Restart(RESUMED) => {
                tracing::info!("{RESUMED}, reconnecting");
                Some(RESUMED)
            }
            LinkCheck::Restart(why) => {
                tracing::warn!("{why}, reconnecting");
                Some(why)
            }
            LinkCheck::SleepThrough => {
                inner.notify(StreamState::Reconnecting, Msg::new("status.connection_lost"));
                let Some(why) = sleep_through(inner, &mut pipeline) else { break };
                tracing::info!("{why}, reconnecting");
                Some(why)
            }
        };
        tracing::debug!("reconnect: link check {check:?}, restart reason {restart_why:?}");
        let (mut lost_state, lost_msg) = if back_on {
            (StreamState::Connecting, "status.device_back")
        } else {
            (StreamState::Reconnecting, "status.connection_lost")
        };
        inner.notify(lost_state, Msg::new(lost_msg));
        let reconnect_start = Instant::now();

        let mut reconnected = None;
        let mut codec_gone = false;
        let mut attempt = 0u32;
        let mut restarted = false;
        loop {
            if stopped() {
                break;
            }
            // Sleep that comes while reconnecting: no attempt is spent on it
            if inner.power.suspending() {
                let Some(why) = sleep_through(inner, &mut pipeline) else { break };
                tracing::info!("{why}, reconnecting");
                restart_why = Some(why);
            }
            let away_policy = inner.away_reconnect();
            // A new stack while paging without end keeps paging
            let unlimited = matches!(away_policy, AwayReconnect::Unlimited { .. }) && attempt >= LINK_LOSS_ATTEMPTS;
            restarted |= restart_why.is_some() && !unlimited;
            let attempts = reconnect_attempts(restarted, back_on, away_policy);
            if attempts.is_some_and(|n| attempt >= n) {
                break;
            }
            attempt += 1;
            let wait = reconnect_wait(attempt, restarted, back_on, away_policy);
            if let Some(n) = attempts {
                inner.notify(lost_state, Msg::with("status.reconnect_attempt", &[&attempt, &n]));
                tracing::debug!("reconnect: attempt {attempt}/{n} in {} ms", wait.as_millis());
            } else {
                inner.notify(lost_state, Msg::with("status.reconnect_attempt_unlimited", &[&attempt]));
                tracing::debug!("reconnect: attempt {attempt} (no limit) in {} ms", wait.as_millis());
            }
            // Out of range for a while: nothing is captured or encoded
            // meanwhile, and Windows plays through its own device
            let away = wait > RECONNECT_WAIT;
            if away {
                if let Some(p) = pipeline.take() {
                    tracing::info!("the headphones do not answer: trying again for a while, less often");
                    if let Some(s) = p.stop() {
                        host.return_media_sink(s);
                    }
                }
                play_through_windows(&mut default_guard, &mut switch_default_again, &mut output_mute);
                // Only a link that comes up from here on counts
                host.link_came_up();
            }
            // React to a stop (or a late device-off HCI disconnect) within the wait
            let until = Instant::now() + wait;
            while Instant::now() < until && !stopped() {
                if should_wait_for_late_device_off(back_on, restart_why, host.lost_to_the_device()) {
                    break;
                }
                if away {
                    if !inner.auto_reconnect() || inner.power.suspending() {
                        break;
                    }
                    match host.link_came_up() {
                        // Back in range and connected by themselves
                        Some(a) if a == req.device => break,
                        Some(a) if is_saved(inner, a) => inner.other_device_back(a),
                        _ => {}
                    }
                }
                inner.wait_tick(Duration::from_millis(100));
            }
            if stopped() {
                break;
            }
            if away && !inner.auto_reconnect() {
                tracing::info!("reconnecting was turned off: the headphones are not tried again");
                break;
            }
            if should_wait_for_late_device_off(back_on, restart_why, host.lost_to_the_device()) {
                if !wait_after_device_off(
                    inner,
                    req.device,
                    DeviceOffWait {
                        host: &mut host,
                        addr: &addr,
                        max_media_payload: req.max_media_payload,
                        fresh_stack: &mut fresh_stack,
                        pipeline: &mut pipeline,
                        default_guard: &mut default_guard,
                        switch_default_again: &mut switch_default_again,
                        output_mute: &mut output_mute,
                    },
                ) {
                    lost_for_good = true;
                    break;
                }
                back_on = true;
                restarted = false;
                lost_state = StreamState::Connecting;
                inner.notify(lost_state, Msg::new("status.device_back"));
                attempt = 0;
                continue;
            }
            if inner.power.suspending() {
                tracing::debug!("reconnect: going to sleep during the wait, attempt {attempt} not counted");
                // Went to sleep in the wait: the next round sleeps through
                attempt -= 1;
                continue;
            }
            if restart_why.is_none() {
                if inner.power.stale() {
                    restart_why = Some(RESUMED);
                } else if host.stalled() || (away && !host.controller_responds(crate::service::CONTROLLER_PROBE)) {
                    restart_why = Some(ADAPTER_STOPPED);
                }
            }
            if let Some(why) = restart_why.take() {
                tracing::debug!("reconnect: attempt {attempt} restarts the stack: {why}");
                // The pipeline's media sink belongs to the old stack
                if let Some(p) = pipeline.take() {
                    let _ = p.stop();
                }
                let t = Instant::now();
                match inner.restart_host(why, req.max_media_payload) {
                    Ok(h) => {
                        tracing::debug!("reconnect: new stack in {} ms", t.elapsed().as_millis());
                        host = h;
                        fresh_stack = true;
                    }
                    Err(_) if inner.power.suspending() => {
                        tracing::debug!(
                            "reconnect: stack restart failed going to sleep, attempt {attempt} not counted"
                        );
                        // The adapter went away for sleep meanwhile
                        attempt -= 1;
                        continue;
                    }
                    Err(m) => {
                        tracing::debug!(
                            "reconnect: stack restart failed after {} ms: {}",
                            t.elapsed().as_millis(),
                            m.english()
                        );
                        tracing::warn!("reconnect attempt {attempt} failed (no Bluetooth adapter)");
                        restart_why = Some("the last restart failed");
                        continue;
                    }
                }
                host.set_restore_volume(inner.saved_volume(&addr));
                host.set_media_keys(inner.media_keys());
                if stopped() {
                    break;
                }
            }
            // A new stack knows neither the device nor the stream: connect
            // and configure in full
            let t = Instant::now();
            let result = if fresh_stack {
                match host.connect(req.device) {
                    Ok(seps) => crate::a2dp_stack::configure_and_start(&*host, seps, &config, &rebuild),
                    Err(f) => {
                        tracing::debug!("reconnect: connect on the new stack failed: {f:?}");
                        Err(ReconnectError::Failed)
                    }
                }
            } else {
                crate::a2dp_stack::reconnect(&*host, &rebuild)
            };
            tracing::debug!(
                "reconnect: attempt {attempt} ({}) took {} ms: {:?}",
                if fresh_stack { "new stack" } else { "same stack" },
                t.elapsed().as_millis(),
                result.as_ref().map(|r| r.mtu)
            );
            match result {
                Ok(r) => {
                    tracing::info!("reconnected on attempt {attempt}");
                    tracing::debug!(
                        "reconnect: back after {} ms, config {:?}",
                        reconnect_start.elapsed().as_millis(),
                        r.config
                    );
                    reconnected = Some(r);
                    break;
                }
                Err(ReconnectError::CodecGone) => {
                    tracing::debug!("reconnect: the device no longer offers {}", kind.name());
                    codec_gone = true;
                    break;
                }
                Err(ReconnectError::Failed) => {}
            }
            if inner.power.suspending() {
                tracing::info!("reconnect attempt {attempt} ended by sleep, not counted");
                attempt -= 1;
                continue;
            }
            tracing::warn!("reconnect attempt {attempt} failed");
        }
        let Some(r) = reconnected else {
            tracing::debug!(
                "reconnect: gave up after {attempt} attempt(s), {} ms (stopped {}, codec gone {codec_gone}, restart pending {restart_why:?})",
                reconnect_start.elapsed().as_millis(),
                stopped()
            );
            if !stopped() {
                if codec_gone {
                    inner.notify(
                        StreamState::Error,
                        Msg::codec_stop("error.codec_not_supported", kind, CodecStopKind::Unsupported),
                    );
                } else if restart_why.is_none() {
                    // The adapter works, the headphones never answered: off
                    // or out of range, not an error of BlueCaster
                    inner.notify(StreamState::Idle, Msg::new("status.device_unreachable"));
                } else {
                    inner.notify(StreamState::Error, Msg::new("error.reconnect_failed"));
                }
                lost_for_good = true;
            }
            break;
        };
        let listed_now = as_asked(with_assumed(crate::a2dp_stack::remote_caps(&r.remote), &assumed), forced, unlisted);
        // A bit rate test's step ends with the link: the new stream starts
        // with the session's own encoder setup (the test cuts the step short)
        if let Some((own_req, own_config)) = rate_own.take() {
            encoder_req = own_req;
            encoder_config = own_config;
            codec::dev::set_test_kbps(None);
        }
        // The encoder follows the new stream: its MTU and the device's
        // settings (e.g. its SBC bitpool range) may have changed
        let new_config = EncoderConfig {
            mtu: r.mtu,
            peer: peer_params(&*host, &listed_now, kind, channels, &encoder_req),
            ..encoder_config
        };
        if r.mtu != encoder_config.mtu {
            tracing::info!("reconnect: media payload size {} -> {}", encoder_config.mtu, r.mtu);
        }
        // A source-timed stream starts anew in any case: its encoder takes
        // the new link's piconet clock reading
        let changed = new_config != encoder_config || timed_by_link_clock(kind, &new_config.peer);
        tracing::debug!(
            "reconnect: encoder config changed {changed}, pipeline {}",
            if pipeline.is_some() && !changed { "reset" } else { "started anew" }
        );
        encoder_config = new_config;
        inner.rate_test().publish(crate::rate_test::Setup {
            kind,
            config: encoder_config.clone(),
            session: rate_test.session,
        });
        if r.config != config {
            // Set up from what the device lists now: the switch restarts
            inner.set_unlisted_keeps([false; 2]);
        }
        config = r.config;
        // Resume with the same encoder when nothing changed; otherwise, and
        // on a new stack (its media sink is new), with a new pipeline
        if let Some(p) = pipeline.as_ref()
            && !changed
        {
            p.reset();
            // The Idle while the headphones were off cleared the stream
            // info (the UI's, the connected balloon's): the same again
            if back_on {
                inner.stream_info(info.clone());
            }
        } else {
            let sink = match pipeline.take() {
                Some(p) => p.stop(),
                None => host.take_media_sink(),
            };
            let Some(sink) = sink else {
                inner.notify(StreamState::Error, Msg::new("error.encode_thread"));
                lost_for_good = true;
                break;
            };
            let encoder = match codec::create(kind, &encoder_config) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("encoder: {e}");
                    host.return_media_sink(sink);
                    inner.notify(StreamState::Error, Msg::new("error.encoder_init"));
                    lost_for_good = true;
                    break;
                }
            };
            if changed {
                tracing::info!(
                    "encoder set up again: {} {} kbps, mtu {}, ABR {}",
                    kind.name(),
                    encoder.bitrate_kbps(),
                    r.mtu,
                    encoder.abr_active()
                );
            }
            info.bitrate_kbps = encoder.bitrate_kbps();
            info.bitrate_capped = encoder.bitrate_capped();
            info.abr = encoder.abr_active() || vbr;
            info.low_latency = low_latency(kind, &encoder_config.peer).is_some();
            set_queue_max_wait(host.stats(), kind, &encoder_config.peer);
            info.details =
                Some(Box::new(codec_details(kind, &config, &listed_now, &*encoder, r.mtu, format.sample_rate)));
            let (p, new_input) = start_pipeline(
                encoder,
                input_format,
                input_mask,
                channels,
                r.mtu,
                sink,
                &*host,
                matches!(current_source, SourceRequest::AsioBridge),
            );
            if let Ok(mut i) = input.0.lock() {
                *i = new_input;
            }
            pipeline = Some(p);
            inner.stream_info(info.clone());
            publish_asio(&current_source, &info);
        }
        if switch_default_again && let Some((id, name)) = current_source.default_switch_device() {
            default_guard = DefaultDeviceGuard::switch_to(id, name);
            switch_default_again = false;
        }
        headset.reconnected(inner);
        inner.notify(StreamState::Streaming, Msg::new("status.reconnected"));
        // The hearing aid's state after it
        shown_beside = None;
        beside_after = Instant::now() + BESIDE_STATUS_HOLD;
        // The control channel went with the connection
        if airpods {
            inner.start_apple(host.clone(), req.device, apple_product);
        } else if let Some(m) = &makers {
            // From the maker tried last: those before it were not the earbuds'
            inner.start_earbuds_control(m.clone(), host.clone(), req.device);
        }
    }

    // ---- cleanup: producer first, then the encode thread, then the stream ----
    tracing::info!("streaming stopped, cleaning up");
    tracing::debug!(
        "stream: ended after {} s (stop requested {}, lost for good {lost_for_good})",
        session_start.elapsed().as_secs(),
        stopped()
    );
    if let Some(b) = beside {
        b.stop();
    }
    headset.end(inner, &*host);
    health.finish(active.health());
    active.stop();
    host.stats().capture_period_us.store(0, std::sync::atomic::Ordering::Relaxed);
    if let Some(p) = pipeline.take()
        && let Some(s) = p.stop()
    {
        host.return_media_sink(s);
    }
    if let Some(mut v) = volume.take() {
        v.stop();
    }
    host.stop_stream();
    host.disconnect();
    host.set_restore_volume(None);
    drop(output_mute);
    drop(default_guard);
    if !lost_for_good {
        inner.notify(StreamState::Idle, Msg::new("status.ready"));
    } else if !inner.auto_reconnect() {
        // A stack left running would accept the headphones when they are
        // turned on, which they may mean for a phone
        inner.shutdown_host();
    } else {
        // Nothing follows on this link
        host.drop_acl_link(crate::service::LINK_RELEASE_WAIT);
    }
}

#[cfg(test)]
#[path = "stream_golden.rs"]
mod golden;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airpods_only_for_sbc_and_aac_devices() {
        let mut airpods = RemoteCaps::default();
        airpods.add_sbc(1);
        airpods.add_aac(1);
        assert!(!lists_codec_airpods_lack(&airpods));
        // LHDC V5 (a Realme Buds Air 8 Pro's codec information), LDAC, aptX
        for info in [
            &[0x3A, 0x05, 0x00, 0x00, 0x35, 0x4C, 0x35, 0x06, 0x11, 0xF7, 0x80][..],
            &[0x2D, 0x01, 0x00, 0x00, 0xAA, 0x00, 0x3C, 0x07],
            &[0x4F, 0x00, 0x00, 0x00, 0x01, 0x00, 0x32],
        ] {
            let mut other = airpods.clone();
            other.add_vendor(1, info);
            assert!(lists_codec_airpods_lack(&other), "{info:02X?}");
        }
    }

    /// A sink with every codec, and variants: R2 aptX Adaptive, LHDC V5
    /// with low latency and bit rate limits, mono Opus, AAC without VBR or a
    /// bit rate, SBC without dual channel
    fn policy_remotes() -> Vec<RemoteCaps> {
        let v = |vid: u32, cid: u16, value: &[u8]| {
            let mut i = vid.to_le_bytes().to_vec();
            i.extend_from_slice(&cid.to_le_bytes());
            i.extend_from_slice(value);
            i
        };
        let sbc = |modes: u8, max: u8| caps::SbcCapabilities {
            sampling_frequency: 0x03,
            channel_mode: modes,
            block_length: 0x0F,
            subbands: 0x03,
            allocation_method: 0x03,
            min_bitpool: 2,
            max_bitpool: max,
        };
        let aac = |rate: u32, vbr: bool| caps::AacCapabilities {
            object_types: 0xC0,
            sampling_frequency: 0x018,
            channels: 0x0C,
            bit_rate: rate,
            vbr,
        };
        let mut full = RemoteCaps::default();
        full.add_sbc_caps(1, sbc(0x0F, 53));
        full.add_aac_caps(2, aac(320_000, true));
        full.add_vendor(3, &v(0x12D, 0x00AA, &[0x3C, 0x07]));
        full.add_vendor(4, &v(0x53A, 0x4C35, &[0x35, 0x06, 0x11, 0x40, 0x00]));
        full.add_vendor(5, &v(0xE0, 0x0001, &[0x92]));
        full.add_vendor(6, &v(0x5F1, 0x1005, &[2, 0, 3, 0, 0, 0, 0x1F, 0x40, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        let mut r1 = vec![0x19, 0x0A, 0x37, 0x6A, 0x00, 0xAF, 0x64, 0x4B, 0x00, 0x00, 0xAA];
        r1.resize(24, 0);
        full.add_vendor(7, &v(0xD7, 0x00AD, &r1));
        full.add_vendor(8, &v(0x75, 0x0103, &[0x3E]));
        full.add_vendor(9, &v(0x0A, 0x0001, &[0x03, 0x23]));
        full.add_vendor(10, &v(0x4F, 0x0001, &[0x32]));
        let mut other = RemoteCaps::default();
        other.add_sbc_caps(1, sbc(0x0B, 35));
        other.add_aac_caps(2, aac(0, false));
        other.add_vendor(3, &v(0x53A, 0x4C35, &[0x30, 0x16, 0x11, 0x00, 0x00]));
        other.add_vendor(4, &v(0xE0, 0x0001, &[0x89]));
        let mut r2 = vec![0x39, 0x0A, 0x37, 0x6A, 0x00, 0xAF, 0x64, 0x4B, 0x00, 0x01, 0x03, 0x00, 0x00, 0x0F];
        r2.resize(24, 0);
        other.add_vendor(5, &v(0xD7, 0x00AD, &r2));
        other.add_vendor(6, &v(0x75, 0x0103, &[0x31]));
        let mut unknown = RemoteCaps::default();
        unknown.add_sbc(1);
        unknown.add_aac(2);
        vec![full, other, unknown]
    }

    /// Profile requests over the codec choice, ABR, the cards' settings and
    /// the SBC setup
    fn policy_requests() -> Vec<StreamRequest> {
        let mut out = Vec::new();
        for codec in ["auto", "sbc", "sbcxq", "aac", "lhdcv5", "aptxad", "opus05", "faststream"] {
            for abr in [false, true] {
                for card in [false, true] {
                    let mut r = crate::profiles::Profile {
                        device_address: "AA:BB:CC:DD:EE:FF".into(),
                        codec: codec.into(),
                        abr,
                        ..Default::default()
                    }
                    .to_request(1023)
                    .unwrap();
                    r.options.set_bool("lhdcv5_low_latency", card);
                    r.options.set_bool("aptxad_source_timed", card);
                    if card {
                        r.options.set_u8("sbc_bitpool", 40);
                        r.options.set_u8("sbcxq_bitpool", 45);
                        let frame = codec::sbc::SbcParams {
                            blocks: 8,
                            channel_mode: Some(codec::sbc::ChannelMode::DualChannel),
                            ..r.sbc_frame()
                        };
                        r.set_sbc_frame(frame);
                    }
                    out.push(r);
                }
            }
        }
        out
    }

    /// The one flat encoder setup every codec's fields were in before each
    /// codec family had its own part ([`codec::FamilyPeer`])
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    struct Flat {
        lhdcv5_bitrate_limits: u8,
        sbc_min_bitpool: u8,
        sbc_max_bitpool: u8,
        sbc_bitpool: u8,
        sbc: codec::sbc::SbcParams,
        sbc_unlisted: bool,
        opus_frame_ms: u8,
        opus_channels: u8,
        opus_max_bitrate: u32,
        aac_max_bitrate: u32,
        aptxad_r2: bool,
        aptxad_source_timed: bool,
        lhdcv5_low_latency: bool,
        ssc_unlimited: bool,
    }

    impl Flat {
        /// `peer` in the flat shape, its own family's fields filled
        fn of(peer: &PeerParams) -> Flat {
            Flat {
                lhdcv5_bitrate_limits: peer.get::<codec::peer::LhdcV5Peer>().bitrate_limits,
                sbc_min_bitpool: peer.get::<codec::peer::SbcPeer>().min_bitpool,
                sbc_max_bitpool: peer.get::<codec::peer::SbcPeer>().max_bitpool,
                sbc_bitpool: peer.get::<codec::peer::SbcPeer>().bitpool,
                sbc: peer.get::<codec::peer::SbcPeer>().params,
                sbc_unlisted: peer.get::<codec::peer::SbcPeer>().unlisted,
                opus_frame_ms: peer.get::<codec::peer::OpusPeer>().frame_ms,
                opus_channels: peer.get::<codec::peer::OpusPeer>().channels,
                opus_max_bitrate: peer.get::<codec::peer::OpusPeer>().max_bitrate,
                aac_max_bitrate: peer.get::<codec::peer::AacPeer>().max_bitrate,
                aptxad_r2: peer.get::<codec::peer::AptxAdaptivePeer>().r2,
                aptxad_source_timed: peer.get::<codec::peer::AptxAdaptivePeer>().source_timed,
                lhdcv5_low_latency: peer.get::<codec::peer::LhdcV5Peer>().low_latency,
                ssc_unlimited: peer.get::<codec::peer::SscPeer>().unlimited,
            }
        }

        /// The fields a `kind` encoder reads, the others at 0
        fn of_kind(self, kind: CodecKind) -> Flat {
            let f = self;
            match kind {
                CodecKind::Sbc | CodecKind::SbcXq => Flat {
                    sbc_min_bitpool: f.sbc_min_bitpool,
                    sbc_max_bitpool: f.sbc_max_bitpool,
                    sbc_bitpool: f.sbc_bitpool,
                    sbc: f.sbc,
                    sbc_unlisted: f.sbc_unlisted,
                    ..Flat::default()
                },
                CodecKind::Opus | CodecKind::Opus05 => Flat {
                    opus_frame_ms: f.opus_frame_ms,
                    opus_channels: f.opus_channels,
                    opus_max_bitrate: f.opus_max_bitrate,
                    ..Flat::default()
                },
                CodecKind::Aac => Flat { aac_max_bitrate: f.aac_max_bitrate, ..Flat::default() },
                CodecKind::AptxAdaptive => {
                    Flat { aptxad_r2: f.aptxad_r2, aptxad_source_timed: f.aptxad_source_timed, ..Flat::default() }
                }
                CodecKind::LhdcV5 => Flat {
                    lhdcv5_bitrate_limits: f.lhdcv5_bitrate_limits,
                    lhdcv5_low_latency: f.lhdcv5_low_latency,
                    ..Flat::default()
                },
                CodecKind::Ssc => Flat { ssc_unlimited: f.ssc_unlimited, ..Flat::default() },
                _ => Flat::default(),
            }
        }

        /// What the flat setup held for every codec, as
        /// [`codec::caps::RemoteCaps::listed_key`] packs it
        fn listed_key(self) -> u64 {
            u64::from(self.lhdcv5_bitrate_limits)
                | u64::from(self.sbc_min_bitpool) << 8
                | u64::from(self.sbc_max_bitpool) << 16
                | u64::from(self.sbc_unlisted) << 24
        }
    }

    /// The encoder's peer inputs, ABR, a further headphone's budget and
    /// the developer-mode warning through the codecs' descriptors are the
    /// matches on the codec kind they replaced; each encoder gets the
    /// fields it read from the flat setup, and what that held for every
    /// codec still decides a reconnect ([`PeerParams::listed_key`])
    #[test]
    fn descriptor_stream_policy_is_the_codec_matches_it_replaced() {
        let old_peer = |remote: &RemoteCaps, kind: CodecKind, channels: u32, req: &StreamRequest| {
            let (opus_frame_ms, opus_channels, opus_max_bitrate) = remote.opus_params(kind, channels);
            let sbc = match kind {
                CodecKind::Sbc | CodecKind::SbcXq => remote.sbc_params(kind, req.sbc_params(kind)).0,
                _ => Default::default(),
            };
            let a = asks(req, kind, remote);
            Flat {
                lhdcv5_bitrate_limits: remote.lhdcv5_bitrate_limits(),
                sbc_min_bitpool: remote.sbc_min_bitpool(),
                sbc_max_bitpool: remote.sbc_max_bitpool(),
                sbc_bitpool: match kind {
                    CodecKind::Sbc => req.bitpools().sbc,
                    CodecKind::SbcXq => req.bitpools().sbcxq,
                    _ => 0,
                },
                sbc,
                sbc_unlisted: remote.sbc_unlisted(),
                opus_frame_ms,
                opus_channels,
                opus_max_bitrate,
                aac_max_bitrate: if kind == CodecKind::Aac { remote.aac_max_bitrate() } else { 0 },
                aptxad_source_timed: kind == CodecKind::AptxAdaptive && a.aptxad_source_timed,
                aptxad_r2: kind == CodecKind::AptxAdaptive && remote.aptxad_r2(),
                lhdcv5_low_latency: kind == CodecKind::LhdcV5 && remote.lhdcv5_low_latency(a),
                ssc_unlimited: kind == CodecKind::Ssc && remote.ssc_unlimited(),
            }
        };
        let old_abr = |req: &StreamRequest, kind: CodecKind, vbr: bool| {
            req.abr
                && (matches!(kind, CodecKind::Ldac | CodecKind::LhdcV5 | CodecKind::AptxAdaptive | CodecKind::Ssc)
                    || (kind == CodecKind::Aac && vbr))
                || (req.abr && matches!(kind, CodecKind::Sbc | CodecKind::SbcXq) && req.codec == Some(kind))
        };
        let old_listed = |kind: CodecKind, p: &Flat| match kind {
            CodecKind::LhdcV5 => p.lhdcv5_bitrate_limits & 0x30 != 0,
            CodecKind::Sbc | CodecKind::SbcXq => p.sbc_max_bitpool >= 2,
            CodecKind::Aac => p.aac_max_bitrate != 0,
            CodecKind::Opus05 => p.opus_max_bitrate != 0,
            _ => false,
        };
        let old_budget = |kind: CodecKind, b: crate::multi_out::Budget, p: &mut Flat, q: &mut Quality| {
            let (aac, sbc) = match b {
                crate::multi_out::Budget::Modest => (192_000, 35),
                crate::multi_out::Budget::Low => (128_000, 29),
            };
            match kind {
                CodecKind::Aac => {
                    let sink = p.aac_max_bitrate;
                    p.aac_max_bitrate = if sink == 0 { aac } else { sink.min(aac) };
                }
                CodecKind::Sbc => p.sbc_bitpool = sbc,
                CodecKind::AptxAdaptive => *q = Quality::Standard,
                _ => {}
            }
        };
        for remote in &policy_remotes() {
            for req in &policy_requests() {
                for kind in CodecKind::ALL {
                    for channels in [1, 2] {
                        let peer = peer_inputs(remote, kind, channels, req);
                        let old = old_peer(remote, kind, channels, req);
                        if built_in(kind) {
                            assert_eq!(Flat::of(&peer).of_kind(kind), old.of_kind(kind), "{kind} {channels} {req:?}");
                        }
                        assert_eq!(peer.listed_key, old.listed_key(), "{kind}");
                        assert_eq!(peer.link_clock, None);
                        // Developer mode's clearing of the sink's maximums
                        let mut cleared = old;
                        cleared.lhdcv5_bitrate_limits &= !0x30;
                        if cleared.sbc_max_bitpool >= 2 {
                            cleared.sbc_max_bitpool = u8::MAX;
                        }
                        cleared.aac_max_bitrate = 0;
                        cleared.opus_max_bitrate = 0;
                        assert_eq!(remote.listed_key(true), cleared.listed_key(), "{kind}");
                        if let Some(c) = codec::descriptor(kind) {
                            let mut p = peer.clone();
                            c.ignore_sink_max(&mut p);
                            assert_eq!(Flat::of(&p).of_kind(kind), cleared.of_kind(kind), "{kind} {req:?}");
                        }
                        assert_eq!(
                            built_in(kind) && old_listed(kind, &old),
                            codec::descriptor(kind).is_some_and(|c| c.sink_max_listed(&peer)),
                            "{kind}"
                        );
                        for budget in [crate::multi_out::Budget::Modest, crate::multi_out::Budget::Low] {
                            let mut new = EncoderConfig {
                                sample_rate: 48000,
                                channels,
                                quality: Quality::High,
                                mtu: 1000,
                                bits_per_sample: 16,
                                abr: true,
                                peer: peer.clone(),
                            };
                            let (mut old_flat, mut old_quality) = (Flat::of(&peer), Quality::High);
                            apply_budget(kind, budget, &mut new);
                            old_budget(kind, budget, &mut old_flat, &mut old_quality);
                            assert_eq!(Flat::of(&new.peer).of_kind(kind), old_flat.of_kind(kind), "{kind} {budget:?}");
                            assert_eq!(new.quality, old_quality, "{kind} {budget:?}");
                        }
                    }
                    let a = asks(req, kind, remote);
                    assert_eq!(stream_abr(req, kind, a), old_abr(req, kind, a.vbr), "{kind} {req:?}");
                }
            }
        }
    }

    /// The codecs' bit depths and ABR through their descriptors are the
    /// matches on the codec kind they replaced (both bit depth sites: the
    /// stream's, and a further headphone's with nothing wanted)
    #[test]
    fn descriptor_bits_and_abr_are_the_codec_matches_they_replaced() {
        let old_bits = |remote: &RemoteCaps, kind: CodecKind, rate: u32, depth: Option<u32>, source_16bit: bool| match (
            kind, depth,
        ) {
            (CodecKind::AptxAdaptive, _) => 24,
            (CodecKind::Ssc, depth) => remote.ssc_bits(rate, depth == Some(16) || source_16bit),
            (_, Some(16)) => 16,
            _ if source_16bit => 16,
            (CodecKind::Ldac | CodecKind::AptxHd, _) => 24,
            (CodecKind::LhdcV5, _) if remote.lhdcv5_24bit() => 24,
            _ => 16,
        };
        let old_extra_bits = |remote: &RemoteCaps, kind: CodecKind, rate: u32| match kind {
            CodecKind::AptxAdaptive | CodecKind::Ldac | CodecKind::AptxHd => 24,
            CodecKind::Ssc => remote.ssc_bits(rate, false),
            CodecKind::LhdcV5 if remote.lhdcv5_24bit() => 24,
            _ => 16,
        };
        let lhdc = |bits: u8| {
            let mut r = RemoteCaps::default();
            r.add_vendor(1, &[0x3A, 0x05, 0, 0, 0x35, 0x4C, 0x35, bits, 0x11, 0x40, 0x00]);
            r
        };
        let ssc = |flags: u8| {
            let mut r = RemoteCaps::default();
            r.add_vendor(1, &[0x75, 0, 0, 0, 0x03, 0x01, flags]);
            r
        };
        let remotes = [RemoteCaps::default(), lhdc(0x06), lhdc(0x04), ssc(0x3E), ssc(0x14), ssc(0x10), ssc(0x04)];
        for remote in &remotes {
            for kind in CodecKind::ALL {
                for rate in [44100, 48000, 96000] {
                    for depth in [None, Some(16), Some(24)] {
                        for source_16bit in [false, true] {
                            let source_16bit = source_16bit && depth.is_none();
                            assert_eq!(
                                stream_bits(remote, kind, rate, depth == Some(16) || source_16bit),
                                old_bits(remote, kind, rate, depth, source_16bit),
                                "{kind} {rate} {depth:?} {source_16bit}"
                            );
                        }
                    }
                    assert_eq!(stream_bits(remote, kind, rate, false), old_extra_bits(remote, kind, rate), "{kind}");
                }
            }
        }
        for kind in CodecKind::ALL {
            let old = matches!(kind, CodecKind::Ldac | CodecKind::LhdcV5 | CodecKind::AptxAdaptive | CodecKind::Ssc);
            assert_eq!(abr_capable(kind), old, "{kind}");
            assert_eq!(built_in(kind), kind.available(), "{kind}");
        }
    }

    #[test]
    fn sbc_abr_only_for_a_profile_of_that_codec() {
        let req = |codec: &str, abr: bool| {
            crate::profiles::Profile {
                device_address: "AA:BB:CC:DD:EE:FF".into(),
                codec: codec.into(),
                abr,
                ..Default::default()
            }
            .to_request(1023)
            .unwrap()
        };
        assert!(sbc_abr(&req("sbc", true), CodecKind::Sbc));
        assert!(sbc_abr(&req("sbcxq", true), CodecKind::SbcXq));
        // ABR off, or another codec asked for (Auto, a fallback from LDAC)
        assert!(!sbc_abr(&req("sbc", false), CodecKind::Sbc));
        assert!(!sbc_abr(&req("auto", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("ldac", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("sbcxq", true), CodecKind::Sbc));
        assert!(!sbc_abr(&req("faststream", true), CodecKind::FastStream));
    }

    #[test]
    fn only_a_stopped_adapter_recovers_with_reconnecting_off() {
        assert!(needs_auto_reconnect(LinkCheck::Reconnect));
        assert!(needs_auto_reconnect(LinkCheck::SleepThrough));
        assert!(needs_auto_reconnect(LinkCheck::Restart(RESUMED)));
        assert!(!needs_auto_reconnect(LinkCheck::Restart(ADAPTER_STOPPED)));
        assert!(!needs_auto_reconnect(LinkCheck::Fine));
    }

    #[test]
    fn headphones_out_of_range_are_tried_again_less_often() {
        // A lost link: three pages 3 s apart, then the slow ones
        let std = AwayReconnect::Standard;
        let attempts = reconnect_attempts(false, false, std).unwrap();
        assert_eq!(attempts, 13);
        let waits: Vec<u64> = (1..=attempts).map(|a| reconnect_wait(a, false, false, std).as_secs()).collect();
        assert_eq!(waits, [3, 3, 3, 15, 30, 60, 60, 60, 60, 60, 60, 60, 60]);
        // Bounded: under ten minutes of waiting
        assert!(waits.iter().sum::<u64>() < 600);
        // Headphones turned back on, and a new stack: quick attempts only
        assert_eq!(reconnect_attempts(false, true, std), Some(LINK_LOSS_ATTEMPTS));
        assert_eq!(reconnect_attempts(true, false, std), Some(RESTART_ATTEMPTS));
        assert!((1..=20).all(|a| reconnect_wait(a, false, true, std) == RECONNECT_WAIT));
        assert!((1..=20).all(|a| reconnect_wait(a, true, false, std) == RECONNECT_WAIT));
    }

    #[test]
    fn developer_mode_sets_the_out_of_range_pages() {
        let every = Duration::from_secs(120);
        // Repeat: the quick attempts, then `times` pages `every` apart
        let repeat = AwayReconnect::Repeat { every, times: 4 };
        assert_eq!(reconnect_attempts(false, false, repeat), Some(LINK_LOSS_ATTEMPTS + 4));
        let waits: Vec<u64> = (1..=7).map(|a| reconnect_wait(a, false, false, repeat).as_secs()).collect();
        assert_eq!(waits, [3, 3, 3, 120, 120, 120, 120]);
        // Unlimited: no end, the same wait each time
        let unlimited = AwayReconnect::Unlimited { every };
        assert_eq!(reconnect_attempts(false, false, unlimited), None);
        assert_eq!(reconnect_wait(500, false, false, unlimited), every);
        // Off: the quick attempts only
        assert_eq!(reconnect_attempts(false, false, AwayReconnect::Off), Some(LINK_LOSS_ATTEMPTS));
        // Headphones turned back on and a new stack keep their quick attempts
        assert_eq!(reconnect_attempts(false, true, unlimited), Some(LINK_LOSS_ATTEMPTS));
        assert_eq!(reconnect_attempts(true, false, unlimited), Some(RESTART_ATTEMPTS));
    }

    #[test]
    fn late_device_off_only_transitions_before_back_on_or_restart() {
        assert!(should_wait_for_late_device_off(false, None, true));
        assert!(!should_wait_for_late_device_off(false, None, false));
        assert!(!should_wait_for_late_device_off(true, None, true));
        assert!(!should_wait_for_late_device_off(false, Some(RESUMED), true));
    }

    #[test]
    fn a_working_link_is_left_alone() {
        assert_eq!(check_link(false, false, false, false), LinkCheck::Fine);
    }

    #[test]
    fn failures_while_awake_reconnect_or_restart() {
        assert_eq!(check_link(true, false, false, false), LinkCheck::Reconnect);
        assert_eq!(check_link(false, true, false, false), LinkCheck::Restart(ADAPTER_STOPPED));
        assert_eq!(check_link(true, true, false, false), LinkCheck::Restart(ADAPTER_STOPPED));
    }

    #[test]
    fn after_resume_the_stack_is_restarted() {
        assert_eq!(check_link(false, false, true, false), LinkCheck::Restart(RESUMED));
        assert_eq!(check_link(true, true, true, false), LinkCheck::Restart(RESUMED));
    }

    #[test]
    fn going_to_sleep_sleeps_through_a_lost_adapter_or_link() {
        // The hardware log of 2026-10-17: transfers cancelled after the
        // going-to-sleep notification
        assert_eq!(check_link(false, true, false, true), LinkCheck::SleepThrough);
        assert_eq!(check_link(true, false, false, true), LinkCheck::SleepThrough);
        assert_eq!(check_link(true, true, false, true), LinkCheck::SleepThrough);
        // A stack still stale from an earlier sleep is not restarted now
        assert_eq!(check_link(false, true, true, true), LinkCheck::SleepThrough);
    }

    #[test]
    fn sources_as_the_ui_shows_them() {
        assert_eq!(SourceRequest::TestTone.info(), SourceInfo { kind: "tone", name: String::new(), waiting: false });
        let app = SourceRequest::Application { exe: "Spotify.exe".into() }.info();
        assert_eq!((app.kind, app.name.as_str()), ("app", "Spotify.exe"));
        let dev = SourceRequest::VirtualDevice { id: "{x}".into(), name: "CABLE".into(), auto_switch: true }.info();
        assert_eq!((dev.kind, dev.name.as_str()), ("virtual", "CABLE"));
        assert_eq!(SourceRequest::SystemLoopback.info().kind, "loopback");
    }

    #[test]
    fn codec_keys_of_a_device() {
        let mut remote = caps::RemoteCaps::default();
        assert!(codec_keys(&remote).is_empty());
        remote.add_sbc(1);
        remote.add_aac(2);
        let keys = codec_keys(&remote);
        assert!(keys.contains(&"sbc".to_string()) && keys.contains(&"aac".to_string()));
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn a_codec_streamed_with_before_is_taken_as_listed() {
        // Sony WF-1000XM6 in their LE Audio mode: SBC and AAC listed, LDAC
        // taken on the SBC endpoint
        let mut remote = caps::RemoteCaps::default();
        remote.add_sbc(1);
        remote.add_aac(2);
        assert!(!remote.has(CodecKind::Ldac));
        let taken = with_assumed(remote.clone(), &[CodecKind::Ldac]);
        assert!(taken.has(CodecKind::Ldac) && taken.has(CodecKind::Aac));
        // One it lists stays as listed
        assert_eq!(with_assumed(remote.clone(), &[CodecKind::Aac]), remote);
        assert_eq!(with_assumed(remote.clone(), &[]), remote);
    }

    #[test]
    fn only_a_refusal_clears_the_mark_of_a_codec_taken_as_listed() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        assert!(assumed_refused(true, &refused));
        // A codec the device lists has no mark to clear
        assert!(!assumed_refused(false, &refused));
        // No answer, a link that went down: nothing learned about the codec
        assert!(!assumed_refused(true, &ConfigFailure::Host(ConfigureError::NoAnswer)));
        assert!(!assumed_refused(true, &ConfigFailure::Host(ConfigureError::NotConnected)));
    }

    #[test]
    fn only_an_unlisted_codec_of_a_known_device_is_marked() {
        // Never connected: nothing known, nothing marked
        let mut c = KnownCodecs::default();
        assert!(!c.set_assumed(CodecKind::Ldac, true));
        assert!(c.assumed.is_empty());
        c.keys = vec!["sbc".into(), "aac".into()];
        // SBC is every device's, AAC it lists
        assert!(!c.set_assumed(CodecKind::Sbc, true));
        assert!(!c.set_assumed(CodecKind::Aac, true));
        assert!(c.set_assumed(CodecKind::Ldac, true));
        assert!(!c.set_assumed(CodecKind::Ldac, true));
        assert_eq!(c.assumed, ["ldac"]);
        assert_eq!(c.assumed_unlisted(), ["ldac"]);
        // Listed again: the mark stays stored, not offered as one to switch
        c.keys.push("ldac".into());
        assert!(c.assumed_unlisted().is_empty());
        assert!(!c.set_assumed(CodecKind::Ldac, false));
        assert_eq!(c.assumed, ["ldac"]);
        c.keys.pop();
        assert!(c.set_assumed(CodecKind::Ldac, false));
        assert!(c.assumed.is_empty());
    }

    #[test]
    fn a_codec_is_taken_as_listed_once_it_has_played_for_a_while() {
        let t0 = Instant::now();
        let mut once = AssumedOnce::new(Some(CodecKind::Ldac), t0);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(5)), None);
        // A lost connection starts the count again
        assert_eq!(once.tick(false, t0 + Duration::from_secs(20)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(25)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(40)), None);
        assert_eq!(once.tick(true, t0 + Duration::from_secs(55)), Some(CodecKind::Ldac));
        // Once
        assert_eq!(once.tick(true, t0 + Duration::from_secs(90)), None);
        // Nothing asked for beyond the list: nothing to record
        let mut none = AssumedOnce::new(None, t0);
        assert_eq!(none.tick(true, t0 + Duration::from_secs(90)), None);
    }

    #[test]
    fn going_to_sleep_keeps_a_working_stream() {
        assert_eq!(check_link(false, false, false, true), LinkCheck::Fine);
        assert_eq!(check_link(false, false, true, true), LinkCheck::Fine);
    }

    #[test]
    fn the_device_before_is_restored_unless_it_was_the_target() {
        assert_eq!(restore_target(Some("{a}".into()), "{b}"), Some("{a}".into()));
        assert_eq!(restore_target(Some("{b}".into()), "{b}"), None);
        assert_eq!(restore_target(None, "{b}"), None);
    }

    #[test]
    fn the_default_output_stays_switched_for_a_session_to_the_same_device() {
        // Settings changed: the next session switches to the same device
        let mut h = DefaultHandover { next: Some("{cable}".into()), restore: None };
        assert_eq!(h.end(Some("{cable}"), "{speakers}".into()), None);
        assert_eq!(h.restore.as_deref(), Some("{speakers}"));
        // Not left to restore while the next session starts
        assert_eq!(h.unclaimed(), None);
        // It never switched (it failed before): restored when it ends
        h.next = None;
        assert_eq!(h.unclaimed().as_deref(), Some("{speakers}"));
        assert_eq!(h, DefaultHandover::default());
        // Another device next, or no session next: restored now
        let mut h = DefaultHandover { next: Some("{other}".into()), restore: None };
        assert_eq!(h.end(Some("{cable}"), "{speakers}".into()).as_deref(), Some("{speakers}"));
        let mut h = DefaultHandover::default();
        assert_eq!(h.end(Some("{cable}"), "{speakers}".into()).as_deref(), Some("{speakers}"));
        assert_eq!(h, DefaultHandover::default());
    }

    #[test]
    fn loopback_stands_in_for_a_missing_output_device() {
        let out = |id: &str| SourceRequest::OutputDevice { id: id.into(), name: "Speakers".into(), auto_switch: true };
        assert!(loopback_may_replace(&out("{speakers}")));
        assert!(!loopback_may_replace(&out("")));
        let info = out("{speakers}").info();
        assert_eq!((info.kind, info.name.as_str()), ("output", "Speakers"));
    }

    #[test]
    fn loopback_stands_in_for_a_chosen_virtual_device_only() {
        let virt = |id: &str| SourceRequest::VirtualDevice { id: id.into(), name: "CABLE".into(), auto_switch: true };
        assert!(loopback_may_replace(&virt("{x}")));
        assert!(!loopback_may_replace(&virt("")));
        assert!(!loopback_may_replace(&SourceRequest::SystemLoopback));
        assert!(!loopback_may_replace(&SourceRequest::TestTone));
        assert!(!loopback_may_replace(&SourceRequest::Application { exe: "x.exe".into() }));
    }

    #[test]
    fn only_an_auto_switched_virtual_or_output_device_is_made_the_default() {
        let virt =
            |id: &str, auto_switch| SourceRequest::VirtualDevice { id: id.into(), name: "CABLE".into(), auto_switch };
        assert_eq!(virt("{x}", true).default_switch(), Some("{x}"));
        assert_eq!(virt("{x}", false).default_switch(), None);
        assert_eq!(virt("", true).default_switch(), None);
        // A physical output device too (issue #86)
        let out =
            |id: &str, auto_switch| SourceRequest::OutputDevice { id: id.into(), name: "Speakers".into(), auto_switch };
        assert_eq!(out("{spk}", true).default_switch_device(), Some(("{spk}", "Speakers")));
        assert_eq!(out("{spk}", false).default_switch(), None);
        assert_eq!(out("", true).default_switch(), None);
        assert_eq!(SourceRequest::SystemLoopback.default_switch(), None);
    }

    #[test]
    fn discontinuities_are_logged_as_they_increase_at_most_every_2_s() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut log = DiscontinuityLog::default();
        assert_eq!(log.check(0, at(0)), None);
        assert_eq!(log.check(1, at(200)), Some((1, 1)));
        // More within 2 s: held back, reported together after
        assert_eq!(log.check(3, at(400)), None);
        assert_eq!(log.check(4, at(2000)), None);
        assert_eq!(log.check(4, at(2200)), Some((4, 3)));
        // No change: nothing to say, however long
        assert_eq!(log.check(4, at(9000)), None);
        assert_eq!(log.check(5, at(9200)), Some((5, 1)));
        // A new capture counts from 0 again
        assert_eq!(log.check(2, at(12000)), Some((2, 2)));
    }

    #[test]
    fn a_refused_sbc_xq_falls_back_to_sbc_when_allowed() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        let no_answer = ConfigFailure::Host(ConfigureError::NoAnswer);
        let xq = CodecKind::SbcXq;
        assert!(sbc_xq_fallback(xq, &refused, None, false));
        assert!(sbc_xq_fallback(xq, &no_answer, None, false));
        assert!(sbc_xq_fallback(xq, &refused, Some(xq), true));
        // Asked for SBC XQ without codec fallback: an error, as before
        assert!(!sbc_xq_fallback(xq, &refused, Some(xq), false));
        // Not connected any more, or no configuration of it: no retry
        assert!(!sbc_xq_fallback(xq, &ConfigFailure::Host(ConfigureError::NotConnected), None, false));
        assert!(!sbc_xq_fallback(xq, &ConfigFailure::Build(ConfigError::NotOffered(xq)), None, false));
        // Other codecs are not retried
        assert!(!sbc_xq_fallback(CodecKind::Ldac, &refused, None, true));
    }

    #[test]
    fn a_refused_source_timed_aptx_adaptive_connects_again() {
        let refused = ConfigFailure::Host(ConfigureError::Refused);
        let ad = CodecKind::AptxAdaptive;
        let source = caps::Asks { aptxad_source_timed: true, ..caps::Asks::default() };
        assert!(source_timed_retry(ad, &refused, source));
        // No answer, or no configuration: no retry
        assert!(!source_timed_retry(ad, &ConfigFailure::Host(ConfigureError::NoAnswer), source));
        assert!(!source_timed_retry(ad, &ConfigFailure::Build(ConfigError::NotOffered(ad)), source));
        // Host-timed, or another codec: an error, as before
        assert!(!source_timed_retry(ad, &refused, caps::Asks::default()));
        assert!(!source_timed_retry(CodecKind::Aac, &refused, source));
    }

    #[test]
    fn source_timing_is_asked_for_without_developer_mode() {
        let remote = RemoteCaps::default();
        let request = |developer: bool| {
            let mut r = crate::profiles::Profile {
                device_address: "00:11:22:33:44:55".into(),
                codec: "aptxad".into(),
                aptxad_source_timed: true,
                ..Default::default()
            }
            .to_request(1000)
            .unwrap();
            r.developer_codecs = developer;
            r
        };
        let ad = CodecKind::AptxAdaptive;
        assert!(asks(&request(true), ad, &remote).aptxad_source_timed);
        // Developer mode off too: the card's switch is everyone's (issue #671)
        assert!(asks(&request(false), ad, &remote).aptxad_source_timed);
        // Its own: not another codec's
        assert!(!asks(&request(true), CodecKind::Aac, &remote).aptxad_source_timed);
    }

    #[test]
    fn the_maker_a_probe_found_is_kept_with_the_codecs() {
        let found = KnownCodecs { probed: Some(vendor::SOUNDPEATS.into()), ..KnownCodecs::default() };
        let json = serde_json::to_string(&found).unwrap();
        assert!(json.contains(r#""probed":"soundpeats""#), "{json}");
        assert_eq!(serde_json::from_str::<KnownCodecs>(&json).unwrap(), found);
        // Not written when none was found; older records read as none
        assert!(!serde_json::to_string(&KnownCodecs::default()).unwrap().contains("probed"));
        let old: KnownCodecs = serde_json::from_str(r#"{"keys":["sbc"],"vendor":"huawei"}"#).unwrap();
        assert_eq!(old.probed, None);
    }

    #[test]
    fn vivo_earbuds_marked_by_beta_2_are_looked_at_again() {
        // 3.1.5-beta.2 marked the TWS 5 Pro as not vivo's (issue #814)
        let old: KnownCodecs = serde_json::from_str(r#"{"keys":["sbc"],"le_audio_asked":true}"#).unwrap();
        assert!(!old.le_audio_asked);
        let now = KnownCodecs { le_audio_asked: true, ..KnownCodecs::default() };
        let text = serde_json::to_string(&now).unwrap();
        assert!(text.contains(r#""vivo_checked":true"#), "{text}");
        assert!(serde_json::from_str::<KnownCodecs>(&text).unwrap().le_audio_asked);
    }

    #[test]
    fn opus05_only_in_developer_mode() {
        let Some(ep) = caps::local_endpoints().into_iter().find(|e| e.kind == CodecKind::Opus05) else {
            return;
        };
        // A PipeWire sink: SBC and Opus 05
        let mut pipewire = RemoteCaps::default();
        pipewire.add_sbc(1);
        pipewire.add_vendor(2, &ep.caps);
        assert!(pipewire.has(CodecKind::Opus05));
        let request = |codec: &str, developer: bool| {
            let mut r = crate::profiles::Profile {
                device_address: "00:11:22:33:44:55".into(),
                codec: codec.into(),
                ..Default::default()
            }
            .to_request(1000)
            .unwrap();
            r.developer_codecs = developer;
            r
        };
        let choose = |req: &StreamRequest| {
            let (remote, blocked) = without_developer_codecs(req, pipewire.clone());
            let chosen = caps::choose_in(&remote, req.codec, true, &req.auto_order);
            (remote.has(CodecKind::Opus05), developer_reason(chosen, blocked))
        };
        // Developer mode: offered and used as chosen
        let (offered, c) = choose(&request("opus05", true));
        assert!(offered);
        assert_eq!(c.unwrap(), caps::Choice { kind: CodecKind::Opus05, replaced: None });
        // Off: as if the device did not offer it; the one chosen falls back,
        // for developer mode's reason
        let (offered, c) = choose(&request("opus05", false));
        assert!(!offered);
        assert_eq!(
            c.unwrap(),
            caps::Choice { kind: CodecKind::Sbc, replaced: Some((CodecKind::Opus05, Unavailable::DeveloperMode)) }
        );
        // Another codec the device lacks keeps its own reason
        let (_, c) = choose(&request("ldac", false));
        assert_eq!(c.unwrap().replaced, Some((CodecKind::Ldac, Unavailable::NotSupported)));
        // Auto never took it anyway
        assert_eq!(choose(&request("auto", false)).1.unwrap().kind, CodecKind::Sbc);
        // Until the stream starts, a profile's request has it off
        assert!(!request("opus05", false).developer_codecs);
        assert!(
            !crate::profiles::Profile { device_address: "00:11:22:33:44:55".into(), ..Default::default() }
                .to_request(1000)
                .unwrap()
                .developer_codecs
        );
    }
}
