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

/// DSD silence, as a DoP payload.
const DOP_SILENCE: f32 = 0x6969 as f32;

/// Turn 16-bit DSD payloads into DoP words: 24-bit samples whose top byte is
/// 0x05 and 0xFA on alternate frames. Exact in `f32`.
fn mark_dop(out: &mut [f32], channels: usize, odd: &mut bool) {
    for frame in out.chunks_mut(channels) {
        let marker: i32 = if *odd { 0xFA - 0x100 } else { 0x05 };
        for s in frame {
            *s = ((marker << 16) | *s as i32) as f32 / 8_388_608.0;
        }
        *odd = !*odd;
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
    /// Which DoP marker the next frame takes.
    dop_odd: bool,
}

impl OutputCallback {
    pub(crate) fn new(consumer: rtrb::Consumer<f32>, shared: Arc<Shared>, channels: u16) -> Self {
        OutputCallback {
            consumer,
            shared,
            channels: channels as usize,
            acked: 0,
            applied: None,
            dop_odd: false,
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

        let dop = self.shared.dop.load(Ordering::Relaxed);
        if !self.shared.playing.load(Ordering::Relaxed) {
            if dop {
                out.fill(DOP_SILENCE);
                mark_dop(out, self.channels, &mut self.dop_odd);
            } else {
                out.fill(0.0);
            }
            return 0;
        }

        // DoP words must arrive as written.
        let target = if dop {
            1.0
        } else {
            f32::from_bits(self.shared.gain.load(Ordering::Relaxed))
        };
        if dop {
            self.applied = None;
        }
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
        if dop {
            out[n..].fill(DOP_SILENCE);
            mark_dop(out, self.channels, &mut self.dop_odd);
        } else {
            out[n..].fill(0.0);
        }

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

#[cfg(test)]
mod dop_tests {
    use crate::{new_stream, StreamFormat};
    use std::time::Duration;

    #[test]
    fn a_paused_dop_stream_sends_dsd_silence_not_zeros() {
        let format = StreamFormat {
            sample_rate: 176_400,
            channels: 2,
        };
        let (stream, mut callback) = new_stream(format, Duration::from_millis(100));
        stream.set_dop(true);
        let mut out = [0.0f32; 8];
        assert_eq!(callback.fill(&mut out), 0);
        let words: Vec<u32> = out
            .iter()
            .map(|&s| (s * 8_388_608.0) as i32 as u32 & 0x00FF_FFFF)
            .collect();
        assert_eq!(
            words,
            [
                0x05_6969, 0x05_6969, 0xFA_6969, 0xFA_6969, 0x05_6969, 0x05_6969, 0xFA_6969,
                0xFA_6969
            ]
        );
    }
}
