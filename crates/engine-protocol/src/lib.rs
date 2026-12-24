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
        /// Loudness values from the app's own database (see `scan`). Any field
        /// given here replaces the file's tag of the same name, so an untagged
        /// file can still be levelled without the app rewriting the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_gain: Option<ReplayGainValues>,
        /// Play only this range of the file, as one track of a CUE sheet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue: Option<CueRange>,
    },
    /// Parse a CUE sheet; answered by `cue_sheet`.
    ReadCue {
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
        /// Same as on `load`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_gain: Option<ReplayGainValues>,
        /// Same as on `load`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue: Option<CueRange>,
    },
    /// Measure the loudness of files (EBU R128 / ITU-R BS.1770) without
    /// playing them. One `scanned` event per file, in order, then one
    /// `scan_done` with the loudness of the files taken as an album. Scans
    /// queue behind each other and run on their own thread, so playback is
    /// not interrupted.
    Scan {
        paths: Vec<String>,
    },
    /// Walk folders at any depth and report every audio file, with its hash and
    /// tags unless `known` says it has not changed. `library_total`, then
    /// `library_dir` / `library_error`, then `library_file` in path order, then
    /// `library_done`. Runs on its own thread.
    LibraryScan {
        roots: Vec<String>,
        /// With the dot, any case (`.flac`).
        extensions: Vec<String>,
        cover_dir: String,
        #[serde(default)]
        known: Vec<KnownFile>,
    },
    /// Decode a file without playing it: waveform overview, DR score and FLAC
    /// integrity, answered by one `analysis` event. Queues with `scan`.
    Analyze {
        path: String,
        /// How many waveform points (default 1000, at most 4000).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        points: Option<u32>,
    },
    /// Send `spectrum` events while playing, with this many bands (at most
    /// 64); 0 stops them.
    SetSpectrum {
        bands: u32,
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
    /// Switch output device; `None` selects the system default. The output
    /// mode is kept.
    SetDevice {
        device: Option<String>,
    },
    /// Choose the device and how it is opened. `exclusive` takes the device
    /// for the engine alone, at the file's own rate and bit depth where the
    /// device allows it; `shared` goes through the system mixer. If exclusive
    /// cannot be had, the engine plays in shared mode and `output_info` says why.
    SetOutput {
        /// `None` selects the system default, as in `set_device`.
        #[serde(default)]
        device: Option<String>,
        mode: OutputMode,
        /// Play the decoded samples untouched: no volume, equaliser or
        /// ReplayGain. Takes effect only when `output_info.bit_perfect` says
        /// so (exclusive, no conversion, device at least as deep as the file).
        /// Default false.
        #[serde(default)]
        bit_perfect: bool,
        /// Send DSD files to the DAC as DSD over PCM instead of converting
        /// them. Needs exclusive mode and a DAC that understands DoP; check
        /// `output_info.dop`. Default false.
        #[serde(default)]
        dop: bool,
    },
    Shutdown,
}

/// How the output device is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    #[default]
    Shared,
    Exclusive,
}

/// ReplayGain values, in the units the tags use: gains in dB, peaks linear.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ReplayGainValues {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_gain_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_peak: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_gain_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_peak: Option<f32>,
}

/// What a `scan` found for one file.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Loudness {
    /// Gated integrated loudness, LUFS.
    pub integrated_lufs: f64,
    /// Loudness range, LU.
    pub loudness_range_lu: f64,
    /// Highest sample, linear (1.0 is full scale).
    pub sample_peak: f64,
    /// Highest inter-sample (oversampled) peak, linear. Use this as the peak.
    pub true_peak: f64,
    /// The ReplayGain track gain: -18 LUFS minus the loudness.
    pub replaygain_gain_db: f64,
    pub duration_ms: u64,
}

