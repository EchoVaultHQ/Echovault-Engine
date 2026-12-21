use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::negotiate::{choose, choose_exclusive, ExclusiveFormat, FormatRange};
use crate::{
    new_stream, AudioSink, DeviceCapabilities, DeviceDesc, OpenRequest, OutputCallback, OutputMode,
    OutputStream, SinkError, StreamDetail, StreamFormat,
};

pub const NULL_DEVICE_ID: &str = "null";

/// How fast the null device consumes audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// At the stream's sample rate, like a real device. For `--null-output`.
    Realtime,
    /// As fast as the producer supplies it. Keeps tests quick.
    Unpaced,
}

/// A sink that plays nowhere. It drives the same ring buffer and pull code as
/// a real device, so the player behaves identically, with no sound card.
pub struct NullSink {
    pace: Pace,
    /// `None` accepts any format as is, like an ideal device.
    ranges: Option<Vec<FormatRange>>,
    default_format: Option<StreamFormat>,
    /// What the pretend device accepts exclusively; `None` has no such mode.
    exclusive: Option<Vec<ExclusiveFormat>>,
    /// Pretend another program holds the device, so exclusive is refused.
    held: bool,
}

impl NullSink {
    pub fn new(pace: Pace) -> Self {
        NullSink {
            pace,
            ranges: None,
            default_format: None,
            exclusive: None,
            held: false,
        }
    }

    /// Make this a device with an exclusive mode that takes `formats`. For
    /// testing the player's exclusive handling without a driver.
    pub fn with_exclusive(mut self, formats: Vec<ExclusiveFormat>) -> Self {
        self.exclusive = Some(formats);
        self
    }

    /// Refuse exclusive access, as when another program holds the device.
    pub fn held_by_another_program(mut self) -> Self {
        self.held = true;
        self
    }

    /// Behave like a device that only takes `ranges`, with `default_format`
    /// as its native format. For testing format conversion without hardware.
    pub fn restricted(pace: Pace, ranges: Vec<FormatRange>, default_format: StreamFormat) -> Self {
        NullSink {
            pace,
            ranges: Some(ranges),
            default_format: Some(default_format),
            exclusive: None,
            held: false,
        }
    }
}

struct Drain {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Drain {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(mut callback: OutputCallback, format: StreamFormat, pace: Pace, stop: Arc<AtomicBool>) {
    // 10 ms per pull when paced; a bigger bite when unpaced.
    let frames = match pace {
        Pace::Realtime => (format.sample_rate / 100).max(1) as usize,
        Pace::Unpaced => 4096,
    };
    let mut buf = vec![0.0f32; frames * format.channels as usize];
    let step = Duration::from_secs_f64(frames as f64 / format.sample_rate as f64);
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let _ = callback.fill(&mut buf);
        match pace {
            Pace::Realtime => {
                next += step;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else {
                    next = now; // fell behind (suspended); don't try to catch up
                }
            }
            Pace::Unpaced => thread::sleep(Duration::from_millis(1)),
        }
    }
}

impl AudioSink for NullSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        Ok(vec![DeviceDesc {
            id: NULL_DEVICE_ID.into(),
            name: "Null output".into(),
            is_default: true,
            capabilities: self.exclusive.as_ref().map(|formats| {
                let mut rates: Vec<u32> = formats.iter().map(|f| f.sample_rate).collect();
                rates.sort_unstable();
                rates.dedup();
                let mut depths: Vec<u16> = formats.iter().map(|f| f.bits).collect();
                depths.sort_unstable();
                depths.dedup();
                DeviceCapabilities {
                    exclusive: !self.held,
                    sample_rates: rates,
                    bit_depths: depths,
                    max_channels: formats.iter().map(|f| f.channels).max().unwrap_or(0),
                }
            }),
        }])
    }

    fn open_output(&mut self, request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
        if request.mode == OutputMode::Shared {
            return self.open(request.format, request.device);
        }
        match request.device {
            None | Some(NULL_DEVICE_ID) => {}
            Some(other) => return Err(SinkError::DeviceNotFound(other.to_string())),
        }
        let Some(offered) = &self.exclusive else {
            return Err(SinkError::ExclusiveUnavailable(
                "the null device has no exclusive mode".into(),
            ));
        };
        if self.held {
            return Err(SinkError::ExclusiveUnavailable(
                "the device is in use by another program".into(),
            ));
        }
        let chosen = choose_exclusive(request.format, request.bit_depth, offered)
            .ok_or_else(|| SinkError::ExclusiveUnavailable("no format on offer".into()))?;
        let mut stream = self.start(StreamFormat {
            sample_rate: chosen.sample_rate,
            channels: chosen.channels,
        })?;
        stream.set_detail(StreamDetail {
            device: Some(NULL_DEVICE_ID.into()),
            device_name: "Null output".into(),
            mode: OutputMode::Exclusive,
            bit_depth: chosen.bits,
            float: false,
            fallback_reason: None,
        });
        Ok(stream)
    }

    fn open(
        &mut self,
        format: StreamFormat,
        device: Option<&str>,
    ) -> Result<OutputStream, SinkError> {
        match device {
            None | Some(NULL_DEVICE_ID) => {}
            Some(other) => return Err(SinkError::DeviceNotFound(other.to_string())),
        }
        let format = match &self.ranges {
            None => format,
            Some(ranges) => {
                choose(format, self.default_format, ranges)
                    .ok_or_else(|| {
                        SinkError::UnsupportedFormat("null device offers no formats".into())
                    })?
                    .1
            }
        };
        let mut stream = self.start(format)?;
        stream.set_detail(StreamDetail {
            device: Some(NULL_DEVICE_ID.into()),
            device_name: "Null output".into(),
            ..StreamDetail::default()
        });
        Ok(stream)
    }
}

