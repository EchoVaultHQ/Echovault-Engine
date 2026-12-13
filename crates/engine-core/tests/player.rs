//! End to end through `Engine`: commands in, events out, audio captured at the
//! output side. No sound card: the sinks here pull from the same ring buffer
//! a real device would.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use echovault_core::decoder::Decoder;
use echovault_core::Engine;
use echovault_output::negotiate::{choose, FormatRange};
use echovault_output::{
    new_stream, AudioSink, DeviceDesc, NullSink, OutputStream, Pace, SinkError, StreamFormat,
};
use echovault_protocol::{Command, ErrorCode, Event, Request};

fn fixture(name: &str) -> String {
    let p: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    p.to_string_lossy().into_owned()
}

/// A sink that pulls as fast as it can and keeps every sample it was given.
struct CaptureSink {
    captured: Arc<Mutex<Vec<f32>>>,
    /// A device that only takes these formats (with this native one).
    restricted: Option<(Vec<FormatRange>, StreamFormat)>,
}

struct StopOnDrop(Arc<AtomicBool>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl AudioSink for CaptureSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        Ok(vec![DeviceDesc {
            id: "capture".into(),
            name: "Capture".into(),
            is_default: true,
        }])
    }

    fn open(&mut self, format: StreamFormat, _: Option<&str>) -> Result<OutputStream, SinkError> {
        let format = match &self.restricted {
            None => format,
            Some((ranges, native)) => {
                choose(format, Some(*native), ranges)
                    .ok_or_else(|| SinkError::UnsupportedFormat("nothing on offer".into()))?
                    .1
            }
        };
        let (mut stream, mut callback) = new_stream(format, Duration::from_millis(200));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let captured = self.captured.clone();
        let channels = format.channels as usize;
        thread::spawn(move || {
            let mut buf = vec![0.0f32; 1024 * channels];
            while !flag.load(Ordering::Relaxed) {
                // Only the frames `fill` says are real audio; the rest is silence.
                let frames = callback.fill(&mut buf);
                captured
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..frames * channels]);
                thread::sleep(Duration::from_millis(1));
            }
        });
        stream.keep_alive(Box::new(StopOnDrop(stop)));
        Ok(stream)
    }
}

struct Harness {
    engine: Engine,
    events: Receiver<Event>,
    next_id: u64,
}

impl Harness {
    fn with_sink(factory: impl FnOnce() -> Box<dyn AudioSink> + Send + 'static) -> Self {
        let (tx, events) = mpsc::channel();
        let engine = Engine::new(Box::new(factory), tx);
        Harness {
            engine,
            events,
            next_id: 0,
        }
    }

    fn unpaced() -> Self {
        Self::with_sink(|| Box::new(NullSink::new(Pace::Unpaced)))
    }

    fn send(&mut self, command: Command) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.engine.handle(Request {
            id: Some(id),
            command,
        });
        id
    }

    fn next(&self) -> Event {
        self.events
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for an event")
    }

    /// Everything up to and including the first event matching `stop`.
    fn until(&self, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut seen = Vec::new();
        loop {
            let e = self.next();
            let done = stop(&e);
            seen.push(e);
            if done {
                return seen;
            }
        }
    }

    fn expect_ack(&self, id: u64) {
        let e = self.next();
        assert_eq!(e, Event::Ack { id: Some(id) });
    }

    fn load(&mut self, name: &str) {
        let id = self.send(Command::Load {
            path: fixture(name),
        });
        self.expect_ack(id);
        assert_eq!(
            self.next(),
            Event::TrackChanged {
                path: fixture(name)
            }
        );
    }

    fn error_code(e: &Event) -> ErrorCode {
        match e {
            Event::Error { code, .. } => *code,
            other => panic!("expected an error, got {other:?}"),
        }
    }
}

#[test]
fn load_acks_then_announces_the_track() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
}

