//! Audio output for the engine.
//!
//! The player thread decodes to interleaved `f32` and pushes it into an
//! [`OutputStream`]. A lock-free ring buffer carries the samples to whatever
//! pulls them out: a device callback ([`cpal`](cpal_sink) backend) or a timer
//! thread ([`NullSink`]). The pull side never locks, allocates or logs, and
//! it is the source of truth for position: frames the device took.
//!
//! Everything in this crate that is not behind the `cpal` feature is plain,
//! platform-independent Rust, so it is tested in CI without a sound card.

mod callback;
pub mod negotiate;
mod null;
pub mod pack;
mod stream;

#[cfg(target_os = "linux")]
mod alsa_exclusive;
#[cfg(target_os = "macos")]
mod coreaudio_exclusive;
#[cfg(feature = "cpal")]
pub mod cpal_sink;
#[cfg(feature = "cpal")]
mod platform;
#[cfg(windows)]
mod wasapi_exclusive;

#[cfg(feature = "cpal")]
pub use platform::PlatformSink;

use std::fmt;

pub use callback::OutputCallback;
pub use null::{NullSink, Pace};
pub use stream::{new_stream, FailureFlag, OutputStream};

/// Interleaved f32 PCM format of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDesc {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    /// What the device accepts in exclusive mode, when the backend can probe it.
    pub capabilities: Option<DeviceCapabilities>,
}

/// How a device is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    /// Through the system mixer, at the rate it runs.
    #[default]
    Shared,
    /// The device to the engine alone, at the file's own rate and depth.
    Exclusive,
}

/// What a device accepts in exclusive mode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceCapabilities {
    pub exclusive: bool,
    /// Ascending.
    pub sample_rates: Vec<u32>,
    /// Ascending (16, 24, 32).
    pub bit_depths: Vec<u16>,
    pub max_channels: u16,
}

/// What an open stream is doing, for the `output_info` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDetail {
    pub device: Option<String>,
    pub device_name: String,
    pub mode: OutputMode,
    /// Bits per sample the device runs (32 for float).
    pub bit_depth: u16,
    pub float: bool,
    /// Why exclusive was asked for but shared was opened, if so.
    pub fallback_reason: Option<String>,
}

impl Default for StreamDetail {
    fn default() -> Self {
        StreamDetail {
            device: None,
            device_name: String::new(),
            mode: OutputMode::Shared,
            bit_depth: 32,
            float: true,
            fallback_reason: None,
        }
    }
}

/// What the player asks of [`AudioSink::open_output`].
#[derive(Debug, Clone, Copy)]
pub struct OpenRequest<'a> {
    pub format: StreamFormat,
    /// The file's bit depth, if known; exclusive mode matches it.
    pub bit_depth: Option<u16>,
    pub device: Option<&'a str>,
    pub mode: OutputMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// The named device does not exist (any more).
    DeviceNotFound(String),
    /// The device cannot take this format in shared mode.
    UnsupportedFormat(String),
    /// Exclusive access was refused: no such mode here, the device is held by
    /// another program, or it takes none of the formats on offer.
    ExclusiveUnavailable(String),
    /// Anything else the platform API reports.
    Backend(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::DeviceNotFound(id) => write!(f, "output device not found: {id}"),
            SinkError::UnsupportedFormat(why) => write!(f, "unsupported output format: {why}"),
            SinkError::ExclusiveUnavailable(why) => write!(f, "exclusive mode unavailable: {why}"),
            SinkError::Backend(why) => write!(f, "output backend error: {why}"),
        }
    }
}

impl std::error::Error for SinkError {}

/// A place audio can be sent. Implementations are created on the player
/// thread (some platform stream handles are not `Send`) and never leave it.
pub trait AudioSink {
    /// Devices that can currently be opened. The default one is flagged.
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError>;

    /// Open `device` (`None` = the system default) for `format`. The stream
    /// starts paused; call [`OutputStream::set_playing`].
    ///
    /// If the device cannot take `format` as is, the sink opens the closest
    /// format it can (see [`negotiate`]) and the returned stream's
    /// [`format`](OutputStream::format) says what it is. The caller must
    /// convert its audio to that, not to the one it asked for. It is an error
    /// only when nothing usable is on offer.
    fn open(
        &mut self,
        format: StreamFormat,
        device: Option<&str>,
    ) -> Result<OutputStream, SinkError>;

    /// [`open`](Self::open) with a mode. Backends without exclusive output
    /// keep this default, which refuses it with
    /// [`SinkError::ExclusiveUnavailable`] so the player can fall back.
    fn open_output(&mut self, request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
        match request.mode {
            OutputMode::Shared => self.open(request.format, request.device),
            OutputMode::Exclusive => Err(SinkError::ExclusiveUnavailable(
                "this output backend has no exclusive mode".into(),
            )),
        }
    }
}
