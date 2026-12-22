//! DSD in a `.dsf` container, converted to PCM.
//!
//! DSD is one bit per sample at 64 times the CD rate or more. Its quantisation
//! noise sits above the audio band, so a low-pass filter followed by keeping
//! every Nth sample gives ordinary PCM: 176.4 kHz (192 kHz for the 48 kHz
//! family) whatever the DSD rate. Gain is unity, so DSD's 0 dB reference (50%
//! modulation) comes out at -6 dBFS.
//!
//! An output frame depends only on the bytes around it, so a seek is exact.

use std::f64::consts::PI;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::decoder::{DecodeError, TrackInfo};
use crate::id3;
use crate::replaygain::Tags as ReplayGainTags;

/// "DSD " chunk, "fmt " chunk and the "data" chunk's own header.
const HEADER_BYTES: u64 = 28 + 52 + 12;

/// Bytes per channel in one block; the format allows no other size.
const BLOCK: u64 = 4096;

/// Filter length in output frames.
const TAPS_PER_FRAME: usize = 32;

const CUTOFF_HZ: f64 = 50_000.0;
const KAISER_BETA: f64 = 10.0;

/// Equal ones and zeros, fed to the filter beyond either end of the file.
const SILENCE: u8 = 0x69;

/// A tag bigger than this is not read (it holds cover art, not more text).
const MAX_TAG_BYTES: u64 = 16 << 20;

/// Output frames per [`DsfSource::read`].
const CHUNK_FRAMES: u64 = 2048;

/// `.dsf` by name, or by the "DSD " magic.
pub fn recognises(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("dsf"))
    {
        return true;
    }
    let mut magic = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"DSD "
}

/// ReplayGain from the ID3v2 tag the header points to (0 when there is none).
/// A tag that cannot be read leaves the file untagged.
fn read_replay_gain(file: &mut File, at: u64, length: u64) -> ReplayGainTags {
    let mut tag = Vec::new();
    if at >= HEADER_BYTES && at < length {
        let read = file
            .seek(SeekFrom::Start(at))
            .and_then(|_| file.take(MAX_TAG_BYTES).read_to_end(&mut tag));
        if read.is_err() {
            tag.clear();
        }
    }
    let pairs = id3::user_text(&tag);
    ReplayGainTags::from_raw(pairs.iter().map(|(k, v)| (k.as_str(), v.clone())))
}

pub struct DsfSource {
    file: File,
    info: TrackInfo,
    channels: usize,
    lsb_first: bool,
    /// DSD bytes per channel that hold audio.
    bytes: u64,
    /// DSD bytes per channel behind one output frame.
    step: u64,
    /// `table[i * 256 + b]` is what byte `b`, the `i`th of the filter window,
    /// adds to the output.
    table: Vec<f32>,
    /// Frame index of the next frame `read` will produce.
    position: u64,
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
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

impl DsfSource {
    pub fn open(path: &Path) -> Result<DsfSource, DecodeError> {
        let failed = |why: &str| DecodeError::Failed(format!("{}: {why}", path.display()));
        let unsupported =
            |why: &str| DecodeError::Unsupported(format!("{}: {why}", path.display()));

        let mut file = File::open(path)
            .map_err(|e| DecodeError::NotFound(format!("{}: {e}", path.display())))?;
        let length = file.metadata().map_err(|e| failed(&e.to_string()))?.len();
        let mut header = [0u8; HEADER_BYTES as usize];
        file.read_exact(&mut header)
            .map_err(|_| failed("too short to be a DSF file"))?;
        if &header[0..4] != b"DSD " || &header[28..32] != b"fmt " || le64(&header, 32) != 52 {
            return Err(failed("not a DSF file"));
        }
        if le32(&header, 40) != 1 || le32(&header, 44) != 0 {
            return Err(unsupported("unknown DSF version or compression"));
        }
        let channels = le32(&header, 52);
        if !(1..=6).contains(&channels) {
            return Err(unsupported("unsupported channel count"));
        }
        let dsd_rate = le32(&header, 56);
        // DSD64, 128 or 256 in either the 44.1 or the 48 kHz family.
        let (pcm_rate, multiple) = [(176_400, 44_100), (192_000, 48_000)]
            .iter()
            .find_map(|&(pcm, base)| {
                [1u32, 2, 4]
                    .into_iter()
                    .find(|m| dsd_rate == base * 64 * m)
                    .map(|m| (pcm, m))
            })
            .ok_or_else(|| unsupported("unsupported DSD rate"))?;
        let lsb_first = match le32(&header, 60) {
            1 => true,
            8 => false,
            _ => return Err(unsupported("unknown bit order")),
        };
        let samples = le64(&header, 64);
        if u64::from(le32(&header, 72)) != BLOCK {
            return Err(unsupported("unsupported block size"));
        }
        if &header[80..84] != b"data" {
            return Err(failed("no data chunk"));
        }

        // A truncated file holds fewer whole block groups than it claims.
        let present = (length - HEADER_BYTES) / (BLOCK * u64::from(channels)) * BLOCK;
        let bytes = (samples / 8).min(present);
        let replay_gain = read_replay_gain(&mut file, le64(&header, 20), length);
        // 16 DSD samples (2 bytes) per output frame at DSD64.
        let step = 2 * u64::from(multiple);

        Ok(DsfSource {
            file,
            info: TrackInfo {
                sample_rate: pcm_rate,
                channels: channels as u16,
                bit_depth: Some(24),
                total_frames: Some(bytes / step),
                replay_gain,
                converted: true,
            },
            channels: channels as usize,
            lsb_first,
            bytes,
            step,
            table: filter_table(TAPS_PER_FRAME * step as usize * 8, dsd_rate),
            position: 0,
        })
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    pub fn position_frames(&self) -> u64 {
        self.position
    }

    pub fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        self.position = frame.min(self.bytes / self.step);
        Ok(())
    }

    /// The `channel`'s bytes from `first` on (which may be negative, or run
    /// past the end), most significant bit earliest.
    fn load(&mut self, channel: usize, first: i64, out: &mut [u8]) -> Result<(), DecodeError> {
        out.fill(SILENCE);
        let mut at = first.max(0) as u64;
        let end = (first + out.len() as i64).clamp(0, self.bytes as i64) as u64;
        while at < end {
            let run = (BLOCK - at % BLOCK).min(end - at);
            let group = at / BLOCK * self.channels as u64 + channel as u64;
            let offset = HEADER_BYTES + group * BLOCK + at % BLOCK;
            let start = (at as i64 - first) as usize;
            let slice = &mut out[start..start + run as usize];
            self.file
                .seek(SeekFrom::Start(offset))
                .and_then(|_| self.file.read_exact(slice))
                .map_err(|e| DecodeError::Failed(format!("DSF read: {e}")))?;
            if self.lsb_first {
                slice.iter_mut().for_each(|b| *b = b.reverse_bits());
            }
            at += run;
        }
        Ok(())
    }

    /// Convert the next chunk and append it to `out` as interleaved `f32`.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        let frames = CHUNK_FRAMES.min(self.bytes / self.step - self.position) as usize;
        if frames == 0 {
            return Ok(None);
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