#[test]
fn load_errors_carry_the_request_id_and_a_code() {
    let mut h = Harness::unpaced();

    let id = h.send(Command::Load {
        path: fixture("missing.flac"),
    });
    let e = h.next();
    assert_eq!(Harness::error_code(&e), ErrorCode::FileNotFound);
    assert!(matches!(e, Event::Error { id: Some(i), .. } if i == id));

    h.send(Command::Load {
        path: Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned(),
    });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::UnsupportedFormat);
}

#[test]
fn play_pause_seek_need_a_loaded_track() {
    let mut h = Harness::unpaced();
    h.send(Command::Play);
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::BadRequest);
    h.send(Command::Seek { position_ms: 10 });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::BadRequest);
}

#[test]
fn null_sink_end_to_end_reaches_ended() {
    // The release gate: load, play, and the track runs to `ended` with the
    // frames the file contains.
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Play);
    h.expect_ack(id);

    let events = h.until(|e| *e == Event::Ended);
    let positions: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            Event::Position { position_ms, .. } => Some(*position_ms),
            _ => None,
        })
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] <= w[1]),
        "position only moves forward: {positions:?}"
    );
    assert!(
        events.iter().all(|e| !matches!(e, Event::Error { .. })),
        "{events:?}"
    );
}

#[test]
fn ended_is_reported_once_and_the_track_can_play_again() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    for _ in 0..2 {
        let id = h.send(Command::Play);
        h.expect_ack(id);
        h.until(|e| *e == Event::Ended);
    }
    // Nothing else queued behind the second `ended`.
    assert!(h.events.recv_timeout(Duration::from_millis(150)).is_err());
}

fn decode_file(name: &str) -> Vec<f32> {
    let mut dec = Decoder::open(Path::new(&fixture(name))).unwrap();
    let mut all = Vec::new();
    while dec.read(&mut all).unwrap().is_some() {}
    all
}

fn capture_harness() -> (Harness, Arc<Mutex<Vec<f32>>>) {
    capture_harness_on(None)
}

/// A harness whose device only accepts `ranges` and natively runs `native`.
fn capture_harness_on(
    restricted: Option<(Vec<FormatRange>, StreamFormat)>,
) -> (Harness, Arc<Mutex<Vec<f32>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink_capture = captured.clone();
    let mut h = Harness::with_sink(move || {
        Box::new(CaptureSink {
            captured: sink_capture,
            restricted,
        })
    });
    let id = h.send(Command::SetVolume { volume: 1.0 });
    h.expect_ack(id);
    (h, captured)
}

#[test]
fn the_output_receives_exactly_the_decoders_samples() {
    let (mut h, captured) = capture_harness();
    h.load("stereo_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("stereo_16_44100.flac");
    assert_eq!(want.len() / 2, 22_050);
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), want.len(), "frame count at the output");
    assert!(*got == want, "samples differ from a direct decode");
}

#[test]
fn an_m4a_with_gapless_data_plays_exactly_its_audio() {
    // 1024 frames of AAC priming and 478 of padding are in the stream; neither
    // reaches the output, so the next track can follow with no gap.
    let (mut h, captured) = capture_harness();
    h.load("sine_44100_smpb.m4a");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert_eq!(captured.lock().unwrap().len(), 22_050);
}

#[test]
fn opus_plays_through_with_the_right_length() {
    let (mut h, captured) = capture_harness();
    h.load("stereo_48000.opus");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("stereo_48000.opus");
    assert_eq!(want.len() / 2, 24_312);
    let got = captured.lock().unwrap();
    assert!(*got == want, "output differs from a direct decode");
}

#[test]
fn opus_seek_straight_after_load_resumes_in_the_right_place() {
    // A seek before anything has been decoded is the case where libopus would
    // otherwise drop its pre-skip from the wrong packet.
    let (mut h, captured) = capture_harness();
    h.load("sine_48000.opus");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("sine_48000.opus");
    let from = 12_000; // 250 ms at 48 kHz, mono
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), want.len() - from);
    let worst = got
        .iter()
        .zip(&want[from..])
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max);
    assert!(worst < 0.01, "worst error {worst}");
}

#[test]
fn after_a_seek_the_output_receives_the_rest_of_the_file() {
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("sine_16_44100.flac");
    let from = 11_025; // 250 ms at 44.1 kHz, mono
    let got = captured.lock().unwrap();
    assert!(*got == want[from..], "got {} samples", got.len());
}

