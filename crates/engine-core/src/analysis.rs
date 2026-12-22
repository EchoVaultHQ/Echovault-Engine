//! Looking at a whole file without playing it: a waveform overview, the DR
//! score, and for FLAC whether the audio still matches its checksum.
//!
//! DR follows the DR14 method: in 3 s blocks, per channel, the second highest
//! block peak over the RMS of the loudest fifth of the blocks (RMS taken with
//! the sine convention), averaged over the channels.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use echovault_protocol::Integrity;
use md5::{Digest, Md5};

use crate::decoder::{DecodeError, Decoder};

pub const DEFAULT_POINTS: usize = 1000;
pub const MAX_POINTS: usize = 4000;

#[derive(Debug, PartialEq)]
pub struct Report {
    /// The highest sample (either sign, any channel) of each slice of the
    /// file, at most as many slices as asked for.
    pub waveform: Vec<f32>,
    /// `None` for a file shorter than two blocks, or silent.
    pub dr: Option<f64>,
    pub integrity: Integrity,
}

/// The MD5 of the PCM that a FLAC's STREAMINFO carries, all zero when the
/// encoder stored none. `None` for a file that is not plain FLAC.
fn flac_checksum(path: &Path) -> Option<[u8; 16]> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 10];
    file.read_exact(&mut head).ok()?;
    // Some taggers put an ID3v2 tag in front.
    let start = if &head[..3] == b"ID3" {
        10 + head[6..10]
            .iter()
            .fold(0u64, |n, &b| (n << 7) | u64::from(b & 0x7F))
    } else {
        0
    };
    let mut info = [0u8; 4 + 4 + 34];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut info).ok()?;
    if &info[..4] != b"fLaC" || info[4] & 0x7F != 0 {
        return None;
    }
    info[4 + 4 + 18..].try_into().ok()
}

/// Running DR figures for one channel.
#[derive(Default, Clone)]
struct Channel {
    sum: f64,
    peak: f32,
    /// (mean square, peak) of each finished block.
    blocks: Vec<(f64, f32)>,
}

impl Channel {
    fn close(&mut self, frames: u64) {
        self.blocks
            .push((2.0 * self.sum / frames as f64, self.peak));
        (self.sum, self.peak) = (0.0, 0.0);
    }

    fn dr(&self) -> Option<f64> {
        if self.blocks.len() < 2 {
            return None;
        }
        let mut squares: Vec<f64> = self.blocks.iter().map(|b| b.0).collect();
        squares.sort_by(|a, b| b.total_cmp(a));
        let loudest = &squares[..(squares.len() / 5).max(1)];
        let rms = (loudest.iter().sum::<f64>() / loudest.len() as f64).sqrt();
        let mut peaks: Vec<f32> = self.blocks.iter().map(|b| b.1).collect();
        peaks.sort_by(|a, b| b.total_cmp(a));
        let peak = f64::from(peaks[1]);
        (rms > 0.0 && peak > 0.0).then(|| 20.0 * (peak / rms).log10())
    }
}

/// Reduce `peaks` to at most `points`, keeping the highest of each slice.
fn resample_peaks(peaks: &[f32], points: usize) -> Vec<f32> {
    let n = points.min(peaks.len());
    (0..n)
        .map(|i| {
            let slice = &peaks[i * peaks.len() / n..(i + 1) * peaks.len() / n];
            slice.iter().copied().fold(0.0, f32::max)
        })
        .collect()
}

/// Decode `path` once and report on it. `Ok(None)` if cancelled.
pub fn analyze(
    path: &Path,
    points: usize,
    cancel: &AtomicBool,
) -> Result<Option<Report>, DecodeError> {
    let points = points.clamp(1, MAX_POINTS);
    let mut decoder = Decoder::open(path)?;
    let info = decoder.info().clone();
    let channels = usize::from(info.channels);
    // Fine-grained peaks first; the length is not always known up front.
    let fine = info
        .total_frames
        .map_or(1024, |total| (total / (points as u64 * 8)).max(1));
    let block = u64::from(info.sample_rate) * 3;

    let stored = flac_checksum(path);
    let bits = info.bit_depth.filter(|b| (4..=24).contains(b));
    let mut md5 = stored.zip(bits).map(|(_, bits)| (Md5::new(), bits));

    let mut peaks = Vec::new();
    let (mut peak, mut in_peak) = (0.0f32, 0u64);
    let mut dr = vec![Channel::default(); channels];
    let mut in_block = 0u64;
    let mut frames = 0u64;
    let mut buf = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        buf.clear();
        match decoder.read(&mut buf) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            // A FLAC that stops decoding part way is exactly what is looked for.
            Err(_) if md5.is_some() => break,
            Err(e) => return Err(e),
        }
        if let Some((hash, bits)) = &mut md5 {
            let scale = (1u64 << (*bits - 1)) as f32;
            let width = bits.div_ceil(8) as usize;
            for s in &buf {
                hash.update(&((s * scale).round() as i32).to_le_bytes()[..width]);
            }
        }
        for frame in buf.chunks(channels) {
            for (&s, ch) in frame.iter().zip(&mut dr) {
                let level = s.abs();
                peak = peak.max(level);
                ch.peak = ch.peak.max(level);
                ch.sum += f64::from(s) * f64::from(s);
            }
            frames += 1;
            in_peak += 1;
            in_block += 1;
            if in_peak == fine {
                peaks.push(peak);
                (peak, in_peak) = (0.0, 0);
            }
            if in_block == block {
                dr.iter_mut().for_each(|c| c.close(in_block));
                in_block = 0;
            }
        }
    }
    if in_peak > 0 {
        peaks.push(peak);
    }
    // A last block shorter than a second says little about the track.
    if in_block >= u64::from(info.sample_rate) {
        dr.iter_mut().for_each(|c| c.close(in_block));
    }

    let integrity = match (stored, md5) {
        (Some(stored), _) if stored == [0; 16] => Integrity::NoChecksum,
        (Some(stored), Some((hash, _))) => {
            let got: [u8; 16] = hash.finalize().into();
            let complete = info.total_frames.is_none_or(|total| total == frames);
            if got == stored && complete {
                Integrity::Ok
            } else {
                Integrity::Corrupt
            }
        }
        _ => Integrity::Unsupported,
    };
    let scores: Vec<f64> = dr.iter().filter_map(Channel::dr).collect();
    Ok(Some(Report {
        waveform: resample_peaks(&peaks, points),
        dr: (!scores.is_empty()).then(|| scores.iter().sum::<f64>() / scores.len() as f64),
        integrity,
    }))
}
