//! Decoder wrapper over symphonia: open a file, read its properties, decode to
//! interleaved `f32`, seek to an exact frame.

use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, RawValue, StandardTag};
use symphonia::core::units::{TimeBase, Timestamp};

use crate::dsd::{self, DsdSource};
use crate::replaygain::Tags as ReplayGainTags;
use crate::wavpack::{self, WavPackSource};
use echovault_protocol::CueRange;

/// libopus carries state from packet to packet, so after a seek it has to decode
/// some audio before the target to settle. RFC 7845 asks for at least 80 ms;
/// on the test tone that leaves 4 to 13% error, 200 ms leaves 0.1% (-60 dB), and
/// decoding 200 ms costs a couple of milliseconds.
const OPUS_PREROLL_MS: u64 = 200;

/// An AAC block overlaps the one before it, so a seek decodes two blocks
/// ahead of the target and drops them.
const AAC_PREROLL_FRAMES: u64 = 2048;

/// Symphonia's default codecs plus libopus, which symphonia does not decode.
fn codecs() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder::<symphonia_adapter_libopus::OpusDecoder>();
        registry
    })
}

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
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    pub sample_rate: u32,
    pub channels: u16,
    /// Bits per sample of the source, when the codec has one (lossless formats).
    pub bit_depth: Option<u32>,
    /// Playable frames, when the container states a length.
    pub total_frames: Option<u64>,
    /// ReplayGain / R128 loudness tags, if the file has any.
    pub replay_gain: ReplayGainTags,
    /// The samples are computed from the source (DSD), not read from it, so
    /// they can never be called bit-perfect.
    pub converted: bool,
    /// The samples are DSD payloads for DoP (see [`Decoder::set_dop`]).
    pub dop: bool,
}

impl TrackInfo {
    pub fn duration_ms(&self) -> Option<u64> {
        self.total_frames
            .map(|f| f * 1000 / u64::from(self.sample_rate))
    }
}

/// One open file. WavPack and DSD have their own decoders (symphonia has
/// neither); everything else goes through symphonia.
pub struct Decoder {
    inner: Inner,
    window: Option<Window>,
}

/// The part of a file that plays as the whole track (CUE).
struct Window {
    range: CueRange,
    /// The range in frames of the current format.
    start: u64,
    end: Option<u64>,
    info: TrackInfo,
}

enum Inner {
    Symphonia(Box<SymphoniaDecoder>),
    WavPack(Box<WavPackSource>),
    Dsd(Box<DsdSource>),
}

struct SymphoniaDecoder {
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
    /// Opus only: the encoder's pre-skip in frames. Container timestamps count
    /// from the start of the pre-skip, so playable frame `n` sits at `n + delay`.
    /// Zero for every other codec.
    opus_delay: u64,
    /// Frames at the start of the decoded stream that are encoder priming and
    /// must be dropped (AAC in MP4, from the file's gapless data). Frame
    /// counters inside the decoder are raw, so playable frame `n` is raw
    /// frame `n + lead_trim`; everything the caller sees is playable frames.
    lead_trim: u64,
    /// Raw frame at which the playable audio ends, when the file says so.
    end_raw: Option<u64>,
    /// Frames to decode before a seek target so overlapping transforms (AAC)
    /// have their previous block. Zero for codecs that do not need it.
    preroll: u64,
    /// A packet has been decoded. libopus drops the pre-skip from whichever
    /// packet it decodes first, so a seek must not be the first thing it sees.
    primed: bool,
}

/// Symphonia does not report ALAC's bit depth, but the codec's config block
/// (Apple's `ALACSpecificConfig`: frame length u32, compatible version u8, then
/// the bit depth u8) has it.
fn alac_bit_depth(params: &symphonia::core::codecs::audio::AudioCodecParameters) -> Option<u32> {
    if params.codec != CODEC_ID_ALAC {
        return None;
    }
    params
        .extra_data
        .as_deref()
        .and_then(|d| d.get(5))
        .map(|&b| u32::from(b))
        .filter(|b| matches!(b, 16 | 20 | 24 | 32))
}

