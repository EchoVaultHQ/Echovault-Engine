//! Turning decoded audio into what the output device runs: channel remixing
//! and sample rate conversion. Both only act when the device format differs
//! from the file's; otherwise audio passes through untouched.

use audioadapter_buffers::direct::InterleavedSlice;
use echovault_output::StreamFormat;
use rubato::{Fft, FixedSync, Resampler as _};

// --- channels ----------------------------------------------------------------

/// A channel mixing matrix: `out_channels` rows of `in_channels` gains.
#[derive(Debug, Clone, PartialEq)]
pub struct Mixer {
    in_channels: usize,
    out_channels: usize,
    gains: Vec<f32>, // row-major, out x in
}

const SQRT_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Where the non-front channels sit in the usual orders (as in FLAC, WAV and
/// AAC). Indices into the interleaved frame; `None` where a layout has none.
#[derive(Default)]
struct Layout {
    centre: Option<usize>,
    back: Option<(usize, usize)>,
    side: Option<(usize, usize)>,
    back_centre: Option<usize>,
}

impl Layout {
    fn for_channels(count: usize) -> Layout {
        let l = Layout::default();
        match count {
            3 => Layout {
                centre: Some(2),
                ..l
            }, // L R C
            4 => Layout {
                back: Some((2, 3)),
                ..l
            }, // L R Ls Rs
            5 => Layout {
                centre: Some(2),
                back: Some((3, 4)),
                ..l
            }, // L R C Ls Rs
            6 => Layout {
                centre: Some(2),
                back: Some((4, 5)),
                ..l
            }, // L R C LFE Ls Rs
            7 => Layout {
                centre: Some(2),
                side: Some((5, 6)),
                back_centre: Some(4),
                ..l
            }, // L R C LFE Cs Sl Sr
            8 => Layout {
                centre: Some(2),
                back: Some((4, 5)),
                side: Some((6, 7)),
                ..l
            }, // L R C LFE Bl Br Sl Sr
            _ => l,
        }
    }

    fn is_known(&self) -> bool {
        self.centre.is_some()
            || self.back.is_some()
            || self.side.is_some()
            || self.back_centre.is_some()
    }
}

/// Stereo downmix rows (left, right) as gains per input channel, scaled so
/// the loudest possible sum is 1.0.
fn stereo_rows(in_channels: usize) -> (Vec<f32>, Vec<f32>) {
    let mut l = vec![0.0; in_channels];
    let mut r = vec![0.0; in_channels];
    let layout = Layout::for_channels(in_channels);
    if in_channels >= 3 && layout.is_known() {
        l[0] = 1.0;
        r[1] = 1.0;
        if let Some(c) = layout.centre {
            l[c] = SQRT_HALF;
            r[c] = SQRT_HALF;
        }
        for (left, right) in [layout.back, layout.side].into_iter().flatten() {
            l[left] = SQRT_HALF;
            r[right] = SQRT_HALF;
        }
        if let Some(bc) = layout.back_centre {
            l[bc] = 0.5;
            r[bc] = 0.5;
        }
        // The LFE channel (index 3 in 5.1 / 6.1 / 7.1) is left out, as is usual.
    } else {
        // Unknown layout: spread channels alternately left and right.
        for i in 0..in_channels {
            if i % 2 == 0 {
                l[i] = 1.0;
            } else {
                r[i] = 1.0;
            }
        }
    }
    // Scale each side so the loudest possible sum is 1.0: a downmix must not clip.
    for row in [&mut l, &mut r] {
        let sum: f32 = row.iter().map(|g| g.abs()).sum();
        if sum > 1.0 {
            row.iter_mut().for_each(|g| *g /= sum);
        }
    }
    (l, r)
}

impl Mixer {
    /// `None` when no mixing is needed.
    pub fn new(in_channels: u16, out_channels: u16) -> Option<Mixer> {
        let (i, o) = (in_channels as usize, out_channels as usize);
        if i == o || i == 0 || o == 0 {
            return None;
        }
        let (l, r) = if i == 1 {
            (vec![1.0], vec![1.0]) // mono: the same signal on both sides
        } else if i == 2 {
            (vec![1.0, 0.0], vec![0.0, 1.0])
        } else {
            stereo_rows(i)
        };

        let mut gains = vec![0.0; o * i];
        if o == 1 {
            for c in 0..i {
                gains[c] = 0.5 * (l[c] + r[c]);
            }
        } else {
            // Stereo (or more) out: the mix goes to the front pair; further
            // output channels stay silent.
            gains[..i].copy_from_slice(&l);
            gains[i..2 * i].copy_from_slice(&r);
        }
        Some(Mixer {
            in_channels: i,
            out_channels: o,
            gains,
        })
    }

    /// Mix interleaved `input` and append the result to `out`.
    pub fn process(&self, input: &[f32], out: &mut Vec<f32>) {
        let frames = input.len() / self.in_channels;
        out.reserve(frames * self.out_channels);
        for frame in input.chunks_exact(self.in_channels) {
            for row in self.gains.chunks_exact(self.in_channels) {
                out.push(row.iter().zip(frame).map(|(g, s)| g * s).sum());
            }
        }
    }
}

// --- sample rate -------------------------------------------------------------

/// Frames fed to the resampler at a time.
const CHUNK_FRAMES: usize = 1024;

/// Streaming sample rate converter over rubato's FFT resampler. Input may
/// arrive in any size; the start delay is trimmed and the end is flushed so
/// the output has exactly `round(input * ratio)` frames.
pub struct Resampler {
    inner: Fft<f32>,
    channels: usize,
    ratio: f64,
    queued: Vec<f32>, // interleaved input not yet processed
    out: Vec<f32>,    // interleaved scratch for one chunk of output
    skip: usize,      // delay frames still to drop from the output
    frames_in: u64,
    frames_out: u64,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Result<Resampler, String> {
        let channels = channels as usize;
        let inner = Fft::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            CHUNK_FRAMES,
            1,
            channels,
            FixedSync::Input,
        )
        .map_err(|e| e.to_string())?;
        let out = vec![0.0; inner.output_frames_max() * channels];
        let skip = inner.output_delay();
        Ok(Resampler {
            inner,
            channels,
            ratio: f64::from(out_rate) / f64::from(in_rate),
            queued: Vec::new(),
            out,
            skip,
            frames_in: 0,
            frames_out: 0,
        })
    }

    /// Run one chunk through, dropping start delay, appending to `sink`.
    /// `partial` is the number of real frames when the queue is short.
    fn run_chunk(&mut self, partial: Option<usize>, sink: &mut Vec<f32>) -> Result<(), String> {
        let need = self.inner.input_frames_next();
        let ch = self.channels;
        if self.queued.len() < need * ch {
            self.queued.resize(need * ch, 0.0); // pads a short final chunk with silence
        }
        let out_cap = self.out.len() / ch;
        let input = InterleavedSlice::new(&self.queued[..need * ch], ch, need)
            .map_err(|e| e.to_string())?;
        let mut output =
            InterleavedSlice::new_mut(&mut self.out, ch, out_cap).map_err(|e| e.to_string())?;
        let indexing = partial.map(|n| rubato::Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(n),
            active_channels_mask: None,
        });
        let (_, produced) = self
            .inner
            .process_into_buffer(&input, &mut output, indexing.as_ref())
            .map_err(|e| e.to_string())?;
        self.queued.drain(..need.min(self.queued.len() / ch) * ch);

        let drop = self.skip.min(produced);
        self.skip -= drop;
        sink.extend_from_slice(&self.out[drop * ch..produced * ch]);
        self.frames_out += (produced - drop) as u64;
        Ok(())
    }

    pub fn process(&mut self, input: &[f32], sink: &mut Vec<f32>) -> Result<(), String> {
        self.frames_in += (input.len() / self.channels) as u64;
        self.queued.extend_from_slice(input);
        while self.queued.len() / self.channels >= self.inner.input_frames_next() {
            self.run_chunk(None, sink)?;
        }
        Ok(())
    }

    /// Flush what is still queued and the filter's tail, then stop at the
    /// exact expected length. The resampler is reset afterwards.
    pub fn finish(&mut self, sink: &mut Vec<f32>) -> Result<(), String> {
        let ch = self.channels;
        let expected = (self.frames_in as f64 * self.ratio).round() as u64;
        let start = sink.len();

        let real = self.queued.len() / ch;
        if real > 0 {
            self.run_chunk(Some(real), sink)?;
        }
        // Silence pushes the delayed tail out.
        let mut guard = 0;
        while self.frames_out < expected && guard < 64 {
            self.queued.clear();
            self.run_chunk(Some(0), sink)?;
            guard += 1;
        }
        if self.frames_out > expected {
            let excess = (self.frames_out - expected) as usize;
            let keep = sink.len() - excess * ch;
            sink.truncate(keep.max(start));
        }
        self.reset();
        Ok(())
    }

    pub fn reset(&mut self) {
        self.inner.reset();
        self.queued.clear();
        self.skip = self.inner.output_delay();
        self.frames_in = 0;
        self.frames_out = 0;
    }
}

