//! The engine's DSP stage: a 10-band graphic equaliser.
//!
//! It is a port of what the app does today with Web Audio: ten peaking
//! biquads in series, Q 1.4, at the same centre frequencies, with the same
//! coefficients as the Web Audio specification (the RBJ cookbook form), so a
//! preset sounds the same through either backend. Samples are processed as
//! `f64` internally; the stream carries `f32`.
//!
//! The equaliser sits between the converter and the output ring, so it runs at
//! the device's own rate and channel count. All-zero gains are an exact bypass:
//! flat audio reaches the output bit for bit.

use std::f64::consts::PI;

/// The bands, in Hz. Same as `EQ_BANDS` in the app's `eqPresets.js`.
pub const EQ_BANDS_HZ: [f64; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const EQ_BAND_COUNT: usize = EQ_BANDS_HZ.len();
/// Web Audio's `filter.Q.value` in the app.
const Q: f64 = 1.4;
/// A band is never pushed further than this. The app's sliders stop at 12.
pub const MAX_GAIN_DB: f32 = 24.0;

/// Gains glide to a new value instead of jumping (the app uses
/// `setTargetAtTime(.., 0.01)`, a 10 ms time constant): a jump in a filter's
/// coefficients while it holds state clicks.
const SMOOTHING_SECS: f64 = 0.010;
/// Coefficients are recomputed every this many frames while a gain moves.
const BLOCK: usize = 32;
/// Below this distance from the target a gain snaps to it.
const SNAP_DB: f64 = 1e-3;

#[derive(Clone, Copy)]
struct Coef {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

const IDENTITY: Coef = Coef {
    b0: 1.0,
    b1: 0.0,
    b2: 0.0,
    a1: 0.0,
    a2: 0.0,
};

/// Peaking filter (RBJ cookbook, as in the Web Audio spec).
fn peaking(rate: f64, freq: f64, gain_db: f64) -> Coef {
    // Web Audio passes the signal through at or above Nyquist.
    if gain_db == 0.0 || freq >= rate / 2.0 {
        return IDENTITY;
    }
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq / rate;
    let alpha = w0.sin() / (2.0 * Q);
    let cos = w0.cos();
    let a0 = 1.0 + alpha / a;
    Coef {
        b0: (1.0 + alpha * a) / a0,
        b1: -2.0 * cos / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: -2.0 * cos / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

pub struct Equalizer {
    rate: f64,
    channels: usize,
    target: [f64; EQ_BAND_COUNT],
    current: [f64; EQ_BAND_COUNT],
    coefs: [Coef; EQ_BAND_COUNT],
    /// Transposed direct form II state: two values per band per channel.
    state: Vec<[[f64; 2]; EQ_BAND_COUNT]>,
    /// Frames since the last coefficient update, so that updates fall on the
    /// same frames however the audio is split into calls.
    phase: usize,
    smoothing: f64,
}

impl Equalizer {
    pub fn new(sample_rate: u32, channels: u16) -> Equalizer {
        let rate = f64::from(sample_rate.max(1));
        Equalizer {
            rate,
            channels: usize::from(channels.max(1)),
            target: [0.0; EQ_BAND_COUNT],
            current: [0.0; EQ_BAND_COUNT],
            coefs: [IDENTITY; EQ_BAND_COUNT],
            state: vec![[[0.0; 2]; EQ_BAND_COUNT]; usize::from(channels.max(1))],
            phase: 0,
            smoothing: 1.0 - (-(BLOCK as f64) / (rate * SMOOTHING_SECS)).exp(),
        }
    }

    /// The same gains for a stream with a different format (a new device).
    pub fn for_format(&self, sample_rate: u32, channels: u16) -> Equalizer {
        let mut eq = Equalizer::new(sample_rate, channels);
        eq.target = self.target;
        // Start settled: the audio is new, so there is nothing to glide from.
        eq.current = self.target;
        eq.refresh_all();
        eq
    }

    pub fn gains_db(&self) -> [f32; EQ_BAND_COUNT] {
        self.target.map(|g| g as f32)
    }

    /// New target gains in dB. Values are clamped to ±`MAX_GAIN_DB`.
    pub fn set_gains_db(&mut self, gains: &[f32; EQ_BAND_COUNT]) {
        for (t, g) in self.target.iter_mut().zip(gains) {
            *t = f64::from(g.clamp(-MAX_GAIN_DB, MAX_GAIN_DB));
        }
    }

    /// Forget the filters' memory, after a seek or a flush: what they held was
    /// the tail of audio that no longer plays.
    pub fn reset(&mut self) {
        self.state.fill([[0.0; 2]; EQ_BAND_COUNT]);
    }

    /// True when every gain is flat and settled, so `process` does nothing.
    pub fn is_flat(&self) -> bool {
        self.current
            .iter()
            .chain(self.target.iter())
            .all(|&g| g == 0.0)
    }

    fn refresh_all(&mut self) {
        for i in 0..EQ_BAND_COUNT {
            self.coefs[i] = peaking(self.rate, EQ_BANDS_HZ[i], self.current[i]);
        }
    }

    /// Move each gain a step towards its target and recompute what changed.
    fn glide(&mut self) {
        for i in 0..EQ_BAND_COUNT {
            if self.current[i] == self.target[i] {
                continue;
            }
            let diff = self.target[i] - self.current[i];
            self.current[i] = if diff.abs() < SNAP_DB {
                self.target[i]
            } else {
                self.current[i] + diff * self.smoothing
            };
            self.coefs[i] = peaking(self.rate, EQ_BANDS_HZ[i], self.current[i]);
        }
    }

    /// Filter interleaved samples in place.
    pub fn process(&mut self, samples: &mut [f32]) {
        if self.is_flat() {
            // Settled and flat: exact bypass, and the filters start clean next time.
            self.reset();
            self.phase = 0;
            return;
        }
        let channels = self.channels;
        for frame in samples.chunks_exact_mut(channels) {
            if self.phase == 0 {
                self.glide();
            }
            self.phase = (self.phase + 1) % BLOCK;
            for (ch, sample) in frame.iter_mut().enumerate() {
                let mut x = f64::from(*sample);
                let state = &mut self.state[ch];
                for band in 0..EQ_BAND_COUNT {
                    if self.current[band] == 0.0 {
                        continue;
                    }
                    let c = self.coefs[band];
                    let y = c.b0 * x + state[band][0];
                    state[band][0] = c.b1 * x - c.a1 * y + state[band][1];
                    state[band][1] = c.b2 * x - c.a2 * y;
                    x = y;
                }
                *sample = x as f32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn sine(freq: f64, secs: f64, amp: f64, channels: usize) -> Vec<f32> {
        let frames = (f64::from(RATE) * secs) as usize;
        let mut out = Vec::with_capacity(frames * channels);
        for n in 0..frames {
            let v = (amp * (2.0 * PI * freq * n as f64 / f64::from(RATE)).sin()) as f32;
            for _ in 0..channels {
                out.push(v);
            }
        }
        out
    }

    fn rms(samples: &[f32], channels: usize, channel: usize) -> f64 {
        let n = samples.len() / channels;
        let sum: f64 = samples
            .chunks_exact(channels)
            .map(|f| f64::from(f[channel]).powi(2))
            .sum();
        (sum / n as f64).sqrt()
    }

    fn gain_db_at(eq_gains: [f32; EQ_BAND_COUNT], freq: f64) -> f64 {
        let mut eq = Equalizer::new(RATE, 1);
        eq.set_gains_db(&eq_gains);
        // Long enough for the lowest band to settle; measured on the last second.
        let mut audio = sine(freq, 4.0, 0.25, 1);
        eq.process(&mut audio);
        let tail = &audio[audio.len() - RATE as usize..];
        20.0 * (rms(tail, 1, 0) / rms(&sine(freq, 1.0, 0.25, 1), 1, 0)).log10()
    }

    fn only(band: usize, db: f32) -> [f32; EQ_BAND_COUNT] {
        let mut g = [0.0; EQ_BAND_COUNT];
        g[band] = db;
        g
    }

    #[test]
    fn flat_is_an_exact_bypass() {
        let mut eq = Equalizer::new(RATE, 2);
        let original = sine(440.0, 0.3, 0.5, 2);
        let mut audio = original.clone();
        eq.process(&mut audio);
        assert!(audio == original);
    }

    #[test]
    fn each_band_gives_its_gain_at_its_centre_frequency() {
        // A peaking filter's gain at its centre is exactly the set gain.
        for (band, &freq) in EQ_BANDS_HZ.iter().enumerate() {
            for db in [12.0f32, 6.0, -6.0, -12.0] {
                let got = gain_db_at(only(band, db), freq);
                assert!(
                    (got - f64::from(db)).abs() < 0.05,
                    "{freq} Hz, {db} dB: got {got:.3} dB"
                );
            }
        }
    }

    #[test]
    fn the_bands_are_the_apps_bands() {
        // `EQ_BANDS` in src/frontend/utils/eqPresets.js.
        assert_eq!(
            EQ_BANDS_HZ,
            [31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0]
        );
    }

    #[test]
    fn the_response_matches_an_independent_calculation() {
        // (band, gain dB, test frequency Hz, expected dB at 48 kHz): the RBJ
        // peaking filter with Q 1.4, evaluated from its transfer function in
        // numpy, not from this code. A wrong Q or centre moves these.
        for (band, db, freq, expected) in [
            (5, 12.0, 707.0, 6.039),
            (5, 12.0, 1414.0, 6.0326),
            (5, -9.0, 2000.0, -1.7904),
            (2, 6.0, 90.0, 3.1892),
            (8, -12.0, 5000.0, -3.7885),
        ] {
            let got = gain_db_at(only(band, db), freq);
            assert!(
                (got - expected).abs() < 0.03,
                "band {band} {db} dB at {freq} Hz: got {got:.4}, expected {expected}"
            );
        }
    }

    #[test]
    fn a_band_leaves_far_away_frequencies_alone() {
        // 12 dB at 1 kHz must not move 62 Hz or 16 kHz.
        for far in [62.0, 16000.0] {
            let got = gain_db_at(only(5, 12.0), far);
            assert!(got.abs() < 0.4, "{far} Hz moved {got:.3} dB");
        }
        // And it is a band, not a shelf: half an octave away it is clearly less than the peak.
        let near = gain_db_at(only(5, 12.0), 1414.0);
        assert!(
            near > 4.0 && near < 11.0,
            "half an octave away: {near:.2} dB"
        );
    }

    #[test]
    fn bands_add_up_in_db_when_far_apart() {
        let mut g = [0.0; EQ_BAND_COUNT];
        g[1] = 6.0; // 62 Hz
        g[8] = -6.0; // 8 kHz
        assert!((gain_db_at(g, 62.0) - 6.0).abs() < 0.2);
        assert!((gain_db_at(g, 8000.0) + 6.0).abs() < 0.2);
    }

    #[test]
    fn gains_are_clamped() {
        let mut eq = Equalizer::new(RATE, 1);
        eq.set_gains_db(&[100.0, -100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let g = eq.gains_db();
        assert_eq!((g[0], g[1]), (MAX_GAIN_DB, -MAX_GAIN_DB));
    }

    #[test]
    fn switching_on_does_not_click() {
        // A step from flat to +12 dB must not produce a jump: the gain glides.
        let input = sine(1000.0, 0.5, 0.25, 1);
        let input_step = input
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        let mut eq = Equalizer::new(RATE, 1);
        eq.set_gains_db(&only(5, 12.0));
        let mut audio = input.clone();
        eq.process(&mut audio);
        let step = audio
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        // 12 dB is 4x; allow a little for the transient of the filter itself.
        assert!(
            step < input_step * 4.3,
            "largest step {step} against {input_step}"
        );
    }

    #[test]
    fn switching_off_glides_back_to_an_exact_bypass() {
        let mut eq = Equalizer::new(RATE, 1);
        eq.set_gains_db(&only(5, 12.0));
        let mut audio = sine(1000.0, 0.5, 0.25, 1);
        eq.process(&mut audio);
        assert!(!eq.is_flat());
        eq.set_gains_db(&[0.0; EQ_BAND_COUNT]);
        let mut settle = sine(1000.0, 1.0, 0.25, 1);
        eq.process(&mut settle);
        assert!(eq.is_flat());
        let original = sine(440.0, 0.2, 0.5, 1);
        let mut after = original.clone();
        eq.process(&mut after);
        assert!(after == original, "not bit-exact once back to flat");
    }

    #[test]
    fn the_split_of_the_audio_into_calls_does_not_matter() {
        let input = sine(700.0, 0.4, 0.3, 2);
        let mut gains = [0.0; EQ_BAND_COUNT];
        gains[3] = 5.0;
        gains[6] = -7.0;

        let mut whole = Equalizer::new(RATE, 2);
        whole.set_gains_db(&gains);
        let mut a = input.clone();
        whole.process(&mut a);

        let mut parts = Equalizer::new(RATE, 2);
        parts.set_gains_db(&gains);
        let mut b = input.clone();
        let mut at = 0;
        for size in [2, 14, 62, 6, 1000, 2, 318].iter().cycle() {
            if at >= b.len() {
                break;
            }
            let end = (at + size).min(b.len());
            parts.process(&mut b[at..end]);
            at = end;
        }
        assert!(a == b);
    }

    #[test]
    fn channels_are_independent() {
        let mut eq = Equalizer::new(RATE, 2);
        eq.set_gains_db(&only(5, 12.0));
        let mut audio = vec![0.0f32; 2 * RATE as usize / 2];
        for n in 0..audio.len() / 2 {
            audio[2 * n + 1] =
                (0.25 * (2.0 * PI * 1000.0 * n as f64 / f64::from(RATE)).sin()) as f32;
        }
        eq.process(&mut audio);
        assert_eq!(
            rms(&audio, 2, 0),
            0.0,
            "the silent channel picked up signal"
        );
        assert!(rms(&audio, 2, 1) > 0.25);
    }

    #[test]
    fn bands_at_or_above_nyquist_pass_through() {
        // At 8 kHz the 8 and 16 kHz bands are out of range (Web Audio passes them).
        let mut eq = Equalizer::new(8000, 1);
        eq.set_gains_db(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 12.0, 12.0]);
        let mut audio: Vec<f32> = (0..8000).map(|n| 0.3 * (n as f32 * 0.4).sin()).collect();
        let original = audio.clone();
        eq.process(&mut audio);
        assert!(audio.iter().all(|s| s.is_finite()));
        for (a, b) in audio.iter().zip(&original) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn for_format_keeps_the_gains_and_starts_settled() {
        let mut eq = Equalizer::new(RATE, 2);
        eq.set_gains_db(&only(4, 9.0));
        let moved = eq.for_format(44_100, 1);
        assert_eq!(moved.gains_db(), eq.gains_db());
        assert!(!moved.is_flat());
    }
}