/// Every ReplayGain tag in the file, from whichever tagging format holds it
/// and whichever metadata revision (a file can carry several).
fn read_replay_gain(format: &mut dyn FormatReader) -> ReplayGainTags {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut metadata = format.metadata();
    loop {
        if let Some(revision) = metadata.current() {
            let per_track = revision
                .per_track
                .iter()
                .flat_map(|t| t.metadata.tags.iter());
            for tag in revision.media.tags.iter().chain(per_track) {
                let value = match &tag.raw.value {
                    RawValue::String(s) => s.to_string(),
                    RawValue::StringList(l) => l.first().cloned().unwrap_or_default(),
                    RawValue::SignedInt(i) => i.to_string(),
                    RawValue::UnsignedInt(u) => u.to_string(),
                    RawValue::Float(f) => f.to_string(),
                    RawValue::Binary(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => continue,
                };
                // ID3 reports every user frame as "TXXX" and keeps the name
                // inside; symphonia's standard tag has already read it.
                let key = match &tag.std {
                    Some(StandardTag::ReplayGainTrackGain(_)) => "replaygain_track_gain".into(),
                    Some(StandardTag::ReplayGainTrackPeak(_)) => "replaygain_track_peak".into(),
                    Some(StandardTag::ReplayGainAlbumGain(_)) => "replaygain_album_gain".into(),
                    Some(StandardTag::ReplayGainAlbumPeak(_)) => "replaygain_album_peak".into(),
                    _ => tag.raw.key.clone(),
                };
                pairs.push((key, value));
            }
        }
        // Older revisions first, so a newer value for the same tag wins.
        if metadata.pop().is_none() {
            break;
        }
    }
    ReplayGainTags::from_raw(pairs.iter().map(|(k, v)| (k.as_str(), v.clone())))
}

fn map_error(err: SymError) -> DecodeError {
    match err {
        SymError::Unsupported(m) => DecodeError::Unsupported(m.to_string()),
        other => DecodeError::Failed(other.to_string()),
    }
}

impl Decoder {
    pub fn open(path: &Path) -> Result<Decoder, DecodeError> {
        let inner = if wavpack::recognises(path) {
            Inner::WavPack(Box::new(WavPackSource::open(path)?))
        } else if dsd::recognises(path) {
            Inner::Dsd(Box::new(DsdSource::open(path)?))
        } else {
            Inner::Symphonia(Box::new(SymphoniaDecoder::open(path)?))
        };
        Ok(Decoder {
            inner,
            window: None,
        })
    }

    pub fn info(&self) -> &TrackInfo {
        if let Some(window) = &self.window {
            return &window.info;
        }
        match &self.inner {
            Inner::Symphonia(d) => d.info(),
            Inner::WavPack(d) => d.info(),
            Inner::Dsd(d) => d.info(),
        }
    }

    /// Switch a DSD file between conversion to PCM and raw DoP payloads,
    /// keeping the position in time. False (and no change) for other files.
    pub fn set_dop(&mut self, on: bool) -> bool {
        let Inner::Dsd(d) = &mut self.inner else {
            return false;
        };
        d.set_dop(on);
        // The frames changed size, so the range has to be worked out again.
        if let Some(window) = self.window.take() {
            let position = d.position_frames();
            // It fitted before, and the file is as long in time as it was.
            let _ = self.set_range(window.range);
            let _ = self.seek_inner(position);
        }
        true
    }

    /// From now on the track is only `range` of the file: its length, its
    /// positions and its end. Errors if the range is empty or starts past the
    /// end.
    pub fn set_range(&mut self, range: CueRange) -> Result<(), DecodeError> {
        self.window = None;
        let info = self.info().clone();
        let rate = u64::from(info.sample_rate);
        let frame = |cue: u64| cue.saturating_mul(rate) / 75;
        let total = info.total_frames;
        let start = frame(range.start);
        let end = range
            .end
            .map(frame)
            .map(|end| total.map_or(end, |total| end.min(total)))
            .or(total);
        if end.is_some_and(|end| start >= end) {
            return Err(DecodeError::Failed(
                "the CUE range is empty or past the end of the file".into(),
            ));
        }
        self.seek_inner(start)?;
        self.window = Some(Window {
            range,
            start,
            end,
            info: TrackInfo {
                total_frames: end.map(|end| end - start),
                ..info
            },
        });
        Ok(())
    }

    /// Index of the next frame [`read`](Self::read) will produce.
    pub fn position_frames(&self) -> u64 {
        let start = self.window.as_ref().map_or(0, |w| w.start);
        self.inner_position().saturating_sub(start)
    }

    fn inner_position(&self) -> u64 {
        match &self.inner {
            Inner::Symphonia(d) => d.position_frames(),
            Inner::WavPack(d) => d.position_frames(),
            Inner::Dsd(d) => d.position_frames(),
        }
    }

    /// Seek so the next frame read is exactly `frame` (or the end of the file).
    pub fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        let frame = match &self.window {
            Some(w) => {
                let at = w.start.saturating_add(frame);
                w.end.map_or(at, |end| at.min(end))
            }
            None => frame,
        };
        self.seek_inner(frame)
    }

    fn seek_inner(&mut self, frame: u64) -> Result<(), DecodeError> {
        match &mut self.inner {
            Inner::Symphonia(d) => d.seek_frames(frame),
            Inner::WavPack(d) => d.seek_frames(frame),
            Inner::Dsd(d) => d.seek_frames(frame),
        }
    }

    /// Decode the next packet and append it to `out` as interleaved `f32`.
    /// Returns the number of frames appended, or `None` at the end of the file.
    /// A packet that fails to decode is skipped, like most players do.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        let Some((end, channels)) = self
            .window
            .as_ref()
            .and_then(|w| Some((w.end?, usize::from(w.info.channels))))
        else {
            return self.read_inner(out);
        };
        let left = end.saturating_sub(self.inner_position());
        if left == 0 {
            return Ok(None);
        }
        let before = out.len();
        let Some(frames) = self.read_inner(out)? else {
            return Ok(None);
        };
        let kept = (frames as u64).min(left) as usize;
        out.truncate(before + kept * channels);
        Ok(Some(kept))
    }

    fn read_inner(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        match &mut self.inner {
            Inner::Symphonia(d) => d.read(out),
            Inner::WavPack(d) => d.read(out),
            Inner::Dsd(d) => d.read(out),
        }
    }
}