/// The files of one `scan`, measured as a single album.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlbumLoudness {
    pub integrated_lufs: f64,
    pub replaygain_gain_db: f64,
    /// The highest true peak of the files.
    pub peak: f64,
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
    /// What the output is actually doing. Sent after every (re)open of the
    /// device: a load that needs another rate, `set_device`, `set_output`.
    OutputInfo(OutputInfo),
    /// One file of a `scan`: `loudness` on success, otherwise `error` says why
    /// (not found, unsupported, silent, shorter than 0.4 s...).
    CueSheet {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        sheet: CueSheet,
    },
    Analysis {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        path: String,
        /// Peak levels (0 to 1) along the file; empty on error.
        waveform: Vec<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dr: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integrity: Option<Integrity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Levels of the audio being played, in dB (0 is a full-scale sine),
    /// lowest band first. About 30 a second.
    Spectrum {
        bands: Vec<f32>,
    },
    Scanned {
        id: Option<u64>,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loudness: Option<Loudness>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The last event of a `scan`. `album` is the loudness of the files that
    /// measured, taken together; absent when none did.
    ScanDone {
        id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        album: Option<AlbumLoudness>,
    },
    /// How many `library_file` events will follow.
    LibraryTotal {
        id: Option<u64>,
        total: u64,
    },
    LibraryDir {
        id: Option<u64>,
        path: String,
    },
    LibraryFile {
        id: Option<u64>,
        path: String,
        dir: String,
        size: u64,
        mtime_ms: i64,
        unchanged: bool,
        /// Lowercase hex SHA-256 of the whole file; absent when unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        /// `null` when unchanged or the tags or duration cannot be read.
        #[serde(default)]
        tags: Option<LibraryTags>,
    },
    /// A folder or file that could not be read; the scan carries on.
    LibraryError {
        id: Option<u64>,
        path: String,
        message: String,
    },
    LibraryDone {
        id: Option<u64>,
    },
}

/// A file the app already has. `size: None` means "process again";
/// `mtime_ms: None` matches any time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownFile {
    pub path: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub mtime_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// Seconds.
    pub duration: f64,
    /// 0 when the format has none.
    pub bit_depth: u32,
    pub sample_rate: u32,
    pub bitrate: u64,
    /// Path of the written cover image.
    pub cover: Option<String>,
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
    /// What the device can do, when the engine could find out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<DeviceCapabilities>,
}

/// What a device accepts in exclusive mode. Shared mode takes whatever the
/// system mixer runs, so it is not listed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    /// The device can be opened exclusively at all.
    pub exclusive: bool,
    /// Sample rates it accepts exclusively, ascending.
    pub sample_rates: Vec<u32>,
    /// Bit depths it accepts exclusively (16, 24, 32), ascending.
    pub bit_depths: Vec<u16>,
    pub max_channels: u16,
}

/// Part of a file, in CD frames (1/75 s, the unit CUE sheets use). `end` left
/// out means the end of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CueRange {
    pub start: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
}

/// One track of a CUE sheet. `file`, `start` and `end` are what to give to
/// `load`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CueTrack {
    pub number: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    pub file: String,
    pub start: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain: Option<ReplayGainValues>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CueSheet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    pub tracks: Vec<CueTrack>,
}

/// Whether a file's audio still matches the checksum stored in it (FLAC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Integrity {
    Ok,
    Corrupt,
    NoChecksum,
    /// Not a format with a checksum.
    Unsupported,
}

