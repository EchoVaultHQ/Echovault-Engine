//! Decoder wrapper over symphonia: open a file, read its properties, decode to
//! interleaved `f32`, seek to an exact frame.

use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{TimeBase, Timestamp};

#[derive(Debug)]
pub enum DecodeError {
    /// The file does not exist or cannot be opened.
    NotFound(String),
    /// No decoder for this container or codec.
    Unsupported(String),
    /// The file is corrupt or decoding failed.
    Failed(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::NotFound(m) | DecodeError::Unsupported(m) | DecodeError::Failed(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// What the file says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub sample_rate: u32,
    pub channels: u16,
    /// Bits per sample of the source, when the codec has one (lossless formats).
    pub bit_depth: Option<u32>,
    /// Playable frames, when the container states a length.
    pub total_frames: Option<u64>,
}

impl TrackInfo {
    pub fn duration_ms(&self) -> Option<u64> {
        self.total_frames
            .map(|f| f * 1000 / u64::from(self.sample_rate))
    }
}

pub struct Decoder {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    start_ts: Timestamp,
    info: TrackInfo,
    /// Frame index of the next frame `read` will produce.
    frame_pos: u64,
    /// After a seek, frames before this index are decoded and dropped.
    skip_until: u64,
    /// Set by a seek to (or past) the end of the file: nothing left to read.
    at_end: bool,
    /// The reader has returned its last packet. Symphonia's readers do not
    /// all recover from a seek after that (the FLAC reader yields one packet
    /// and stops), so `seek_frames` reopens the file instead.
    read_to_end: bool,
}

fn map_error(err: SymError) -> DecodeError {
    match err {
        SymError::Unsupported(m) => DecodeError::Unsupported(m.to_string()),
        other => DecodeError::Failed(other.to_string()),
    }
}

impl Decoder {
    pub fn open(path: &Path) -> Result<Decoder, DecodeError> {
        let file = File::open(path)
            .map_err(|e| DecodeError::NotFound(format!("{}: {e}", path.display())))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| match e {
                SymError::Unsupported(_) => {
                    DecodeError::Unsupported(format!("{}: unrecognised format", path.display()))
                }
                other => map_error(other),
            })?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| DecodeError::Unsupported("no audio track".into()))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| DecodeError::Unsupported("no audio codec parameters".into()))?;

        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(|e| match e {
                SymError::Unsupported(m) => DecodeError::Unsupported(m.to_string()),
                other => map_error(other),
            })?;

        let sample_rate = params
            .sample_rate
            .ok_or_else(|| DecodeError::Failed("unknown sample rate".into()))?;
        let channels = params
            .channels
            .as_ref()
            .map(|c| c.count() as u16)
            .filter(|c| *c > 0)
            .ok_or_else(|| DecodeError::Failed("unknown channel layout".into()))?;

        let time_base = track.time_base;
        let total_frames = track.num_frames.or_else(|| {
            let dur = track.duration?;
            let secs = time_base?.calc_duration(dur)?;
            Some((secs.as_nanos() as u128 * u128::from(sample_rate) / 1_000_000_000) as u64)
        });

        let info = TrackInfo {
            sample_rate,
            channels,
            bit_depth: params.bits_per_sample,
            total_frames,
        };
        let track_id = track.id;
        let start_ts = track.start_ts;

        Ok(Decoder {
            path: path.to_path_buf(),
            format,
            decoder,
            track_id,
            time_base,
            start_ts,
            info,
            frame_pos: 0,
            skip_until: 0,
            at_end: false,
            read_to_end: false,
        })
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    /// Index of the next frame [`read`](Self::read) will produce.
    pub fn position_frames(&self) -> u64 {
        self.frame_pos.max(self.skip_until)
    }

    /// Seek so the next frame read is exactly `frame` (or the end of the file).
    pub fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        if self.read_to_end {
            *self = Decoder::open(&self.path)?;
        }
        let rate = u64::from(self.info.sample_rate);
        let target = match self.info.total_frames {
            Some(total) => frame.min(total),
            None => frame,
        };
        if self.info.total_frames.is_some_and(|total| target >= total) {
            self.at_end = true;
            self.frame_pos = target;
            self.skip_until = target;
            return Ok(());
        }
        self.at_end = false;
        let nanos = u128::from(target) * 1_000_000_000 / u128::from(rate);
        let time = symphonia::core::units::Time::try_from_nanos_u128(nanos)
            .ok_or_else(|| DecodeError::Failed("seek position out of range".into()))?;

        let seeked = match self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(self.track_id),
            },
        ) {
            Ok(s) => s,
            // The container's own idea of the length can be shorter than ours.
            Err(SymError::SeekError(SeekErrorKind::OutOfRange)) => {
                self.at_end = true;
                self.frame_pos = target;
                self.skip_until = target;
                return Ok(());
            }
            Err(e) => return Err(map_error(e)),
        };
        self.decoder.reset();

        self.frame_pos = self.ts_to_frames(seeked.actual_ts);
        self.skip_until = target;
        Ok(())
    }

    fn ts_to_frames(&self, ts: Timestamp) -> u64 {
        let rel = ts.get().saturating_sub(self.start_ts.get()).max(0);
        match self
            .time_base
            .and_then(|tb| tb.calc_time(Timestamp::new(rel)))
        {
            // Round: 4096 / 44100 s in whole nanoseconds is a hair under 4096 frames.
            Some(t) => {
                ((t.as_nanos().max(0) as u128 * u128::from(self.info.sample_rate) + 500_000_000)
                    / 1_000_000_000) as u64
            }
            // No timebase: timestamps are frames.
            None => rel as u64,
        }
    }

    /// Decode the next packet and append it to `out` as interleaved `f32`.
    /// Returns the number of frames appended, or `None` at the end of the file.
    /// A packet that fails to decode is skipped, like most players do.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        if self.at_end {
            return Ok(None);
        }
        let channels = usize::from(self.info.channels);
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => {
                    self.read_to_end = true;
                    return Ok(None);
                }
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.read_to_end = true;
                    return Ok(None);
                }
                Err(e) => return Err(map_error(e)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let buf = match self.decoder.decode(&packet) {
                Ok(b) => b,
                Err(SymError::DecodeError(_)) => continue,
                Err(e) => return Err(map_error(e)),
            };

            let frames = buf.frames();
            if frames == 0 {
                continue;
            }
            let samples = buf.samples_interleaved();
            let start = out.len();
            out.resize(start + samples, 0.0);
            buf.copy_to_slice_interleaved(&mut out[start..]);

            // Drop frames before the requested seek position.
            let drop = self
                .skip_until
                .saturating_sub(self.frame_pos)
                .min(frames as u64) as usize;
            if drop > 0 {
                out.drain(start..start + drop * channels);
            }
            self.frame_pos += frames as u64;

            let kept = frames - drop;
            if kept == 0 {
                continue;
            }
            return Ok(Some(kept));
        }
    }
}