impl SymphoniaDecoder {
    fn open(path: &Path) -> Result<SymphoniaDecoder, DecodeError> {
        let file = File::open(path)
            .map_err(|e| DecodeError::NotFound(format!("{}: {e}", path.display())))?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let mut format = symphonia::default::get_probe()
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

        let replay_gain = read_replay_gain(format.as_mut());

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| DecodeError::Unsupported("no audio track".into()))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| DecodeError::Unsupported("no audio codec parameters".into()))?;

        let decoder = codecs()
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
        let opus_delay = if params.codec == CODEC_ID_OPUS {
            u64::from(track.delay.unwrap_or(0))
        } else {
            0
        };
        let total_frames = track.num_frames.or_else(|| {
            let dur = track.duration?;
            let secs = time_base?.calc_duration(dur)?;
            Some((secs.as_nanos() as u128 * u128::from(sample_rate) / 1_000_000_000) as u64)
        });
        // Symphonia's Opus length still includes the pre-skip.
        let total_frames = total_frames.map(|t| t.saturating_sub(opus_delay));

        // AAC in MP4: the encoder's priming and padding are in the stream, and
        // only the file's own gapless data says where the audio really is.
        let (mut lead_trim, mut end_raw, mut total_frames) = (0, None, total_frames);
        if params.codec == CODEC_ID_AAC || params.codec == CODEC_ID_ALAC {
            if let Some(g) = crate::mp4_gapless::read(path, sample_rate) {
                lead_trim = g.delay;
                end_raw = Some(g.delay + g.length);
                total_frames = Some(g.length);
            }
        }
        let preroll = if params.codec == CODEC_ID_AAC {
            AAC_PREROLL_FRAMES
        } else {
            0
        };

        let info = TrackInfo {
            sample_rate,
            channels,
            bit_depth: params.bits_per_sample.or_else(|| alac_bit_depth(params)),
            total_frames,
            replay_gain,
            converted: false,
            dop: false,
        };
        let track_id = track.id;
        let start_ts = track.start_ts;

        Ok(SymphoniaDecoder {
            path: path.to_path_buf(),
            format,
            decoder,
            track_id,
            time_base,
            start_ts,
            info,
            frame_pos: 0,
            skip_until: lead_trim,
            at_end: false,
            read_to_end: false,
            lead_trim,
            end_raw,
            preroll,
            opus_delay,
            primed: false,
        })
    }

    fn info(&self) -> &TrackInfo {
        &self.info
    }

    /// Index of the next frame [`read`](Self::read) will produce.
    fn position_frames(&self) -> u64 {
        let raw = self.frame_pos.max(self.skip_until);
        // The last packet's padding is decoded but never played.
        let raw = self.end_raw.map_or(raw, |end| raw.min(end));
        raw.saturating_sub(self.lead_trim)
    }

    /// Seek so the next frame read is exactly `frame` (or the end of the file).
    fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        if self.read_to_end {
            *self = SymphoniaDecoder::open(&self.path)?;
        }
        let rate = u64::from(self.info.sample_rate);
        let target = match self.info.total_frames {
            Some(total) => frame.min(total),
            None => frame,
        };
        if self.info.total_frames.is_some_and(|total| target >= total) {
            self.at_end = true;
            self.frame_pos = target + self.lead_trim;
            self.skip_until = target + self.lead_trim;
            return Ok(());
        }
        self.at_end = false;
        let raw_target = target + self.lead_trim;

        // Opus: aim `OPUS_PREROLL_MS` early so libopus has settled by `target`.
        // Near the start there is nothing to seek to, and a fresh decoder is the
        // only one that trims the pre-skip correctly, so start over instead.
        let mut ts_frames = raw_target.saturating_sub(self.preroll);
        if self.opus_delay > 0 {
            let preroll = rate * OPUS_PREROLL_MS / 1000;
            if target <= preroll {
                *self = SymphoniaDecoder::open(&self.path)?;
                self.skip_until = target;
                return Ok(());
            }
            if !self.primed {
                self.prime()?;
            }
            ts_frames = target - preroll + self.opus_delay;
        }
        let nanos = u128::from(ts_frames) * 1_000_000_000 / u128::from(rate);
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
                self.frame_pos = raw_target;
                self.skip_until = raw_target;
                return Ok(());
            }
            Err(e) => return Err(map_error(e)),
        };
        self.decoder.reset();

        let landed = self.ts_to_frames(seeked.actual_ts);
        if landed < self.opus_delay {
            // Landed inside the pre-skip, which only a fresh decoder trims.
            *self = SymphoniaDecoder::open(&self.path)?;
            self.skip_until = target;
            return Ok(());
        }
        self.frame_pos = landed.saturating_sub(self.opus_delay);
        self.skip_until = raw_target;
        Ok(())
    }

    /// Decode one packet and throw it away, so the codec's first-packet
    /// handling (Opus pre-skip) does not land on a packet after a seek.
    fn prime(&mut self) -> Result<(), DecodeError> {
        while let Some(packet) = self.format.next_packet().map_err(map_error)? {
            if packet.track_id == self.track_id {
                let _ = self.decoder.decode(&packet);
                break;
            }
        }
        self.primed = true;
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
    fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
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
            self.primed = true;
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
            let first_kept = self.frame_pos + drop as u64;
            self.frame_pos += frames as u64;

            let mut kept = frames - drop;
            // Stop at the end of the playable audio, dropping encoder padding.
            if let Some(end) = self.end_raw {
                let allowed = end.saturating_sub(first_kept).min(kept as u64) as usize;
                if allowed < kept {
                    out.truncate(start + allowed * channels);
                    kept = allowed;
                    self.at_end = true;
                }
            }
            if kept == 0 {
                if self.at_end {
                    return Ok(None);
                }
                continue;
            }
            return Ok(Some(kept));
        }
    }
}
