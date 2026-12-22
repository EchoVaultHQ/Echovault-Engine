//! The live spectrum for a visualiser: the last audio written to the device is
//! kept, and the window the device is playing now is turned into a handful of
//! log-spaced bands.

use std::f32::consts::PI;

/// Samples per analysis window.
pub const WINDOW: usize = 2048;
pub const MAX_BANDS: usize = 64;
/// The quietest level reported, in dB.
const FLOOR_DB: f32 = -90.0;
const LOW_HZ: f32 = 30.0;
const HIGH_HZ: f32 = 16_000.0;

/// A mono history of what was written, addressed by device frame.
#[derive(Default)]
pub struct Tap {
    history: Vec<f32>,
    /// One past the last frame held.
    end: u64,
    filled: u64,
}

impl Tap {
    /// Keep `frames` frames: more than the output buffers ahead.
    pub fn reset(&mut self, frames: usize) {
        self.history.clear();
        self.history.resize(frames, 0.0);
        (self.end, self.filled) = (0, 0);
    }

    /// Record interleaved audio whose first frame is device frame `at`. A jump
    /// (after a flush) discards what was held.
    pub fn push(&mut self, at: u64, samples: &[f32], channels: usize) {
        let len = self.history.len() as u64;
        if len == 0 {
            return;
        }
        if at != self.end {
            (self.end, self.filled) = (at, 0);
        }
        for frame in samples.chunks_exact(channels) {
            let mono = frame.iter().sum::<f32>() / channels as f32;
            self.history[(self.end % len) as usize] = mono;
            self.end += 1;
            self.filled = (self.filled + 1).min(len);
        }
    }

    /// The window that ends at device frame `at`, if it is still held.
    pub fn window(&self, at: u64) -> Option<Vec<f32>> {
        let start = at.checked_sub(WINDOW as u64)?;
        if at > self.end || start < self.end - self.filled {
            return None;
        }
        let len = self.history.len() as u64;
        Some(
            (start..at)
                .map(|i| self.history[(i % len) as usize])
                .collect(),
        )
    }
}

/// In-place radix-2 FFT; the length is a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let step = -2.0 * PI / len as f32;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (sin, cos) = (step * k as f32).sin_cos();
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cos - im[b] * sin, re[b] * sin + im[b] * cos);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                re[a] += tr;
                im[a] += ti;
            }
        }
        len *= 2;
    }
}

/// The level of each of `count` log-spaced bands, in dB where a full-scale
/// sine is 0: the strongest bin in the band.
pub fn bands(window: &[f32], rate: u32, count: usize) -> Vec<f32> {
    let n = window.len();
    let mut re: Vec<f32> = window
        .iter()
        .enumerate()
        .map(|(i, &s)| s * 0.5 * (1.0 - (2.0 * PI * i as f32 / n as f32).cos()))
        .collect();
    let mut im = vec![0.0; n];
    fft(&mut re, &mut im);

    let high = HIGH_HZ.min(rate as f32 / 2.0);
    let edge = |i: usize| LOW_HZ * (high / LOW_HZ).powf(i as f32 / count as f32);
    let bin = |hz: f32| ((hz * n as f32 / rate as f32).round() as usize).min(n / 2);
    (0..count)
        .map(|i| {
            let from = bin(edge(i));
            let to = bin(edge(i + 1)).max(from + 1);
            let strongest = (from..to)
                .map(|k| re[k].hypot(im[k]))
                .fold(0.0f32, f32::max);
            // A Hann window passes a sine of amplitude A at A * n / 4.
            (20.0 * (strongest * 4.0 / n as f32).log10()).max(FLOOR_DB)
        })
        .collect()
}