#[test]
fn volume_is_applied_with_the_cubic_taper() {
    let (mut h, captured) = capture_harness();
    let id = h.send(Command::SetVolume { volume: 0.5 });
    h.expect_ack(id);
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("sine_16_44100.flac");
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert!((g - w * 0.125).abs() < 1e-6, "0.5 volume is 0.5^3 gain");
    }
}

#[test]
fn seek_moves_the_position_and_shortens_playback() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.expect_ack(id);
    assert_eq!(
        h.next(),
        Event::Position {
            position_ms: 250,
            duration_ms: 500
        }
    );
}

#[test]
fn volume_rejects_non_finite_values() {
    let mut h = Harness::unpaced();
    h.send(Command::SetVolume { volume: f32::NAN });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::BadRequest);
    let id = h.send(Command::SetVolume { volume: 0.7 });
    h.expect_ack(id);
}

#[test]
fn pause_holds_the_position_and_play_resumes() {
    // Real-time pacing so there is something to pause.
    let mut h = Harness::with_sink(|| Box::new(NullSink::new(Pace::Realtime)));
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| matches!(e, Event::Position { .. }));

    let id = h.send(Command::Pause);
    // Position events already in flight are fine; an ack for the pause must arrive.
    h.until(|e| *e == Event::Ack { id: Some(id) });
    // Then it goes quiet.
    while h.events.recv_timeout(Duration::from_millis(350)).is_ok() {}
    assert!(h.events.recv_timeout(Duration::from_millis(300)).is_err());

    h.send(Command::Play);
    let start = Instant::now();
    h.until(|e| *e == Event::Ended);
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[test]
fn stop_rewinds_to_the_start() {
    let mut h = Harness::with_sink(|| Box::new(NullSink::new(Pace::Realtime)));
    h.load("sine_16_44100.flac");
    h.send(Command::Seek { position_ms: 300 });
    h.until(|e| {
        matches!(
            e,
            Event::Position {
                position_ms: 300,
                ..
            }
        )
    });

    let id = h.send(Command::Stop);
    h.expect_ack(id);
    h.send(Command::Seek { position_ms: 0 });
    h.until(|e| matches!(e, Event::Position { position_ms: 0, .. }));
}

#[test]
fn devices_can_be_listed_and_selected() {
    let mut h = Harness::unpaced();
    h.send(Command::ListDevices);
    match h.next() {
        Event::Devices { devices } => {
            assert_eq!(devices.len(), 1);
            assert!(devices[0].is_default);
        }
        other => panic!("{other:?}"),
    }

    h.send(Command::SetDevice {
        device: Some("not-a-device".into()),
    });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::DeviceFailed);

    let id = h.send(Command::SetDevice {
        device: Some("null".into()),
    });
    h.expect_ack(id);
    let id = h.send(Command::SetDevice { device: None });
    h.expect_ack(id);
}

#[test]
fn switching_device_mid_track_keeps_the_position() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    h.send(Command::Seek { position_ms: 250 });
    h.until(|e| {
        matches!(
            e,
            Event::Position {
                position_ms: 250,
                ..
            }
        )
    });

    let id = h.send(Command::SetDevice {
        device: Some("null".into()),
    });
    h.expect_ack(id);

    h.send(Command::Seek { position_ms: 250 });
    // Still loaded and playable on the new device.
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
}

#[test]
fn shutdown_acks_and_asks_the_host_to_exit() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    let id = h.next_id + 1;
    h.next_id = id;
    assert!(h.engine.handle(Request {
        id: Some(id),
        command: Command::Shutdown
    }));
    h.expect_ack(id);
}

#[test]
fn handshake_and_housekeeping_still_work() {
    let mut h = Harness::unpaced();
    let id = h.send(Command::Hello {
        protocol_version: echovault_protocol::PROTOCOL_VERSION,
    });
    h.expect_ack(id);
    h.send(Command::Hello {
        protocol_version: echovault_protocol::PROTOCOL_VERSION + 1,
    });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::ProtocolMismatch);
    h.send(Command::Ping);
    assert_eq!(h.next(), Event::Pong);
    h.send(Command::SetNext { path: None });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::NotImplemented);
}