// --- both --------------------------------------------------------------------

/// From the file's format to the device's. Mixes before resampling when that
/// reduces the channel count (less to resample), after when it adds channels.
pub struct Converter {
    mixer: Option<Mixer>,
    resampler: Option<Resampler>,
    mix_first: bool,
    scratch: Vec<f32>,
    mixed: Vec<f32>,
}

impl Converter {
    pub fn new(from: StreamFormat, to: StreamFormat) -> Result<Converter, String> {
        let mixer = Mixer::new(from.channels, to.channels);
        let mix_first = to.channels <= from.channels;
        let resampler = if from.sample_rate == to.sample_rate {
            None
        } else {
            let channels = if mix_first {
                to.channels
            } else {
                from.channels
            };
            Some(Resampler::new(from.sample_rate, to.sample_rate, channels)?)
        };
        Ok(Converter {
            mixer,
            resampler,
            mix_first,
            scratch: Vec::new(),
            mixed: Vec::new(),
        })
    }

    pub fn is_passthrough(&self) -> bool {
        self.mixer.is_none() && self.resampler.is_none()
    }

    /// Convert interleaved `input` and append to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), String> {
        match (&self.mixer, &mut self.resampler) {
            (None, None) => out.extend_from_slice(input),
            (Some(m), None) => m.process(input, out),
            (None, Some(r)) => r.process(input, out)?,
            (Some(m), Some(r)) => {
                if self.mix_first {
                    self.mixed.clear();
                    m.process(input, &mut self.mixed);
                    r.process(&self.mixed, out)?;
                } else {
                    self.scratch.clear();
                    r.process(input, &mut self.scratch)?;
                    m.process(&self.scratch, out);
                }
            }
        }
        Ok(())
    }

    /// End of the file: flush the resampler's tail into `out`.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        if let Some(r) = &mut self.resampler {
            if self.mix_first || self.mixer.is_none() {
                r.finish(out)?;
            } else if let Some(m) = &self.mixer {
                self.scratch.clear();
                r.finish(&mut self.scratch)?;
                m.process(&self.scratch, out);
            }
        }
        Ok(())
    }

    /// After a seek: forget buffered audio and filter state.
    pub fn reset(&mut self) {
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(sample_rate: u32, channels: u16) -> StreamFormat {
        StreamFormat {
            sample_rate,
            channels,
        }
    }

    fn sine(rate: u32, freq: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    /// Worst error against an ideal 48k-style sine after allowing up to one
    /// sample of alignment. rubato reports its filter delay in whole frames,
    /// so some rate pairs come out up to half a frame (about 10 us) off.
    fn max_error_allowing_sub_sample_shift(
        out: &[f32],
        freq: f32,
        rate: u32,
        from: usize,
        to: usize,
    ) -> f64 {
        let mut best = f64::MAX;
        let mut shift = -1.0f64;
        while shift <= 1.0 {
            let worst = (from..to)
                .map(|i| {
                    let t = (i as f64 + shift) / f64::from(rate);
                    let ideal = 0.5 * (2.0 * std::f64::consts::PI * f64::from(freq) * t).sin();
                    (f64::from(out[i]) - ideal).abs()
                })
                .fold(0.0, f64::max);
            best = best.min(worst);
            shift += 0.05;
        }
        best
    }

    #[test]
    fn same_format_needs_no_mixer_or_resampler() {
        assert!(Mixer::new(2, 2).is_none());
        assert!(Converter::new(fmt(44_100, 2), fmt(44_100, 2))
            .unwrap()
            .is_passthrough());
    }

    #[test]
    fn mono_is_copied_to_both_sides() {
        let m = Mixer::new(1, 2).unwrap();
        let mut out = Vec::new();
        m.process(&[0.25, -0.5], &mut out);
        assert_eq!(out, [0.25, 0.25, -0.5, -0.5]);
    }

    #[test]
    fn stereo_to_mono_averages() {
        let m = Mixer::new(2, 1).unwrap();
        let mut out = Vec::new();
        m.process(&[1.0, 0.0, 0.5, 0.5], &mut out);
        assert_eq!(out, [0.5, 0.5]);
    }

    #[test]
    fn stereo_to_surround_fills_the_front_pair_only() {
        let m = Mixer::new(2, 6).unwrap();
        let mut out = Vec::new();
        m.process(&[0.3, 0.7], &mut out);
        assert_eq!(out, [0.3, 0.7, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn surround_5_1_downmix_keeps_sides_drops_lfe_and_cannot_clip() {
        let m = Mixer::new(6, 2).unwrap();
        let mut out = Vec::new();

        // Only the LFE (index 3) plays: silent in a stereo downmix.
        m.process(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0], &mut out);
        assert_eq!(out, [0.0, 0.0]);

        // Left channel alone reaches the left side only.
        out.clear();
        m.process(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], &mut out);
        assert!(out[0] > 0.3 && out[1] == 0.0, "{out:?}");

        // Centre reaches both equally.
        out.clear();
        m.process(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], &mut out);
        assert!(out[0] > 0.0 && out[0] == out[1], "{out:?}");

        // Everything at full scale stays within range.
        out.clear();
        m.process(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0], &mut out);
        assert!(out.iter().all(|s| *s <= 1.0), "{out:?}");
    }

    #[test]
    fn every_layout_downmixes_without_clipping() {
        for channels in 3..=8u16 {
            let m = Mixer::new(channels, 2).unwrap();
            let mut out = Vec::new();
            m.process(&vec![1.0; channels as usize], &mut out);
            assert_eq!(out.len(), 2);
            assert!(
                out.iter().all(|s| *s > 0.0 && *s <= 1.0001),
                "{channels}: {out:?}"
            );
        }
    }

    #[test]
    fn resampling_44k1_to_48k_gives_the_exact_length_and_the_same_tone() {
        let mut r = Resampler::new(44_100, 48_000, 1).unwrap();
        let input = sine(44_100, 440.0, 44_100);
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.finish(&mut out).unwrap();
        assert_eq!(out.len(), 48_000);

        // The same tone at the new rate, away from the edges.
        let worst = max_error_allowing_sub_sample_shift(&out, 440.0, 48_000, 2_000, 46_000);
        assert!(worst < 0.002, "max error {worst}");
    }

    #[test]
    fn downsampling_96k_to_44k1_keeps_the_length() {
        let mut r = Resampler::new(96_000, 44_100, 1).unwrap();
        let input = sine(96_000, 1000.0, 48_000);
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.finish(&mut out).unwrap();
        assert_eq!(out.len(), 22_050);
        let worst = max_error_allowing_sub_sample_shift(&out, 1000.0, 44_100, 1_000, 21_000);
        assert!(worst < 0.002, "max error {worst}");
    }

    #[test]
    fn output_does_not_depend_on_how_the_input_is_split() {
        let input = sine(44_100, 440.0, 20_000);
        let run = |piece: usize| {
            let mut r = Resampler::new(44_100, 48_000, 1).unwrap();
            let mut out = Vec::new();
            for chunk in input.chunks(piece) {
                r.process(chunk, &mut out).unwrap();
            }
            r.finish(&mut out).unwrap();
            out
        };
        let whole = run(input.len());
        for piece in [1, 7, 333, 4096] {
            let split = run(piece);
            assert_eq!(split.len(), whole.len(), "piece {piece}");
            assert!(
                split.iter().zip(&whole).all(|(a, b)| (a - b).abs() < 1e-5),
                "piece {piece}"
            );
        }
    }

    #[test]
    fn resampling_keeps_channels_apart() {
        let mut r = Resampler::new(44_100, 48_000, 2).unwrap();
        let left = sine(44_100, 440.0, 20_000);
        let input: Vec<f32> = left.iter().flat_map(|l| [*l, 0.0]).collect();
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.finish(&mut out).unwrap();
        assert!(
            out.iter().skip(1).step_by(2).all(|s| s.abs() < 1e-6),
            "right stays silent"
        );
        assert!(out.iter().step_by(2).any(|s| s.abs() > 0.4));
    }

    #[test]
    fn a_reset_resampler_behaves_like_a_new_one() {
        let input = sine(44_100, 440.0, 10_000);
        let mut r = Resampler::new(44_100, 48_000, 1).unwrap();
        let mut first = Vec::new();
        r.process(&input[..5000], &mut first).unwrap(); // abandoned mid-way, as on a seek
        r.reset();
        let mut a = Vec::new();
        r.process(&input, &mut a).unwrap();
        r.finish(&mut a).unwrap();

        let mut fresh = Resampler::new(44_100, 48_000, 1).unwrap();
        let mut b = Vec::new();
        fresh.process(&input, &mut b).unwrap();
        fresh.finish(&mut b).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn converter_handles_mono_44k1_to_stereo_48k_in_either_order() {
        let mut c = Converter::new(fmt(44_100, 1), fmt(48_000, 2)).unwrap();
        let input = sine(44_100, 440.0, 44_100);
        let mut out = Vec::new();
        c.process(&input, &mut out).unwrap();
        c.finish(&mut out).unwrap();
        assert_eq!(out.len(), 48_000 * 2);
        assert!(
            out.chunks(2).all(|f| f[0] == f[1]),
            "both sides carry the mono signal"
        );

        let mut c = Converter::new(fmt(96_000, 6), fmt(48_000, 2)).unwrap();
        let mut out = Vec::new();
        c.process(&vec![0.1; 96_000 * 6 / 2], &mut out).unwrap();
        c.finish(&mut out).unwrap();
        assert_eq!(out.len(), 24_000 * 2);
    }
}