/// The state of the open output stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// Absent for the system default device that the backend cannot name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub device_name: String,
    pub mode: OutputMode,
    pub sample_rate: u32,
    /// Bits per sample the device runs (32 for float).
    pub bit_depth: u16,
    pub float: bool,
    pub channels: u16,
    /// True when the file was converted to reach this format (resampled or
    /// remixed). False means the samples go out as decoded.
    pub converting: bool,
    /// True when the samples reach the device exactly as decoded: volume,
    /// equaliser and ReplayGain are bypassed for this stream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bit_perfect: bool,
    /// True when the stream carries DSD over PCM.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dop: bool,
    /// Set when `exclusive` was asked for and the engine fell back to shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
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
    fn library_scan_request_round_trips() {
        let json = r#"{"id":1,"cmd":"library_scan","roots":["/m"],"extensions":[".flac"],"cover_dir":"/c","known":[{"path":"/m/a.flac","size":null,"mtime_ms":5}]}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        assert_eq!(
            req.command,
            Command::LibraryScan {
                roots: vec!["/m".into()],
                extensions: vec![".flac".into()],
                cover_dir: "/c".into(),
                known: vec![KnownFile {
                    path: "/m/a.flac".into(),
                    size: None,
                    mtime_ms: Some(5)
                }],
            }
        );
        assert_eq!(serde_json::to_string(&req).unwrap(), json);
    }

    #[test]
    fn scan_and_supplied_gain_have_the_wire_forms_the_docs_give() {
        let scan: Request =
            serde_json::from_str(r#"{"id":4,"cmd":"scan","paths":["a.flac","b.flac"]}"#).unwrap();
        assert_eq!(
            scan.command,
            Command::Scan {
                paths: vec!["a.flac".into(), "b.flac".into()]
            }
        );

        // `load` without gain values is the old form and still parses.
        let load: Request = serde_json::from_str(r#"{"cmd":"load","path":"a.flac"}"#).unwrap();
        assert_eq!(
            load.command,
            Command::Load {
                path: "a.flac".into(),
                replay_gain: None,
                cue: None,
            }
        );
        let load: Request = serde_json::from_str(
            r#"{"cmd":"load","path":"a.flac","replay_gain":{"track_gain_db":-4.5,"track_peak":0.9}}"#,
        )
        .unwrap();
        assert_eq!(
            load.command,
            Command::Load {
                path: "a.flac".into(),
                replay_gain: Some(ReplayGainValues {
                    track_gain_db: Some(-4.5),
                    track_peak: Some(0.9),
                    ..Default::default()
                }),
                cue: None,
            }
        );
        // And the old form serialises without the new field.
        let json = serde_json::to_string(&Command::Load {
            path: "a.flac".into(),
            replay_gain: None,
            cue: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"cmd":"load","path":"a.flac"}"#);

        let scanned = Event::Scanned {
            id: Some(4),
            path: "a.flac".into(),
            loudness: Some(Loudness {
                integrated_lufs: -9.5,
                loudness_range_lu: 5.0,
                sample_peak: 0.99,
                true_peak: 1.01,
                replaygain_gain_db: -8.5,
                duration_ms: 1000,
            }),
            error: None,
        };
        let json = serde_json::to_string(&scanned).unwrap();
        assert!(
            json.starts_with(
                r#"{"event":"scanned","id":4,"path":"a.flac","loudness":{"integrated_lufs":-9.5"#
            ),
            "{json}"
        );
        assert!(!json.contains("error"), "{json}");
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), scanned);
        let failed = Event::Scanned {
            id: None,
            path: "x".into(),
            loudness: None,
            error: Some("no".into()),
        };
        assert_eq!(
            serde_json::to_string(&failed).unwrap(),
            r#"{"event":"scanned","id":null,"path":"x","error":"no"}"#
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
    fn output_commands_and_info_have_the_wire_forms_the_docs_give() {
        let req: Request = serde_json::from_str(
            r#"{"id":2,"cmd":"set_output","device":"d:1","mode":"exclusive"}"#,
        )
        .unwrap();
        assert_eq!(
            req.command,
            Command::SetOutput {
                device: Some("d:1".into()),
                mode: OutputMode::Exclusive,
                bit_perfect: false,
                dop: false,
            }
        );
        // The device may be left out for the default.
        let req: Request = serde_json::from_str(r#"{"cmd":"set_output","mode":"shared"}"#).unwrap();
        assert_eq!(
            req.command,
            Command::SetOutput {
                device: None,
                mode: OutputMode::Shared,
                bit_perfect: false,
                dop: false,
            }
        );
        let req: Request =
            serde_json::from_str(r#"{"cmd":"set_output","mode":"exclusive","bit_perfect":true}"#)
                .unwrap();
        assert!(matches!(
            req.command,
            Command::SetOutput {
                bit_perfect: true,
                dop: false,
                ..
            }
        ));
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"set_output","mode":"loud"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"set_output"}"#).is_err());

        let info = Event::OutputInfo(OutputInfo {
            device: Some("d:1".into()),
            device_name: "DAC".into(),
            mode: OutputMode::Exclusive,
            sample_rate: 96_000,
            bit_depth: 24,
            float: false,
            channels: 2,
            converting: false,
            bit_perfect: false,
            dop: false,
            fallback_reason: None,
        });
        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(
            json,
            r#"{"event":"output_info","device":"d:1","device_name":"DAC","mode":"exclusive","sample_rate":96000,"bit_depth":24,"float":false,"channels":2,"converting":false}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), info);

        // A device without capabilities serialises as before (additive change).
        let dev = DeviceInfo {
            id: "a".into(),
            name: "A".into(),
            is_default: true,
            capabilities: None,
        };
        assert_eq!(
            serde_json::to_string(&dev).unwrap(),
            r#"{"id":"a","name":"A","is_default":true}"#
        );
        let old: DeviceInfo =
            serde_json::from_str(r#"{"id":"a","name":"A","is_default":true}"#).unwrap();
        assert_eq!(old, dev);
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
