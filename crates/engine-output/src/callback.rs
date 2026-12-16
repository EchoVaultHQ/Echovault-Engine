use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::stream::Shared;

/// The pull side of a stream. Call [`fill`](Self::fill) from the device
/// callback (or a timer thread). It never locks, allocates or logs.
pub struct OutputCallback {
    consumer: rtrb::Consumer<f32>,
    shared: Arc<Shared>,
    channels: usize,
    acked: u64,
}

impl OutputCallback {
    pub(crate) fn new(consumer: rtrb::Consumer<f32>, shared: Arc<Shared>, channels: u16) -> Self {
        OutputCallback {
            consumer,
            shared,
            channels: channels as usize,
            acked: 0,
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

        let gain = f32::from_bits(self.shared.gain.load(Ordering::Relaxed));
        let want = out.len() - out.len() % self.channels;
        let n = self.consumer.slots().min(want);
        let n = n - n % self.channels;

        if n > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(n) {
                let (a, b) = chunk.as_slices();
                for (dst, src) in out[..a.len()].iter_mut().zip(a) {
                    *dst = *src * gain;
                }
                for (dst, src) in out[a.len()..n].iter_mut().zip(b) {
                    *dst = *src * gain;
                }
                chunk.commit_all();
            }
        }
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