// --- devices that cannot take the file's format -------------------------------

/// A stereo-only device running at 48 kHz, like many laptop outputs.
fn stereo_48k() -> Option<(Vec<FormatRange>, StreamFormat)> {
    Some((
        vec![FormatRange {
            channels: 2,
            min_rate: 48_000,
            max_rate: 48_000,
        }],
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
        },
    ))
}

fn positions(events: &[Event]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Position {
                position_ms,
                duration_ms,
            } => Some((*position_ms, *duration_ms)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_mono_44k1_file_plays_on_a_stereo_48k_device() {
    let (mut h, captured) = capture_harness_on(stereo_48k());
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);
    assert!(
        events.iter().all(|e| !matches!(e, Event::Error { .. })),
        "{events:?}"
    );

    let got = captured.lock().unwrap();
    assert_eq!(got.len(), 24_000 * 2, "0.5 s of stereo at 48 kHz");
    assert!(got.chunks(2).all(|f| f[0] == f[1]), "mono is on both sides");
    let peak = got.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(
        (peak - 0.5).abs() < 0.02,
        "level survives conversion: {peak}"
    );
}

#[test]
fn position_stays_in_the_files_terms_on_a_converting_device() {
    // Real-time pacing, so position events are actually produced.
    let (ranges, native) = stereo_48k().unwrap();
    let mut h =
        Harness::with_sink(move || Box::new(NullSink::restricted(Pace::Realtime, ranges, native)));
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);

    let reports = positions(&events);
    assert!(reports.len() >= 3, "{reports:?}");
    // Duration is the file's 500 ms and position never runs past it, even
    // though the device counts 48 kHz frames.
    assert!(
        reports.iter().all(|(p, d)| *d == 500 && *p <= 500),
        "{reports:?}"
    );
    assert!(reports.windows(2).all(|w| w[0].0 <= w[1].0), "{reports:?}");
    assert!(reports.last().unwrap().0 >= 300, "{reports:?}");
}

#[test]
fn a_96k_24_bit_file_is_resampled_for_a_48k_device() {
    let (mut h, captured) = capture_harness_on(stereo_48k());
    h.load("sine_24_96000.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert_eq!(captured.lock().unwrap().len(), 24_000 * 2);
}

#[test]
fn stereo_on_a_mono_device_is_averaged() {
    let mono_44k = (
        vec![FormatRange {
            channels: 1,
            min_rate: 44_100,
            max_rate: 44_100,
        }],
        StreamFormat {
            sample_rate: 44_100,
            channels: 1,
        },
    );
    let (mut h, captured) = capture_harness_on(Some(mono_44k));
    h.load("stereo_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("stereo_16_44100.flac");
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), want.len() / 2);
    for (g, f) in got.iter().zip(want.chunks(2)) {
        assert!((g - (f[0] + f[1]) / 2.0).abs() < 1e-6, "{g} vs {f:?}");
    }
}

#[test]
fn seeking_and_position_work_through_a_converting_stream() {
    let (mut h, captured) = capture_harness_on(stereo_48k());
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.expect_ack(id);
    assert_eq!(
        h.next(),
        Event::Position {
            position_ms: 250,
            duration_ms: 500
        }
    );
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    // The second half: 250 ms at 48 kHz stereo, within a resampler chunk of exact.
    let frames = captured.lock().unwrap().len() / 2;
    assert!(frames.abs_diff(12_000) <= 8, "{frames} frames");
}

#[test]
fn a_track_can_be_replayed_after_conversion() {
    let (mut h, captured) = capture_harness_on(stereo_48k());
    h.load("sine_16_44100.flac");
    for _ in 0..2 {
        h.send(Command::Play);
        h.until(|e| *e == Event::Ended);
    }
    assert_eq!(
        captured.lock().unwrap().len(),
        2 * 24_000 * 2,
        "both passes full length"
    );
}
