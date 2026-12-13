//! Wire protocol between the EchoVault app and the engine process.
//!
//! One JSON object per line. The app writes [`Request`]s to the engine's
//! stdin; the engine writes [`Event`]s to stdout. Logs go to stderr only.
//! See `docs/PROTOCOL.md`.

use serde::{Deserialize, Serialize};

/// Bump on any breaking change. The app refuses an engine whose version differs.
pub const PROTOCOL_VERSION: u32 = 1;

/// A command from the app. `id` is echoed back on the matching `ack`/`error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Hello {
        protocol_version: u32,
    },
    Ping,
    Load {
        path: String,
    },
    Play,
    Pause,
    Stop,
    Seek {
        position_ms: u64,
    },
    /// Queue the next track for gapless hand-off; `None` clears it.
    SetNext {
        path: Option<String>,
    },
    /// Linear 0.0..=1.0. The engine applies the perceptual taper.
    SetVolume {
        volume: f32,
    },
    /// Ten graphic-EQ gains in dB, for the bands 31, 62, 125, 250, 500, 1k, 2k,
    /// 4k, 8k and 16 kHz (the app's `EQ_BANDS`). All zeros is flat and bypasses
    /// the filters. Values are clamped to ±24 dB.
    SetEq {
        gains_db: Vec<f32>,
    },
    /// Level tracks by the loudness tags they carry (`REPLAYGAIN_*`, or `R128_*`
    /// for Opus). `preamp_db` is added to a tagged track's gain (clamped to
    /// ±15); untagged tracks play unchanged. A track that states its peak is
    /// never pushed past full scale.
    #[serde(rename = "set_replaygain")]
    SetReplayGain {
        mode: ReplayGainMode,
        #[serde(default)]
        preamp_db: f32,
    },
    ListDevices,
    /// Switch output device; `None` selects the system default.
    SetDevice {
        device: Option<String>,
    },
    Shutdown,
}

/// Which ReplayGain tags `set_replaygain` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// First line the engine prints after it starts.
    Ready {
        protocol_version: u32,
        engine_version: String,
    },
    Pong,
    Ack {
        id: Option<u64>,
    },
    Error {
        id: Option<u64>,
        code: ErrorCode,
        message: String,
    },
    Position {
        position_ms: u64,
        duration_ms: u64,
    },
    TrackChanged {
        path: String,
    },
    Ended,
    Devices {
        devices: Vec<DeviceInfo>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Malformed JSON or unknown command.
    BadRequest,
    /// The app and engine disagree on `PROTOCOL_VERSION`.
    ProtocolMismatch,
    /// Recognised, but not built yet.
    NotImplemented,
    FileNotFound,
    UnsupportedFormat,
    DecodeFailed,
    DeviceFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsp_commands_have_the_wire_names_the_docs_give() {
        let eq: Request =
            serde_json::from_str(r#"{"id":1,"cmd":"set_eq","gains_db":[6,5,4,2,0,0,0,0,0,0]}"#)
                .unwrap();
        assert_eq!(
            eq.command,
            Command::SetEq {
                gains_db: vec![6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }
        );

        let rg: Request =
            serde_json::from_str(r#"{"cmd":"set_replaygain","mode":"album","preamp_db":-2.5}"#)
                .unwrap();
        assert_eq!(
            rg.command,
            Command::SetReplayGain {
                mode: ReplayGainMode::Album,
                preamp_db: -2.5
            }
        );
        // The preamp is optional.
        let rg: Request = serde_json::from_str(r#"{"cmd":"set_replaygain","mode":"off"}"#).unwrap();
        assert_eq!(
            rg.command,
            Command::SetReplayGain {
                mode: ReplayGainMode::Off,
                preamp_db: 0.0
            }
        );
        // And it serialises back to the same name.
        let json = serde_json::to_string(&rg).unwrap();
        assert!(json.contains(r#""cmd":"set_replaygain""#), "{json}");
        // An unknown mode is refused, not guessed.
        assert!(
            serde_json::from_str::<Request>(r#"{"cmd":"set_replaygain","mode":"loud"}"#).is_err()
        );
    }

    #[test]
    fn request_round_trips_with_id() {
        let req = Request {
            id: Some(7),
            command: Command::Seek { position_ms: 1500 },
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(json, r#"{"id":7,"cmd":"seek","position_ms":1500}"#);
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), req);
    }

    #[test]
    fn request_without_id_parses() {
        let req: Request = serde_json::from_str(r#"{"cmd":"ping"}"#).unwrap();
        assert_eq!(req.id, None);
        assert_eq!(req.command, Command::Ping);
    }

    #[test]
    fn set_device_accepts_null_for_the_default() {
        let req: Request = serde_json::from_str(r#"{"cmd":"set_device","device":null}"#).unwrap();
        assert_eq!(req.command, Command::SetDevice { device: None });
        let req: Request = serde_json::from_str(r#"{"cmd":"set_device","device":"x:1"}"#).unwrap();
        assert_eq!(
            req.command,
            Command::SetDevice {
                device: Some("x:1".into())
            }
        );
    }

    #[test]
    fn unknown_command_is_rejected() {
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"explode"}"#).is_err());
    }

    #[test]
    fn event_wire_format_is_stable() {
        let ev = Event::Error {
            id: Some(1),
            code: ErrorCode::NotImplemented,
            message: "later".into(),
        };
        assert_eq!(
            serde_json::to_string(&ev).unwrap(),
            r#"{"event":"error","id":1,"code":"not_implemented","message":"later"}"#
        );
    }
}