impl NullSink {
    /// Open the drain thread for `format`.
    fn start(&self, format: StreamFormat) -> Result<OutputStream, SinkError> {
        let (mut stream, callback) = new_stream(format, Duration::from_millis(500));
        let stop = Arc::new(AtomicBool::new(false));
        let pace = self.pace;
        let thread = {
            let stop = stop.clone();
            thread::Builder::new()
                .name("null-sink".into())
                .spawn(move || run(callback, format, pace, stop))
                .map_err(|e| SinkError::Backend(e.to_string()))?
        };
        stream.keep_alive(Box::new(Drain {
            stop,
            thread: Some(thread),
        }));
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: StreamFormat = StreamFormat {
        sample_rate: 48_000,
        channels: 2,
    };

    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn plays_what_was_written_and_counts_frames() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        stream.set_playing(true);
        let samples = vec![0.25f32; 4800 * 2]; // 100 ms
        assert_eq!(stream.write(&samples), samples.len());
        stream.finish();
        wait_until(|| stream.frames_played() == 4800);
    }

    #[test]
    fn paused_stream_consumes_nothing() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        stream.write(&vec![0.0; 960]);
        thread::sleep(Duration::from_millis(30));
        assert_eq!(stream.frames_played(), 0);
        stream.set_playing(true);
        wait_until(|| stream.frames_played() == 480);
    }

    #[test]
    fn write_never_blocks_and_reports_a_full_ring() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        // Paused, so nothing drains: 500 ms of stereo is the capacity.
        let big = vec![0.0f32; 48_000 * 2];
        let taken = stream.write(&big);
        assert_eq!(taken, 24_000 * 2);
        assert_eq!(stream.write(&big), 0);
    }

    #[test]
    fn write_takes_whole_frames_only() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        assert_eq!(stream.write(&[0.0; 7]), 6);
    }

    #[test]
    fn flush_drops_buffered_audio_and_resets_the_position() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        stream.write(&vec![0.0; 9600]);
        stream.set_playing(true);
        wait_until(|| stream.frames_played() == 4800);
        stream.write(&vec![0.0; 9600]);
        stream.set_playing(false);
        stream.flush();
        assert_eq!(
            stream.frames_played(),
            0,
            "reads 0 while the flush is pending"
        );
        wait_until(|| stream.flush_done());
        assert_eq!(stream.frames_played(), 0);
        assert_eq!(stream.free_samples(), 24_000 * 2, "ring is empty again");
    }

    #[test]
    fn running_dry_while_input_is_expected_counts_an_underrun() {
        let mut stream = NullSink::new(Pace::Unpaced).open(FORMAT, None).unwrap();
        stream.set_playing(true);
        stream.write(&[0.0; 96]);
        wait_until(|| stream.underruns() > 0);
    }

    #[test]
    fn gain_scales_the_output() {
        let (mut stream, mut cb) = new_stream(FORMAT, Duration::from_millis(100));
        stream.set_playing(true);
        stream.set_gain(0.5);
        stream.write(&[1.0; 8]);
        let mut out = [0.0f32; 8];
        assert_eq!(cb.fill(&mut out), 4);
        assert_eq!(out, [0.5; 8]);
    }

    #[test]
    fn a_gain_change_ramps_instead_of_jumping() {
        let (mut stream, mut cb) = new_stream(FORMAT, Duration::from_millis(100));
        stream.set_playing(true);
        stream.write(&[1.0; 4]);
        let mut out = [0.0f32; 4];
        cb.fill(&mut out);
        assert_eq!(out, [1.0; 4], "the first gain applies at once");
        stream.set_gain(0.0);
        stream.write(&vec![1.0; 2400]);
        let mut out = vec![0.0f32; 2400];
        assert_eq!(cb.fill(&mut out), 1200);
        assert!(out[0] > 0.99, "starts from the old gain: {}", out[0]);
        assert!(
            out.windows(2).all(|w| w[1] <= w[0]),
            "falls without a step back up"
        );
        assert!(
            out.windows(2).all(|w| w[0] - w[1] < 0.01),
            "no single step is audible as a click"
        );
        assert_eq!(out[2399], 0.0, "ends fully muted");
    }

    #[test]
    fn a_restricted_device_opens_the_closest_format() {
        let ranges = vec![FormatRange {
            channels: 2,
            min_rate: 48_000,
            max_rate: 48_000,
        }];
        let native = StreamFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        let mut sink = NullSink::restricted(Pace::Unpaced, ranges, native);
        let mono_44k = StreamFormat {
            sample_rate: 44_100,
            channels: 1,
        };
        assert_eq!(sink.open(mono_44k, None).unwrap().format(), native);
    }

    #[test]
    fn unknown_device_is_an_error() {
        let err = NullSink::new(Pace::Unpaced)
            .open(FORMAT, Some("nope"))
            .err();
        assert_eq!(err, Some(SinkError::DeviceNotFound("nope".into())));
    }
}
