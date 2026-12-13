//! Loudness measurement: EBU R128 / ITU-R BS.1770 through the `ebur128` crate
//! (a port of libebur128, which passes the EBU TECH 3341 and 3342 tests).
//!
//! A scan decodes a file exactly as playback would (same decoder, so Opus gets
//! its header gain and AAC its trimmed ends) and measures what comes out, in the
//! file's own sample rate and channel layout. It does not play anything and does
//! not touch the file.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use ebur128::{Channel, EbuR128, Mode};
use echovault_protocol::{AlbumLoudness, Loudness};

use crate::decoder::{DecodeError, Decoder};

/// ReplayGain 2.0 aims at -18 LUFS.
pub const REPLAYGAIN_REFERENCE_LUFS: f64 = -18.0;

#[derive(Debug)]
pub enum ScanError {
    Decode(DecodeError),
    /// The engine is shutting down.
    Cancelled,
    Analysis(String),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScanError::Decode(e) => write!(f, "{e}"),
            ScanError::Cancelled => write!(f, "cancelled"),
            ScanError::Analysis(m) => write!(f, "{m}"),
        }
    }
}

/// A file that has been measured. Kept (not just its numbers) so that a group
/// of them can be combined into an album loudness, which is gated over all the
/// files' blocks together and is not an average of the tracks.
pub struct Measured {
    ebu: EbuR128,
    sample_peak: f64,
    true_peak: f64,
    frames: u64,
    rate: u32,
}

/// Where each channel of a file sits, for the K-weighting's channel gains. The
/// file formats' usual orders; the LFE channel is not counted, and layouts the
/// standard does not cover are spread over the surround channels.
fn channel_map(channels: usize) -> Vec<Channel> {
    use Channel::*;
    match channels {
        // One channel is played from both speakers: count it twice, as the
        // engine's mono-to-stereo remix does, so a mono file measures what it sounds like.
        1 => vec![DualMono],
        2 => vec![Left, Right],
        3 => vec![Left, Right, Center],
        4 => vec![Left, Right, LeftSurround, RightSurround],
        5 => vec![Left, Right, Center, LeftSurround, RightSurround],
        n => {
            let mut map = vec![Left, Right, Center, Unused, LeftSurround, RightSurround];
            while map.len() < n {
                map.push(if map.len() % 2 == 0 {
                    LeftSurround
                } else {
                    RightSurround
                });
            }
            map.truncate(n);
            map
        }
    }
}

pub fn measure(path: &Path, cancel: &AtomicBool) -> Result<Measured, ScanError> {
    let mut decoder = Decoder::open(path).map_err(ScanError::Decode)?;
    let info = decoder.info().clone();
    let channels = usize::from(info.channels);
    let mut ebu = EbuR128::new(
        u32::from(info.channels),
        info.sample_rate,
        Mode::I | Mode::LRA | Mode::SAMPLE_PEAK | Mode::TRUE_PEAK,
    )
    .map_err(|e| {
        ScanError::Analysis(format!(
            "cannot analyse {channels} channels at {} Hz: {e}",
            info.sample_rate
        ))
    })?;
    ebu.set_channel_map(&channel_map(channels))
        .map_err(|e| ScanError::Analysis(e.to_string()))?;

    let mut buf = Vec::new();
    let mut frames = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        buf.clear();
        match decoder.read(&mut buf).map_err(ScanError::Decode)? {
            None => break,
            Some(n) => {
                frames += n as u64;
                ebu.add_frames_f32(&buf)
                    .map_err(|e| ScanError::Analysis(e.to_string()))?;
            }
        }
    }
    let peak = |f: &dyn Fn(u32) -> Result<f64, ebur128::Error>| {
        (0..channels as u32)
            .filter_map(|c| f(c).ok())
            .fold(0.0, f64::max)
    };
    Ok(Measured {
        sample_peak: peak(&|c| ebu.sample_peak(c)),
        true_peak: peak(&|c| ebu.true_peak(c)),
        ebu,
        frames,
        rate: info.sample_rate,
    })
}

impl Measured {
    /// The numbers for the protocol, or why there are none. Loudness needs at
    /// least one 400 ms block above the absolute gate of -70 LUFS: a shorter
    /// file, or digital silence, has no integrated loudness.
    pub fn loudness(&self) -> Result<Loudness, String> {
        let integrated = self.ebu.loudness_global().map_err(|e| e.to_string())?;
        if !integrated.is_finite() {
            return Err("no measurable loudness: silent, or shorter than 0.4 s".into());
        }
        Ok(Loudness {
            integrated_lufs: integrated,
            loudness_range_lu: self.ebu.loudness_range().unwrap_or(0.0),
            sample_peak: self.sample_peak,
            true_peak: self.true_peak,
            replaygain_gain_db: REPLAYGAIN_REFERENCE_LUFS - integrated,
            duration_ms: self.frames * 1000 / u64::from(self.rate.max(1)),
        })
    }
}

/// The loudness of several measured files taken together as one programme.
pub fn album(files: &[&Measured]) -> Option<AlbumLoudness> {
    if files.is_empty() {
        return None;
    }
    let integrated = EbuR128::loudness_global_multiple(files.iter().map(|m| &m.ebu)).ok()?;
    integrated.is_finite().then(|| AlbumLoudness {
        integrated_lufs: integrated,
        replaygain_gain_db: REPLAYGAIN_REFERENCE_LUFS - integrated,
        peak: files.iter().map(|m| m.true_peak).fold(0.0, f64::max),
    })
}
