//! DSD converted to PCM, from a `.dsf` or `.dff` file.
//!
//! DSD is one bit per sample at 64 times the CD rate or more. Its quantisation
//! noise sits above the audio band, so a low-pass filter followed by keeping
//! every Nth sample gives ordinary PCM: 176.4 kHz (192 kHz for the 48 kHz
//! family) whatever the DSD rate. Gain is unity, so DSD's 0 dB reference (50%
//! modulation) comes out at -6 dBFS.
//!
//! An output frame depends only on the bytes around it, so a seek is exact.
//! The containers are read in `dsf.rs` and `dff.rs`.

use std::f64::consts::PI;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::decoder::{DecodeError, TrackInfo};
use crate::replaygain::Tags as ReplayGainTags;
use crate::{dff, dsf, id3};

/// Filter length in output frames.
const TAPS_PER_FRAME: usize = 32;

const CUTOFF_HZ: f64 = 50_000.0;
const KAISER_BETA: f64 = 10.0;

/// Equal ones and zeros, fed to the filter beyond either end of the file.
const SILENCE: u8 = 0x69;

/// Output frames per [`DsfSource::read`].
const CHUNK_FRAMES: u64 = 2048;

/// Where a container keeps its DSD and how it lays it out.
pub(crate) struct Stream {
    pub channels: u32,
    /// DSD samples per second per channel.
    pub rate: u32,
    /// File offset of the first byte of audio.
    pub data_start: u64,
    /// Bytes of audio per channel.
    pub bytes: u64,
    pub layout: Layout,
    /// The earliest sample is each byte's least significant bit.
    pub lsb_first: bool,
    /// The ID3v2 tag, if the file has one.
    pub id3: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Layout {
    /// Each channel's bytes in turn, this many at a time.
    Blocks(u64),
    /// One byte per channel in turn.
    Interleaved,
}

/// A tag bigger than this is not read (it holds cover art, not more text).
const MAX_TAG_BYTES: u64 = 16 << 20;

/// The bytes of the tag starting at `at`, or nothing if they cannot be read.
pub(crate) fn read_tag(file: &mut File, at: u64, length: u64) -> Vec<u8> {
    let mut tag = Vec::new();
    let read = file
        .seek(SeekFrom::Start(at))
        .and_then(|_| file.take(length.min(MAX_TAG_BYTES)).read_to_end(&mut tag));
    if read.is_err() {
        tag.clear();
    }
    tag
}

/// `.dsf` or `.dff` by name, or by either magic.
pub fn recognises(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("dsf") || e.eq_ignore_ascii_case("dff"))
    {
        return true;
    }
    let mut magic = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && matches!(&magic, b"DSD " | b"FRM8")
}

pub struct DsdSource {
    file: File,
    info: TrackInfo,
    channels: usize,
    lsb_first: bool,
    data_start: u64,
    layout: Layout,
    /// DSD bytes per channel that hold audio.
    bytes: u64,
    /// DSD bytes per channel behind one PCM frame.
    step: u64,
    dsd_rate: u32,
    /// `table[i * 256 + b]` is what byte `b`, the `i`th of the filter window,
    /// adds to the output.
    table: Vec<f32>,
    /// Frame index of the next frame `read` will produce.
    position: u64,
    /// Interleaved bytes on their way to one channel.
    scratch: Vec<u8>,
}

/// Modified Bessel function of the first kind, order zero.
fn bessel_i0(x: f64) -> f64 {
    let (mut term, mut sum) = (1.0, 1.0);
    for k in 1..32 {
        term *= (x / (2.0 * f64::from(k))).powi(2);
        sum += term;
    }
    sum
}

/// A Kaiser-windowed sinc low-pass of unity gain, tabulated eight taps at a
/// time. Taps are in time order, the earliest first.
fn filter_table(taps: usize, dsd_rate: u32) -> Vec<f32> {
    let cutoff = CUTOFF_HZ / f64::from(dsd_rate);
    let middle = (taps - 1) as f64 / 2.0;
    let mut h: Vec<f64> = (0..taps)
        .map(|n| {
            let t = n as f64 - middle;
            let sinc = if t == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * PI * cutoff * t).sin() / (PI * t)
            };
            let r = t / middle;
            sinc * bessel_i0(KAISER_BETA * (1.0 - r * r).max(0.0).sqrt())
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= sum);

    let mut table = Vec::with_capacity(taps / 8 * 256);
    for group in h.as_chunks::<8>().0 {
        for byte in 0..256u32 {
            // The earliest sample is the byte's most significant bit.
            let value: f64 = group
                .iter()
                .enumerate()
                .map(|(i, &c)| if byte & (0x80 >> i) != 0 { c } else { -c })
                .sum();
            table.push(value as f32);
        }
    }
    table
}

