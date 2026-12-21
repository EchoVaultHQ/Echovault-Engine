use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::stream::Shared;

/// A gain change is spread over this many frames (about 10 ms at 48 kHz), so a
/// mute or a volume step does not click.
const RAMP_FRAMES: f32 = 480.0;

/// Scale `src` into `dst`, moving `applied` toward `target` by `step` per
/// sample. Once there it is a plain multiply, so a steady gain of 1.0 passes
/// samples through untouched.
fn scale(dst: &mut [f32], src: &[f32], applied: &mut f32, target: f32, step: f32) {
    for (d, s) in dst.iter_mut().zip(src) {
        if *applied != target {
            let delta = target - *applied;
            *applied = if delta.abs() <= step {
                target
            } else {
                *applied + step.copysign(delta)
            };
        }
        *d = *s * *applied;
    }
}

/// The pull side of a stream. Call [`fill`](Self::fill) from the device
/// callback (or a timer thread). It never locks, allocates or logs.
pub struct OutputCallback {
    consumer: rtrb::Consumer<f32>,
    shared: Arc<Shared>,
    channels: usize,
    acked: u64,
    /// The gain actually in use. `None` until the first audio, which starts at
    /// the requested gain instead of ramping up to it.
    applied: Option<f32>,
}

impl OutputCallback {
    pub(crate) fn new(consumer: rtrb::Consumer<f32>, shared: Arc<Shared>, channels: u16) -> Self {
        OutputCallback {
            consumer,
            shared,
            channels: channels as usize,
            acked: 0,
            applied: None,
        }
    }

    /// A handle for reporting that the device behind this callback is lost.
    pub fn failure_flag(&self) -> crate::FailureFlag {
        crate::FailureFlag::new(self.shared.clone())
    }

    /// Fill `out` (interleaved, a whole number of frames). Silence while
    /// paused or starved. Returns how many frames at the start of `out` are
    /// real audio; the rest is silence.
    pub fn fill(&mut self, out: &mut [f32]) -> usize {
        let requested = self.shared.flush_requested.load(Ordering::Acquire);
        if requested != self.acked {
            let n = self.consumer.slots();
            if n > 0 {
                if let Ok(chunk) = self.consumer.read_chunk(n) {
                    chunk.commit_all();
                }
            }
            self.shared.frames_played.store(0, Ordering::Relaxed);
            self.acked = requested;
            self.shared.flush_acked.store(requested, Ordering::Release);
        }

        if !self.shared.playing.load(Ordering::Relaxed) {
            out.fill(0.0);
            return 0;
        }

        let target = f32::from_bits(self.shared.gain.load(Ordering::Relaxed));
        let mut applied = self.applied.unwrap_or(target);
        let step = 1.0 / (RAMP_FRAMES * self.channels as f32);
        let want = out.len() - out.len() % self.channels;
        let n = self.consumer.slots().min(want);
        let n = n - n % self.channels;

        if n > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(n) {
                let (a, b) = chunk.as_slices();
                scale(&mut out[..a.len()], a, &mut applied, target, step);
                scale(&mut out[a.len()..n], b, &mut applied, target, step);
                chunk.commit_all();
            }
        }
        self.applied = Some(applied);
        out[n..].fill(0.0);

        if n < want && self.shared.input_active.load(Ordering::Relaxed) {
            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
        }
        let frames = n / self.channels;
        self.shared
            .frames_played
            .fetch_add(frames as u64, Ordering::Relaxed);
        frames
    }
}
