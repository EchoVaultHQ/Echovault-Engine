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
mod stream;

#[cfg(feature = "cpal")]
pub mod cpal_sink;

use std::fmt;

pub use callback::OutputCallback;
pub use null::{NullSink, Pace};
pub use stream::{new_stream, OutputStream};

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    /// The named device does not exist (any more).
    DeviceNotFound(String),
    /// The device cannot take this format in shared mode.
    UnsupportedFormat(String),
    /// Anything else the platform API reports.
    Backend(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SinkError::DeviceNotFound(id) => write!(f, "output device not found: {id}"),
            SinkError::UnsupportedFormat(why) => write!(f, "unsupported output format: {why}"),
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
}