impl DsdSource {
    pub fn open(path: &Path) -> Result<DsdSource, DecodeError> {
        let mut file = File::open(path)
            .map_err(|e| DecodeError::NotFound(format!("{}: {e}", path.display())))?;
        let length = file
            .metadata()
            .map_err(|e| DecodeError::Failed(format!("{}: {e}", path.display())))?
            .len();
        let mut magic = [0u8; 4];
        let is_dff = file.read_exact(&mut magic).is_ok() && &magic == b"FRM8";
        let stream = if is_dff {
            dff::read(&mut file, length, path)?
        } else {
            dsf::read(&mut file, length, path)?
        };

        let unsupported =
            |why: &str| DecodeError::Unsupported(format!("{}: {why}", path.display()));
        if !(1..=6).contains(&stream.channels) {
            return Err(unsupported("unsupported channel count"));
        }
        // DSD64, 128 or 256 in either the 44.1 or the 48 kHz family.
        let (pcm_rate, multiple) = [(176_400, 44_100), (192_000, 48_000)]
            .iter()
            .find_map(|&(pcm, base)| {
                [1u32, 2, 4]
                    .into_iter()
                    .find(|m| stream.rate == base * 64 * m)
                    .map(|m| (pcm, m))
            })
            .ok_or_else(|| unsupported("unsupported DSD rate"))?;
        // 16 DSD samples (2 bytes) per output frame at DSD64.
        let step = 2 * u64::from(multiple);
        let pairs = id3::user_text(&stream.id3);

        Ok(DsdSource {
            file,
            info: TrackInfo {
                sample_rate: pcm_rate,
                channels: stream.channels as u16,
                bit_depth: Some(24),
                total_frames: Some(stream.bytes / step),
                replay_gain: ReplayGainTags::from_raw(
                    pairs.iter().map(|(k, v)| (k.as_str(), v.clone())),
                ),
                converted: true,
                dop: false,
            },
            channels: stream.channels as usize,
            lsb_first: stream.lsb_first,
            data_start: stream.data_start,
            layout: stream.layout,
            bytes: stream.bytes,
            step,
            dsd_rate: stream.rate,
            table: filter_table(TAPS_PER_FRAME * step as usize * 8, stream.rate),
            position: 0,
            scratch: Vec::new(),
        })
    }

    pub fn set_dop(&mut self, on: bool) {
        if on == self.info.dop {
            return;
        }
        // Where we are, in DSD bytes, survives the change of frame size.
        let byte = self.position * self.frame_bytes();
        self.info.dop = on;
        self.info.converted = !on;
        // A DoP frame carries two bytes; a PCM frame stands for `step`.
        let rate = u64::from(self.dsd_rate) / 8 / self.frame_bytes();
        self.info.sample_rate = rate as u32;
        self.info.total_frames = Some(self.bytes / self.frame_bytes());
        self.position = byte / self.frame_bytes();
    }

    fn frame_bytes(&self) -> u64 {
        if self.info.dop {
            2
        } else {
            self.step
        }
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    pub fn position_frames(&self) -> u64 {
        self.position
    }

    pub fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        self.position = frame.min(self.bytes / self.frame_bytes());
        Ok(())
    }

    /// The `channel`'s bytes from `first` on (which may be negative, or run
    /// past the end), most significant bit earliest.
    fn load(&mut self, channel: usize, first: i64, out: &mut [u8]) -> Result<(), DecodeError> {
        out.fill(SILENCE);
        let mut at = first.max(0) as u64;
        let end = (first + out.len() as i64).clamp(0, self.bytes as i64) as u64;
        while at < end {
            let channels = self.channels as u64;
            let start = (at as i64 - first) as usize;
            let run = match self.layout {
                Layout::Blocks(block) => {
                    let run = (block - at % block).min(end - at);
                    let group = at / block * channels + channel as u64;
                    let offset = self.data_start + group * block + at % block;
                    let slice = &mut out[start..start + run as usize];
                    self.read_at(offset, slice)?;
                    run
                }
                Layout::Interleaved => {
                    let run = end - at;
                    let mut scratch = std::mem::take(&mut self.scratch);
                    scratch.resize((run * channels) as usize, 0);
                    self.read_at(self.data_start + at * channels, &mut scratch)?;
                    let mine = scratch.iter().skip(channel).step_by(self.channels);
                    for (d, &s) in out[start..].iter_mut().zip(mine) {
                        *d = s;
                    }
                    self.scratch = scratch;
                    run
                }
            };
            if self.lsb_first {
                out[start..start + run as usize]
                    .iter_mut()
                    .for_each(|b| *b = b.reverse_bits());
            }
            at += run;
        }
        Ok(())
    }

    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<(), DecodeError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.file.read_exact(out))
            .map_err(|e| DecodeError::Failed(format!("DSD read: {e}")))
    }

    /// The next `frames` DoP payloads: two DSD bytes each, untouched.
    fn read_payload(&mut self, frames: usize, out: &mut Vec<f32>) -> Result<usize, DecodeError> {
        let mut input = vec![0u8; frames * 2];
        let start = out.len();
        out.resize(start + frames * self.channels, 0.0);
        for channel in 0..self.channels {
            self.load(channel, (self.position * 2) as i64, &mut input)?;
            for (frame, pair) in input.as_chunks::<2>().0.iter().enumerate() {
                out[start + frame * self.channels + channel] = f32::from(u16::from_be_bytes(*pair));
            }
        }
        self.position += frames as u64;
        Ok(frames)
    }

    /// Convert the next chunk and append it to `out` as interleaved `f32`.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        let total = self.bytes / self.frame_bytes();
        let frames = CHUNK_FRAMES.min(total - self.position) as usize;
        if frames == 0 {
            return Ok(None);
        }
        if self.info.dop {
            return self.read_payload(frames, out).map(Some);
        }
        let window = self.table.len() / 256;
        let step = self.step as usize;
        // The filter is centred on the frame's own instant, so there is no delay.
        let first = (self.position * self.step) as i64 - window as i64 / 2;
        let mut input = vec![0u8; (frames - 1) * step + window];
        let start = out.len();
        out.resize(start + frames * self.channels, 0.0);
        for channel in 0..self.channels {
            self.load(channel, first, &mut input)?;
            for frame in 0..frames {
                let bytes = &input[frame * step..frame * step + window];
                out[start + frame * self.channels + channel] = bytes
                    .iter()
                    .zip(self.table.as_chunks::<256>().0)
                    .map(|(&b, table)| table[usize::from(b)])
                    .sum();
            }
        }
        self.position += frames as u64;
        Ok(Some(frames))
    }
}
