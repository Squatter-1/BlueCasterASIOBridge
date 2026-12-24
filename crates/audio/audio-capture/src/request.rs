//! What a session asks to capture ([`SourceRequest`]) and the source as the
//! UI shows it ([`SourceInfo`]): the user's choice, before it is a
//! [`Source`](crate::Source) that can be opened (an application may not
//! run, a device may have been left empty).

/// A device name for a log line, in the typographic quotes the core's
/// masker takes for a name (bluecaster-core's diag.rs, `quoted`)
fn quoted(name: &str) -> String {
    format!("\u{201C}{name}\u{201D}")
}

/// Where a stream's audio comes from. OutputDevice: loopback of that output
/// device (issue #193). A virtual or output device with auto_switch is made
/// the Windows default output while the session runs (issue #86).
/// InputDevice: a recording device (microphone, line in), recorded as it is
/// (developer mode, the Auracast tab). Received: what the A2DP sink tool
/// receives from a phone or another PC (developer mode). PcLink: what
/// another PC sends over the PC audio link (developer mode, the core's pc_link.rs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRequest {
    SystemLoopback,
    VirtualDevice { id: String, name: String, auto_switch: bool },
    OutputDevice { id: String, name: String, auto_switch: bool },
    InputDevice { id: String, name: String },
    Application { exe: String },
    TestTone,
    Received,
    PcLink,
    AsioBridge,
}

impl SourceRequest {
    /// The output device a session of this source makes Windows' default
    pub fn default_switch(&self) -> Option<&str> {
        self.default_switch_device().map(|(id, _)| id)
    }

    /// As [`SourceRequest::default_switch`], with the device's name
    pub fn default_switch_device(&self) -> Option<(&str, &str)> {
        match self {
            SourceRequest::VirtualDevice { id, name, auto_switch: true }
            | SourceRequest::OutputDevice { id, name, auto_switch: true }
                if !id.is_empty() =>
            {
                Some((id, name))
            }
            _ => None,
        }
    }

    /// The source as the UI shows it (not waiting: the session says when
    /// an application is not running)
    pub fn info(&self) -> SourceInfo {
        let (kind, name) = match self {
            SourceRequest::SystemLoopback => ("loopback", String::new()),
            SourceRequest::VirtualDevice { name, .. } => ("virtual", name.clone()),
            SourceRequest::OutputDevice { name, .. } => ("output", name.clone()),
            SourceRequest::InputDevice { name, .. } => ("input", name.clone()),
            SourceRequest::Application { exe } => ("app", exe.clone()),
            SourceRequest::TestTone => ("tone", String::new()),
            SourceRequest::Received => ("bluetooth", String::new()),
            SourceRequest::PcLink => ("pc_link", String::new()),
            SourceRequest::AsioBridge => ("asio_bridge", String::new()),
        };
        SourceInfo { kind, name, waiting: false }
    }
}

impl std::fmt::Display for SourceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceRequest::SystemLoopback => f.write_str("system output"),
            SourceRequest::VirtualDevice { name, .. } => write!(f, "virtual device {}", quoted(name)),
            SourceRequest::OutputDevice { name, .. } => write!(f, "output device {}", quoted(name)),
            SourceRequest::InputDevice { name, .. } => write!(f, "recording device {}", quoted(name)),
            SourceRequest::Application { exe } => write!(f, "app {exe}"),
            SourceRequest::TestTone => f.write_str("test tone"),
            SourceRequest::Received => f.write_str("Bluetooth receive"),
            SourceRequest::PcLink => f.write_str("PC audio link"),
            SourceRequest::AsioBridge => f.write_str("ASIO Bridge"),
        }
    }
}

/// The audio source of a stream
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceInfo {
    /// "loopback", "virtual", "output", "app" (profile capture modes) or
    /// "tone"
    pub kind: &'static str,
    /// The virtual or output device's name, or the application's executable
    pub name: String,
    /// Application capture: the application is not running
    pub waiting: bool,
}
