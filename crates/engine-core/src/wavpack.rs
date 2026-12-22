//! WavPack (`.wv`): decoded with libwavpack (BSD-3-Clause, bundled by the
//! `wavpack` crate). Symphonia has no WavPack decoder.
//!
//! What it covers: lossless and hybrid-lossy files (a hybrid file played without
//! its `.wvc` correction file is the lossy version, as in every other player),
//! 8 to 32-bit integer and 32-bit float, any channel count. APEv2 tags are read
//! for ReplayGain. DSD-in-WavPack is refused (DSD is its own task).

use std::path::Path;

use wavpack::WavpackReader;

use crate::decoder::{DecodeError, TrackInfo};
use crate::replaygain::Tags as ReplayGainTags;

/// libwavpack's mode flags.
const MODE_FLOAT: i32 = 0x8;

/// Frames unpacked per call.
const CHUNK_FRAMES: usize = 4096;

/// `.wv` by name, or by the `wvpk` magic every WavPack block starts with.
pub fn recognises(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wv"))
    {
        return true;
    }
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"wvpk"
}

pub struct WavPackSource {
    reader: WavpackReader,
    info: TrackInfo,
    channels: usize,
    /// Bits per sample; samples come back right-justified in this many bits.
    bits: u32,
    float: bool,
    /// Frame index of the next frame `read` will produce.
    position: u64,
    scratch: Vec<i32>,
}

// SAFETY: the WavPack context is owned by this value alone and libwavpack keeps
// no thread-local state, so moving it to another thread is fine. (It is not
// `Sync`, and nothing here shares it.)
unsafe impl Send for WavPackSource {}

fn failed(path: &Path, why: impl std::fmt::Display) -> DecodeError {
    DecodeError::Failed(format!("{}: {why}", path.display()))
}

impl WavPackSource {
    pub fn open(path: &Path) -> Result<WavPackSource, DecodeError> {
        if !path.exists() {
            return Err(DecodeError::NotFound(format!(
                "{}: not found",
                path.display()
            )));
        }
        let mut reader = WavpackReader::open(path)
            .map_err(|e| failed(path, e))?
            .tags()
            .build()
            .map_err(|e| {
                let message = e.to_string();
                // libwavpack refuses DSD files unless asked to convert them.
                if message.to_ascii_lowercase().contains("dsd") {
                    DecodeError::Unsupported(format!(
                        "{}: DSD in WavPack is not supported yet",
                        path.display()
                    ))
                } else {
                    DecodeError::Failed(format!("{}: {message}", path.display()))
                }
            })?;

        let channels = reader.get_num_channels().map_err(|e| failed(path, e))?;
        let rate = reader.get_sample_rate().map_err(|e| failed(path, e))?;
        let bits = reader.get_bits_per_sample().map_err(|e| failed(path, e))?;
        let mode = reader.get_mode().map_err(|e| failed(path, e))?;
        if channels <= 0 || rate == 0 || !(1..=32).contains(&bits) {
            return Err(failed(
                path,
                format!("unusable stream ({channels} channels, {rate} Hz, {bits} bits)"),
            ));
        }
        let total = reader.get_num_samples().map_err(|e| failed(path, e))?;

        // APEv2 tags, where ReplayGain lives in a WavPack file.
        let mut pairs = Vec::new();
        if let Ok(items) = reader.get_text_tag_items() {
            pairs = items;
        }
        let replay_gain =
            ReplayGainTags::from_raw(pairs.iter().map(|(k, v)| (k.as_str(), v.clone())));

        let channels = channels as usize;
        Ok(WavPackSource {
            reader,
            info: TrackInfo {
                sample_rate: rate,
                channels: channels as u16,
                bit_depth: Some(bits as u32),
                total_frames: (total >= 0).then_some(total as u64),
                replay_gain,
                converted: false,
                dop: false,
            },
            channels,
            bits: bits as u32,
            float: mode & MODE_FLOAT != 0,
            position: 0,
            scratch: vec![0; CHUNK_FRAMES * channels],
        })
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    pub fn position_frames(&self) -> u64 {
        self.position
    }

    pub fn seek_frames(&mut self, frame: u64) -> Result<(), DecodeError> {
        let target = match self.info.total_frames {
            Some(total) => frame.min(total),
            None => frame,
        };
        // Seeking to the very end is not a position libwavpack will seek to;
        // reading from there just yields nothing.
        if self.info.total_frames == Some(target) {
            self.position = target;
            return Ok(());
        }
        match self.reader.seek_sample(target as i64) {
            Ok(ok) if ok != 0 => {
                self.position = target;
                Ok(())
            }
            Ok(_) => Err(DecodeError::Failed(format!(
                "WavPack could not seek to frame {target}"
            ))),
            Err(e) => Err(DecodeError::Failed(format!("WavPack seek: {e}"))),
        }
    }

    /// Decode the next chunk and append it to `out` as interleaved `f32`.
    pub fn read(&mut self, out: &mut Vec<f32>) -> Result<Option<usize>, DecodeError> {
        if self.info.total_frames.is_some_and(|t| self.position >= t) {
            return Ok(None);
        }
        let frames = self
            .reader
            .unpack_samples(&mut self.scratch)
            .map_err(|e| DecodeError::Failed(format!("WavPack decode: {e}")))?
            as usize;
        if frames == 0 {
            return Ok(None);
        }
        let samples = &self.scratch[..frames * self.channels];
        if self.float {
            out.extend(samples.iter().map(|&s| f32::from_bits(s as u32)));
        } else {
            // Right-justified integers: full scale is 2^(bits - 1).
            let scale = 1.0 / (1u64 << (self.bits - 1)) as f64;
            out.extend(samples.iter().map(|&s| (f64::from(s) * scale) as f32));
        }
        self.position += frames as u64;
        Ok(Some(frames))
    }
}
