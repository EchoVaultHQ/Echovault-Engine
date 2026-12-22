use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::callback::OutputCallback;
use crate::{StreamDetail, StreamFormat};

/// State shared between the player thread (producer side) and the pull side.
/// Plain atomics only, so the pull side never blocks.
pub(crate) struct Shared {
    pub(crate) playing: AtomicBool,
    /// f32 bits. Applied in the pull side so a volume change is heard at once
    /// instead of after the ring buffer drains.
    pub(crate) gain: AtomicU32,
    /// The producer bumps `flush_requested`; the pull side drops what is
    /// buffered, zeroes `frames_played` and publishes the epoch in `flush_acked`.
    pub(crate) flush_requested: AtomicU64,
    pub(crate) flush_acked: AtomicU64,
    pub(crate) frames_played: AtomicU64,
    pub(crate) underruns: AtomicU64,
    /// True while the producer is still expected to keep the buffer fed, so a
    /// drained buffer at the end of a track is not counted as an underrun.
    pub(crate) input_active: AtomicBool,
    /// Set by the backend when the device is gone or has stopped taking audio.
    pub(crate) failed: AtomicBool,
    /// The ring holds DSD payloads for DoP, not audio samples.
    pub(crate) dop: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Shared {
            playing: AtomicBool::new(false),
            gain: AtomicU32::new(1.0f32.to_bits()),
            flush_requested: AtomicU64::new(0),
            flush_acked: AtomicU64::new(0),
            frames_played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            input_active: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            dop: AtomicBool::new(false),
        }
    }
}

/// The producer end of an open output. Owned by the player thread.
pub struct OutputStream {
    producer: rtrb::Producer<f32>,
    shared: Arc<Shared>,
    format: StreamFormat,
    device_latency: Duration,
    detail: StreamDetail,
    /// Keeps the platform stream (or the null drain thread) alive; dropping
    /// the `OutputStream` stops it.
    _keepalive: Vec<Box<dyn Any>>,
}

/// A handle a backend keeps (in an error callback, a device thread) to tell
/// the player its stream is dead. Cheap to clone and safe to use from any thread.
#[derive(Clone)]
pub struct FailureFlag(Arc<Shared>);

impl FailureFlag {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        FailureFlag(shared)
    }

    pub fn set(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
    }
}

/// Build a connected producer/consumer pair holding `buffer` of audio.
/// Backends call this, move the [`OutputCallback`] to their pull side and
/// attach their handle with [`OutputStream::keep_alive`].
pub fn new_stream(format: StreamFormat, buffer: Duration) -> (OutputStream, OutputCallback) {
    let frames = ((format.sample_rate as f64 * buffer.as_secs_f64()) as usize).max(1);
    let (producer, consumer) = rtrb::RingBuffer::new(frames * format.channels as usize);
    let shared = Arc::new(Shared::new());
    let callback = OutputCallback::new(consumer, shared.clone(), format.channels);
    let stream = OutputStream {
        producer,
        shared,
        format,
        device_latency: Duration::ZERO,
        detail: StreamDetail::default(),
        _keepalive: Vec::new(),
    };
    (stream, callback)
}

impl OutputStream {
    /// Attach a handle that must live as long as the stream (a cpal stream, a
    /// thread guard). May be called more than once; all are dropped with it.
    pub fn keep_alive(&mut self, handle: Box<dyn Any>) {
        self._keepalive.push(handle);
    }

    /// Latency the device adds on top of the ring buffer, if the backend knows it.
    pub fn set_device_latency(&mut self, latency: Duration) {
        self.device_latency = latency;
    }

    pub fn format(&self) -> StreamFormat {
        self.format
    }

    /// Which device and mode this is, and the bit depth it runs.
    pub fn detail(&self) -> &StreamDetail {
        &self.detail
    }

    pub fn set_detail(&mut self, detail: StreamDetail) {
        self.detail = detail;
    }

    /// Queue interleaved samples. Never blocks: returns how many were taken
    /// (a whole number of frames), which is less than `samples.len()` when the
    /// ring is full. The caller retries later with the rest.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let channels = self.format.channels as usize;
        let n = samples.len().min(self.producer.slots());
        let n = n - n % channels;
        if n == 0 {
            return 0;
        }
        self.shared.input_active.store(true, Ordering::Relaxed);
        let mut chunk = self
            .producer
            .write_chunk_uninit(n)
            .expect("n is bounded by slots()");
        let (a, b) = chunk.as_mut_slices();
        let (first, second) = samples[..n].split_at(a.len());
        for (dst, src) in a.iter_mut().zip(first) {
            dst.write(*src);
        }
        for (dst, src) in b.iter_mut().zip(second) {
            dst.write(*src);
        }
        // SAFETY: every one of the `n` slots was written just above.
        unsafe { chunk.commit_all() };
        n
    }

    /// Free space, in samples.
    pub fn free_samples(&self) -> usize {
        self.producer.slots()
    }

    pub fn set_playing(&self, playing: bool) {
        self.shared.playing.store(playing, Ordering::Relaxed);
    }

    /// Linear gain applied on the pull side, already tapered by the caller.
    pub fn set_gain(&self, gain: f32) {
        self.shared.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Carry DSD over PCM: each sample written is 16 DSD bits (0 to 65535, the
    /// earliest the most significant). The output side adds the DoP marker,
    /// applies no gain, and fills pauses with DSD silence. Set before writing;
    /// only for an exclusive 24-bit or deeper device at the carrier rate.
    pub fn set_dop(&self, on: bool) {
        self.shared.dop.store(on, Ordering::Relaxed);
    }

    pub fn is_dop(&self) -> bool {
        self.shared.dop.load(Ordering::Relaxed)
    }

    /// Drop everything buffered (seek, stop, new track). Takes effect on the
    /// next pull; until then [`frames_played`](Self::frames_played) reads 0.
    pub fn flush(&self) {
        self.shared.flush_requested.fetch_add(1, Ordering::Release);
    }

    /// Tell the stream no more audio is coming for now (end of the decoder),
    /// so running dry is expected rather than an underrun.
    pub fn finish(&self) {
        self.shared.input_active.store(false, Ordering::Relaxed);
    }

    /// Frames handed to the device since the last flush. This is the position
    /// source of truth. Reads 0 while a requested flush is still pending.
    pub fn frames_played(&self) -> u64 {
        let requested = self.shared.flush_requested.load(Ordering::Acquire);
        let acked = self.shared.flush_acked.load(Ordering::Acquire);
        if requested != acked {
            return 0;
        }
        self.shared.frames_played.load(Ordering::Relaxed)
    }

    /// True once the pull side has acted on every flush asked for.
    pub fn flush_done(&self) -> bool {
        self.shared.flush_requested.load(Ordering::Acquire)
            == self.shared.flush_acked.load(Ordering::Acquire)
    }

    /// The flag backends use to report a lost device (for tests that need to
    /// simulate one).
    pub fn failure_flag(&self) -> FailureFlag {
        FailureFlag(self.shared.clone())
    }

    /// True once the backend has reported that the device is lost (unplugged,
    /// invalidated, stalled). The stream is dead; the player reopens it.
    pub fn has_failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    /// Time from `write` to sound: what is buffered plus the device's own latency.
    pub fn latency(&self) -> Duration {
        let buffered = self.producer.buffer().capacity() - self.producer.slots();
        let frames = buffered / self.format.channels as usize;
        Duration::from_secs_f64(frames as f64 / self.format.sample_rate as f64)
            + self.device_latency
    }
}
