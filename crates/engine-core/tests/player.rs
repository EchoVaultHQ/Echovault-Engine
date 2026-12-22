//! End to end through `Engine`: commands in, events out, audio captured at the
//! output side. No sound card: the sinks here pull from the same ring buffer
//! a real device would.

#[path = "common/dsf.rs"]
mod dsf;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use echovault_core::decoder::Decoder;
use echovault_core::Engine;
use echovault_output::negotiate::{choose, ExclusiveFormat, FormatRange};
use echovault_output::{
    new_stream, AudioSink, DeviceDesc, FailureFlag, NullSink, OutputStream, Pace, SinkError,
    StreamFormat,
};
use echovault_protocol::{Command, ErrorCode, Event, OutputInfo, OutputMode, Request};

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
            capabilities: None,
        }])
    }

    fn open_output(
        &mut self,
        request: &echovault_output::OpenRequest<'_>,
    ) -> Result<OutputStream, SinkError> {
        let mut stream = self.open(request.format, request.device)?;
        if request.mode == echovault_output::OutputMode::Exclusive {
            // Pretend to be a 24-bit exclusive device that takes any rate.
            stream.set_detail(echovault_output::StreamDetail {
                mode: echovault_output::OutputMode::Exclusive,
                bit_depth: 24,
                float: false,
                ..Default::default()
            });
        }
        Ok(stream)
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
    /// `output_info` events, set aside so the ordering checks elsewhere can
    /// stay strict about the rest.
    infos: std::cell::RefCell<Vec<OutputInfo>>,
}

impl Harness {
    fn with_sink(factory: impl FnOnce() -> Box<dyn AudioSink> + Send + 'static) -> Self {
        let (tx, events) = mpsc::channel();
        let engine = Engine::new(Box::new(factory), tx);
        Harness {
            engine,
            events,
            next_id: 0,
            infos: Default::default(),
        }
    }

    fn with_sink_idle(
        idle: Duration,
        factory: impl FnOnce() -> Box<dyn AudioSink> + Send + 'static,
    ) -> Self {
        let (tx, events) = mpsc::channel();
        let engine = Engine::with_idle_release(Box::new(factory), tx, idle);
        Harness {
            engine,
            events,
            next_id: 0,
            infos: Default::default(),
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
        loop {
            let e = self
                .events
                .recv_timeout(Duration::from_secs(5))
                .expect("timed out waiting for an event");
            match e {
                Event::OutputInfo(info) => self.infos.borrow_mut().push(info),
                other => return other,
            }
        }
    }

    /// The most recent `output_info` seen so far.
    fn last_info(&self) -> OutputInfo {
        self.infos
            .borrow()
            .last()
            .cloned()
            .expect("no output_info was sent")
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
            replay_gain: None,
            cue: None,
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
        replay_gain: None,
        cue: None,
    });
    let e = h.next();
    assert_eq!(Harness::error_code(&e), ErrorCode::FileNotFound);
    assert!(matches!(e, Event::Error { id: Some(i), .. } if i == id));

    h.send(Command::Load {
        path: Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned(),
        replay_gain: None,
        cue: None,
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
fn alac_and_aiff_reach_the_output_bit_for_bit() {
    for name in [
        "sine_16_44100_alac.m4a",
        "sine_24_48000_alac.m4a",
        "sine_16_44100.aiff",
        "sine_24_48000.aiff",
        "sine_16_44100_alac_smpb.m4a",
    ] {
        let (mut h, captured) = capture_harness();
        h.load(name);
        h.send(Command::Play);
        h.until(|e| *e == Event::Ended);
        let want = decode_file(name);
        assert!(
            *captured.lock().unwrap() == want,
            "{name}: output differs from a direct decode"
        );
    }
}

#[test]
fn wavpack_reaches_the_output_bit_for_bit_and_matches_the_flac() {
    for (wv, flac) in [
        ("sine_16_44100.wv", "sine_16_44100.flac"),
        ("sine_24_48000.wv", "sine_24_48000.flac"),
        ("stereo_16_44100.wv", "stereo_16_44100.flac"),
        ("sine_16_44100_rg.wv", "sine_16_44100.flac"),
    ] {
        let (mut h, captured) = capture_harness();
        h.load(wv);
        h.send(Command::Play);
        h.until(|e| *e == Event::Ended);
        assert!(
            *captured.lock().unwrap() == decode_file(flac),
            "{wv}: output differs from {flac}"
        );
    }
}

#[test]
fn wavpack_joins_gaplessly_and_seeks_in_a_player() {
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.wv");
    h.set_next("sine_16_44100.wv");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert!(gaps.lock().unwrap().is_empty(), "gap at the join");
    let one = decode_file("sine_16_44100.flac");
    assert!(*captured.lock().unwrap() == [one.clone(), one].concat());

    // A seek lands on the exact frame (across the 4410-frame blocks).
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100.wv");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let want = decode_file("sine_16_44100.flac");
    assert!(
        *captured.lock().unwrap() == want[11_025..],
        "seek to 250 ms"
    );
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

// --- gapless ------------------------------------------------------------------

/// A sink that pulls at real-time speed, like a device, and notes every moment
/// the ring ran dry and then recovered once playback was under way: a gap the
/// listener would hear. (A sink that pulls as fast as it can never sees one,
/// because it only keeps real frames.)
struct GapSink {
    captured: Arc<Mutex<Vec<f32>>>,
    /// Index (in frames) into `captured` at which audio resumed after a gap.
    gaps: Arc<Mutex<Vec<usize>>>,
}

impl AudioSink for GapSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        Ok(vec![DeviceDesc {
            id: "gap".into(),
            name: "Gap".into(),
            is_default: true,
            capabilities: None,
        }])
    }

    fn open(&mut self, format: StreamFormat, _: Option<&str>) -> Result<OutputStream, SinkError> {
        let (mut stream, mut callback) = new_stream(format, Duration::from_millis(200));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let captured = self.captured.clone();
        let gaps = self.gaps.clone();
        let channels = format.channels as usize;
        let rate = u64::from(format.sample_rate);
        thread::spawn(move || {
            // 1 ms: a gap shorter than one pull is invisible, and half a second at
            // 44.1 kHz is a whole number of 10 ms pulls.
            let chunk = (rate / 1000) as usize;
            let mut buf = vec![0.0f32; chunk * channels];
            let started = Instant::now();
            let (mut due_total, mut frames_total) = (0u64, 0usize);
            let mut dry = false;
            while !flag.load(Ordering::Relaxed) {
                let due = (started.elapsed().as_secs_f64() * rate as f64) as u64;
                if due < due_total + chunk as u64 {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                due_total += chunk as u64;
                let frames = callback.fill(&mut buf);
                captured
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..frames * channels]);
                // The first 100 ms are the ring filling up, not a gap.
                let warm = frames_total >= (rate / 10) as usize;
                if frames == chunk && dry && warm {
                    gaps.lock().unwrap().push(frames_total);
                }
                dry = frames < chunk;
                frames_total += frames;
            }
        });
        stream.keep_alive(Box::new(StopOnDrop(stop)));
        Ok(stream)
    }
}

type Captured = Arc<Mutex<Vec<f32>>>;
type Gaps = Arc<Mutex<Vec<usize>>>;

fn gap_harness() -> (Harness, Captured, Gaps) {
    let captured: Captured = Arc::default();
    let gaps: Gaps = Arc::default();
    let (c, g) = (captured.clone(), gaps.clone());
    let mut h = Harness::with_sink(move || {
        Box::new(GapSink {
            captured: c,
            gaps: g,
        })
    });
    let id = h.send(Command::SetVolume { volume: 1.0 });
    h.expect_ack(id);
    (h, captured, gaps)
}

impl Harness {
    fn set_next(&mut self, name: &str) {
        let id = self.send(Command::SetNext {
            path: Some(fixture(name)),
            replay_gain: None,
            cue: None,
        });
        // While playing, a position event can arrive before the ack.
        self.until(|e| *e == Event::Ack { id: Some(id) });
    }
}

fn track_changes(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::TrackChanged { path } => Some(path.clone()),
            _ => None,
        })
        .collect()
}

/// Largest jump between neighbouring samples in `samples[from..to]`.
fn max_step(samples: &[f32], from: usize, to: usize) -> f32 {
    samples[from..to]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// 0.5 s of a 440 Hz sine is exactly 220 cycles, so the same file played twice
/// is one continuous tone. Its steepest slope between samples:
const SINE_STEP: f32 = 0.5 * 2.0 * std::f32::consts::PI * 440.0 / 44_100.0;

#[test]
fn lossless_files_join_with_not_one_sample_added_or_lost() {
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.flac");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);

    let one = decode_file("sine_16_44100.flac");
    let got = captured.lock().unwrap();
    assert!(
        *got == [one.clone(), one].concat(),
        "output is not A then B, bit for bit"
    );
    assert!(
        max_step(&got, 0, got.len()) <= SINE_STEP * 1.01,
        "a discontinuity in the tone"
    );
    assert!(
        gaps.lock().unwrap().is_empty(),
        "gaps at {:?}",
        gaps.lock().unwrap()
    );

    // The hand-off is announced once, and `ended` only after it.
    assert_eq!(track_changes(&events), vec![fixture("sine_16_44100.flac")]);
    let changed = events
        .iter()
        .position(|e| matches!(e, Event::TrackChanged { .. }))
        .unwrap();
    assert!(!events[..changed].contains(&Event::Ended));
}

#[test]
fn the_hand_off_is_announced_when_the_device_reaches_it_not_when_it_is_decoded() {
    let (mut h, _captured, _gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.flac");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);

    let before: Vec<u64> = positions(
        &events[..events
            .iter()
            .position(|e| matches!(e, Event::TrackChanged { .. }))
            .unwrap()],
    )
    .iter()
    .map(|p| p.0)
    .collect();
    // Decoding and writing finish within a few ms; the device needs 500 ms.
    assert!(
        before.last().copied().unwrap_or(0) >= 350,
        "track_changed came while the first track was only at {before:?} ms"
    );
    // After the hand-off positions count from the start of the second track.
    let after = positions(
        &events[events
            .iter()
            .position(|e| matches!(e, Event::TrackChanged { .. }))
            .unwrap()..],
    );
    assert!(
        after.first().unwrap().0 < 150,
        "first position after the join: {after:?}"
    );
}

#[test]
fn lossy_and_trimmed_files_join_with_exact_lengths() {
    // Lengths are exact only if the encoder's priming and padding are gone.
    for name in [
        "sine_44100.mp3",
        "sine_44100.ogg",
        "sine_44100_smpb.m4a",
        "sine_44100_elst.m4a",
    ] {
        let (mut h, captured, gaps) = gap_harness();
        h.load(name);
        h.set_next(name);
        h.send(Command::Play);
        h.until(|e| *e == Event::Ended);

        let got = captured.lock().unwrap();
        assert_eq!(got.len(), 44_100, "{name}: frames in A then B");
        // The two files meet near a zero crossing; codec noise allows a little more than one step.
        assert!(
            max_step(&got, 22_050 - 20, 22_050 + 20) <= SINE_STEP + 0.03,
            "{name}: jump at the join {}",
            max_step(&got, 22_050 - 20, 22_050 + 20)
        );
        assert!(
            gaps.lock().unwrap().is_empty(),
            "{name}: gaps at {:?}",
            gaps.lock().unwrap()
        );
    }
}

#[test]
fn a_track_queued_while_the_first_is_playing_still_joins() {
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    // Wait until the first track has been playing for a while, then queue.
    h.until(|e| matches!(e, Event::Position { position_ms, .. } if *position_ms >= 150));
    h.set_next("sine_16_44100.flac");
    let events = h.until(|e| *e == Event::Ended);

    let one = decode_file("sine_16_44100.flac");
    assert!(*captured.lock().unwrap() == [one.clone(), one].concat());
    assert!(
        gaps.lock().unwrap().is_empty(),
        "gaps at {:?}",
        gaps.lock().unwrap()
    );
    assert_eq!(track_changes(&events).len(), 1);
}

#[test]
fn queueing_after_the_first_track_is_fully_buffered_still_joins() {
    // By 300 ms the whole 500 ms track is in the ring and `finish()` was called;
    // a track queued then must still follow with no gap.
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| matches!(e, Event::Position { position_ms, .. } if *position_ms >= 300));
    h.set_next("sine_16_44100.flac");
    let events = h.until(|e| *e == Event::Ended);

    let one = decode_file("sine_16_44100.flac");
    assert!(*captured.lock().unwrap() == [one.clone(), one].concat());
    assert!(
        gaps.lock().unwrap().is_empty(),
        "gaps at {:?}",
        gaps.lock().unwrap()
    );
    assert_eq!(
        track_changes(&events).len(),
        1,
        "no `ended` before the hand-off"
    );
}

#[test]
fn a_different_format_is_converted_to_the_open_stream_with_no_reopen() {
    // A mono 44.1 kHz FLAC, then a stereo 48 kHz Opus file: the stream stays
    // mono 44.1 kHz and the second track is downmixed and resampled to it.
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("stereo_48000.opus");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);

    let got = captured.lock().unwrap();
    // 24312 frames at 48 kHz become 22337 at 44.1 kHz.
    let expected = 22_050 + 22_337;
    assert!(
        got.len().abs_diff(expected) <= 2,
        "{} frames, expected about {expected}",
        got.len()
    );
    assert!(got.iter().all(|s| s.is_finite()));
    assert!(
        gaps.lock().unwrap().is_empty(),
        "gaps at {:?}",
        gaps.lock().unwrap()
    );
    assert_eq!(track_changes(&events), vec![fixture("stereo_48000.opus")]);

    // Position and duration now describe the Opus file (506 ms), not the FLAC.
    let after = positions(
        &events[events
            .iter()
            .position(|e| matches!(e, Event::TrackChanged { .. }))
            .unwrap()..],
    );
    assert!(after.iter().all(|p| p.1 == 506), "{after:?}");
}

#[test]
fn set_next_null_clears_the_queue() {
    let (mut h, captured, _) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.flac");
    let id = h.send(Command::SetNext {
        path: None,
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);
    assert_eq!(captured.lock().unwrap().len(), 22_050);
    assert!(track_changes(&events).is_empty());
}

#[test]
fn load_discards_the_queue() {
    let (mut h, captured, _) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.flac");
    h.load("sine_16_44100.wav");
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);
    assert!(*captured.lock().unwrap() == decode_file("sine_16_44100.wav"));
    assert!(track_changes(&events).is_empty());
}

#[test]
fn set_next_reports_the_same_errors_as_load_and_keeps_playing() {
    let mut h = Harness::unpaced();
    // Nothing loaded yet.
    let id = h.send(Command::SetNext {
        path: Some(fixture("sine_16_44100.flac")),
        replay_gain: None,
        cue: None,
    });
    let e = h.next();
    assert_eq!(Harness::error_code(&e), ErrorCode::BadRequest);
    assert!(matches!(e, Event::Error { id: got, .. } if got == Some(id)));

    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetNext {
        path: Some(fixture("nope.flac")),
        replay_gain: None,
        cue: None,
    });
    let e = h.next();
    assert_eq!(Harness::error_code(&e), ErrorCode::FileNotFound);
    assert!(matches!(e, Event::Error { id: got, .. } if got == Some(id)));

    let not_audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    h.send(Command::SetNext {
        path: Some(not_audio.to_string_lossy().into_owned()),
        replay_gain: None,
        cue: None,
    });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::UnsupportedFormat);

    // The loaded track is unaffected.
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);
    assert!(track_changes(&events).is_empty());
}

#[test]
fn a_seek_restarts_the_queued_track_from_its_beginning() {
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.wav");
    let id = h.send(Command::Seek { position_ms: 250 });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let (a, b) = (
        decode_file("sine_16_44100.flac"),
        decode_file("sine_16_44100.wav"),
    );
    let want = [a[11_025..].to_vec(), b].concat();
    assert!(*captured.lock().unwrap() == want);
    assert!(gaps.lock().unwrap().is_empty());
}

#[test]
fn seeking_again_after_the_queue_has_been_pre_decoded_still_plays_the_whole_queued_track() {
    let (mut h, captured, _) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.wav");
    h.send(Command::Play);
    // By now the queued track has been pre-decoded and part of it written.
    h.until(|e| matches!(e, Event::Position { position_ms, .. } if *position_ms >= 300));
    let id = h.send(Command::Seek { position_ms: 100 });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    h.until(|e| *e == Event::Ended);

    let (a, b) = (
        decode_file("sine_16_44100.flac"),
        decode_file("sine_16_44100.wav"),
    );
    let got = captured.lock().unwrap();
    // Everything played before the seek, then the tail of A from 100 ms, then all of B.
    let tail = [a[4_410..].to_vec(), b].concat();
    assert!(
        got.ends_with(&tail),
        "the end of the output is not A[100 ms..] then B"
    );
}

#[test]
fn switching_device_keeps_the_queued_track() {
    let (mut h, captured, _) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.wav");
    let id = h.send(Command::SetDevice { device: None });
    h.expect_ack(id);
    h.send(Command::Play);
    let events = h.until(|e| *e == Event::Ended);
    let (a, b) = (
        decode_file("sine_16_44100.flac"),
        decode_file("sine_16_44100.wav"),
    );
    assert!(*captured.lock().unwrap() == [a, b].concat());
    assert_eq!(track_changes(&events).len(), 1);
}

#[test]
fn stop_keeps_the_queue_and_play_then_plays_both() {
    let (mut h, captured, _) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.wav");
    let id = h.send(Command::Stop);
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let (a, b) = (
        decode_file("sine_16_44100.flac"),
        decode_file("sine_16_44100.wav"),
    );
    assert!(*captured.lock().unwrap() == [a, b].concat());
}

#[test]
fn a_chain_of_three_tracks_can_be_queued_one_at_a_time() {
    // What the app does: when `track_changed` arrives, queue the one after.
    let (mut h, captured, gaps) = gap_harness();
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.wav");
    h.send(Command::Play);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    h.set_next("sine_16_44100.flac");
    let events = h.until(|e| *e == Event::Ended);

    assert_eq!(captured.lock().unwrap().len(), 3 * 22_050);
    assert!(
        gaps.lock().unwrap().is_empty(),
        "gaps at {:?}",
        gaps.lock().unwrap()
    );
    assert_eq!(track_changes(&events).len(), 1, "the second hand-off");
}

// ---- equaliser ----------------------------------------------------------

/// The exact response, in dB, of a +6 dB peaking filter at 500 Hz (Q 1.4,
/// 44.1 kHz) at 440 Hz, worked out separately with numpy. (+6 dB keeps the
/// 0.5-amplitude test tone under full scale; +12 would clip.)
const EQ_440_AT_500_PLUS_6: f64 = 5.277;

fn eq_gains(band: usize, db: f32) -> Vec<f32> {
    let mut g = vec![0.0; 10];
    g[band] = db;
    g
}

fn rms(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|&s| f64::from(s).powi(2)).sum();
    (sum / samples.len() as f64).sqrt()
}

#[test]
fn a_flat_equaliser_leaves_the_audio_bit_for_bit() {
    let (mut h, captured) = capture_harness();
    let id = h.send(Command::SetEq {
        gains_db: vec![0.0; 10],
    });
    h.expect_ack(id);
    h.load("sine_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert!(*captured.lock().unwrap() == decode_file("sine_16_44100.flac"));
}

#[test]
fn the_equaliser_changes_the_sound_by_the_set_gain() {
    // 440 Hz is inside the 500 Hz band (Q 1.4), so +6 dB there lifts it by
    // 5.277 dB: the magnitude of the RBJ peaking filter at that frequency,
    // worked out separately with numpy. Set after load, before play, to check
    // the order does not matter.
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(4, 6.0),
    });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);

    let want = decode_file("sine_16_44100.flac");
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), want.len());
    // After the 10 ms glide and the filter's settling.
    let db = 20.0 * (rms(&got[8_000..]) / rms(&want[8_000..])).log10();
    assert!(
        (db - EQ_440_AT_500_PLUS_6).abs() < 0.1,
        "lifted by {db:.3} dB"
    );
    // A band elsewhere does nothing to this tone.
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(9, 12.0),
    });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let db = 20.0 * (rms(&captured.lock().unwrap()[8_000..]) / rms(&want[8_000..])).log10();
    assert!(
        db.abs() < 0.2,
        "16 kHz band moved a 440 Hz tone by {db:.3} dB"
    );
}

#[test]
fn the_equaliser_works_on_stereo_and_on_converted_audio() {
    // A stereo 48 kHz Opus file, on a device that only does 44.1 kHz stereo:
    // the filters run on what the device gets (after resampling).
    let (mut h, captured) = capture_harness_on(Some((
        vec![FormatRange {
            channels: 2,
            min_rate: 44_100,
            max_rate: 44_100,
        }],
        StreamFormat {
            sample_rate: 44_100,
            channels: 2,
        },
    )));
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(5, -12.0),
    });
    h.expect_ack(id);
    h.load("stereo_48000.opus");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let got = captured.lock().unwrap();
    assert!(got.iter().all(|s| s.is_finite()));
    assert!(got.len() > 40_000, "{} samples", got.len());
}

#[test]
fn set_eq_needs_ten_finite_gains() {
    let mut h = Harness::unpaced();
    for bad in [vec![], vec![0.0; 9], vec![0.0; 11]] {
        let id = h.send(Command::SetEq { gains_db: bad });
        let e = h.next();
        assert_eq!(Harness::error_code(&e), ErrorCode::BadRequest);
        assert!(matches!(e, Event::Error { id: got, .. } if got == Some(id)));
    }
    let mut nan = vec![0.0; 10];
    nan[3] = f32::NAN;
    h.send(Command::SetEq { gains_db: nan });
    assert_eq!(Harness::error_code(&h.next()), ErrorCode::BadRequest);
    let id = h.send(Command::SetEq {
        gains_db: vec![0.0; 10],
    });
    h.expect_ack(id);
}

#[test]
fn the_equaliser_carries_through_a_gapless_join_without_a_click() {
    // One filter state runs through both tracks, so a sine that continues
    // across the join stays a continuous sine after filtering.
    let (mut h, captured, gaps) = gap_harness();
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(4, 6.0),
    });
    h.expect_ack(id);
    h.load("sine_16_44100.flac");
    h.set_next("sine_16_44100.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert!(gaps.lock().unwrap().is_empty(), "gap at the join");

    let got = captured.lock().unwrap();
    assert_eq!(got.len(), 44_100);
    // Filtering adds gain (about 2x at +6 dB), never a jump at frame 22050.
    let around = max_step(&got, 22_050 - 200, 22_050 + 200);
    let before = max_step(&got, 12_000, 12_400);
    assert!(
        around < before * 1.05,
        "step across the join {around} against {before} elsewhere"
    );
}

#[test]
fn a_new_device_keeps_the_gains() {
    let (mut h, captured) = capture_harness();
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(4, 6.0),
    });
    h.expect_ack(id);
    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetDevice { device: None });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let want = decode_file("sine_16_44100.flac");
    let got = captured.lock().unwrap();
    let db = 20.0 * (rms(&got[8_000..]) / rms(&want[8_000..])).log10();
    assert!(
        (db - EQ_440_AT_500_PLUS_6).abs() < 0.1,
        "lifted by {db:.3} dB"
    );
}

// ---- ReplayGain ---------------------------------------------------------

use echovault_protocol::ReplayGainMode;

fn rg(h: &mut Harness, mode: ReplayGainMode, preamp_db: f32) {
    let id = h.send(Command::SetReplayGain { mode, preamp_db });
    h.expect_ack(id);
}

/// Play `name` to its end and return what the sink got.
fn played_with(name: &str, mode: ReplayGainMode, preamp_db: f32) -> Vec<f32> {
    let (mut h, captured) = capture_harness();
    rg(&mut h, mode, preamp_db);
    h.load(name);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let got = captured.lock().unwrap().clone();
    got
}

fn assert_scaled(got: &[f32], plain: &[f32], gain_db: f32, what: &str) {
    assert_eq!(got.len(), plain.len(), "{what}: length");
    let g = 10f32.powf(gain_db / 20.0);
    let worst = got
        .iter()
        .zip(plain)
        .map(|(a, b)| (a - b * g).abs())
        .fold(0.0, f32::max);
    assert!(worst < 1e-6, "{what}: off by {worst} from {gain_db} dB");
}

#[test]
fn replaygain_off_leaves_a_tagged_file_untouched() {
    let got = played_with("sine_16_44100_rg.flac", ReplayGainMode::Off, 0.0);
    assert!(got == decode_file("sine_16_44100_rg.flac"));
}

#[test]
fn track_and_album_modes_apply_their_own_tag() {
    let plain = decode_file("sine_16_44100_rg.flac");
    let track = played_with("sine_16_44100_rg.flac", ReplayGainMode::Track, 0.0);
    assert_scaled(&track, &plain, -6.5, "track");
    let album = played_with("sine_16_44100_rg.flac", ReplayGainMode::Album, 0.0);
    assert_scaled(&album, &plain, -3.0, "album");
}

#[test]
fn the_preamp_adds_to_the_tagged_gain() {
    let plain = decode_file("sine_16_44100_rg.flac");
    let got = played_with("sine_16_44100_rg.flac", ReplayGainMode::Track, 3.0);
    assert_scaled(&got, &plain, -3.5, "track +3 dB preamp");
}

#[test]
fn an_untagged_file_plays_unchanged_in_every_mode() {
    let plain = decode_file("sine_16_44100.flac");
    for mode in [ReplayGainMode::Track, ReplayGainMode::Album] {
        assert!(
            played_with("sine_16_44100.flac", mode, 6.0) == plain,
            "{mode:?}"
        );
    }
}

#[test]
fn a_stated_peak_stops_the_gain_short_of_clipping() {
    // Tagged +12 dB with a peak of 0.5: only 2.0x (+6.02 dB) is allowed, so the
    // loudest sample ends at exactly full scale.
    let plain = decode_file("sine_16_44100_rg_loud.flac");
    let got = played_with("sine_16_44100_rg_loud.flac", ReplayGainMode::Track, 0.0);
    assert_scaled(&got, &plain, 6.0206, "limited gain");
    let peak = got.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak <= 1.0, "peak {peak}");
    // Album mode with no album tag falls back to the track gain.
    let album = played_with("sine_16_44100_rg_loud.flac", ReplayGainMode::Album, 0.0);
    assert!(album == got);
}

#[test]
fn every_format_applies_its_own_kind_of_tag() {
    for (name, track_db) in [
        ("sine_44100_rg.mp3", -6.5),
        ("sine_44100_rg.ogg", -6.5),
        ("sine_44100_rg.m4a", -6.5),
        // R128_TRACK_GAIN -1536 is -6 dB re -23 LUFS: -1 dB as ReplayGain.
        ("sine_48000_rg.opus", -1.0),
        // An APEv2 tag, as WavPack files carry.
        ("sine_16_44100_rg.wv", -6.5),
    ] {
        let plain = played_with(name, ReplayGainMode::Off, 0.0);
        let got = played_with(name, ReplayGainMode::Track, 0.0);
        assert_scaled(&got, &plain, track_db, name);
    }
}

#[test]
fn replaygain_set_after_load_still_applies_and_a_new_load_picks_up_the_change() {
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100_rg.flac");
    rg(&mut h, ReplayGainMode::Track, 0.0);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let plain = decode_file("sine_16_44100_rg.flac");
    assert_scaled(&captured.lock().unwrap(), &plain, -6.5, "set after load");

    captured.lock().unwrap().clear();
    rg(&mut h, ReplayGainMode::Album, 0.0);
    h.load("sine_16_44100_rg.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert_scaled(
        &captured.lock().unwrap(),
        &plain,
        -3.0,
        "changed, then loaded again",
    );
}

#[test]
fn each_track_of_a_gapless_pair_gets_its_own_gain() {
    // A: -6.5 dB. B: tagged +12 dB, limited to +6.02 by its peak.
    let (mut h, captured, gaps) = gap_harness();
    rg(&mut h, ReplayGainMode::Track, 0.0);
    h.load("sine_16_44100_rg.flac");
    h.set_next("sine_16_44100_rg_loud.flac");
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    assert!(gaps.lock().unwrap().is_empty(), "gap at the join");

    let got = captured.lock().unwrap();
    assert_eq!(got.len(), 44_100);
    assert_scaled(
        &got[..22_050],
        &decode_file("sine_16_44100_rg.flac"),
        -6.5,
        "first",
    );
    assert_scaled(
        &got[22_050..],
        &decode_file("sine_16_44100_rg_loud.flac"),
        6.0206,
        "second",
    );
}

#[test]
fn set_replaygain_needs_a_finite_preamp() {
    let mut h = Harness::unpaced();
    let id = h.send(Command::SetReplayGain {
        mode: ReplayGainMode::Track,
        preamp_db: f32::NAN,
    });
    let e = h.next();
    assert_eq!(Harness::error_code(&e), ErrorCode::BadRequest);
    assert!(matches!(e, Event::Error { id: got, .. } if got == Some(id)));
    // A huge preamp is clamped, not refused.
    rg(&mut h, ReplayGainMode::Track, 1000.0);
}

#[test]
fn boosted_audio_is_clamped_to_full_scale_instead_of_wrapping() {
    // +12 dB at 500 Hz lifts the 0.5-amplitude 440 Hz tone to about 1.6.
    let (mut h, captured) = capture_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetEq {
        gains_db: eq_gains(4, 12.0),
    });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let got = captured.lock().unwrap();
    let peak = got.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert_eq!(
        peak, 1.0,
        "peak {peak}: the tone should reach full scale and stop there"
    );
}

// ---- gain values supplied by the app -----------------------------------

use echovault_protocol::ReplayGainValues;

fn play_loaded_with(
    name: &str,
    values: Option<ReplayGainValues>,
    mode: ReplayGainMode,
) -> Vec<f32> {
    let (mut h, captured) = capture_harness();
    rg(&mut h, mode, 0.0);
    let id = h.send(Command::Load {
        path: fixture(name),
        replay_gain: values,
        cue: None,
    });
    h.expect_ack(id);
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let got = captured.lock().unwrap().clone();
    got
}

#[test]
fn gain_values_from_the_app_level_an_untagged_file() {
    // What a loudness scan stored in the app's database, handed back on load.
    let plain = decode_file("sine_16_44100.flac");
    let got = play_loaded_with(
        "sine_16_44100.flac",
        Some(ReplayGainValues {
            track_gain_db: Some(-6.0),
            ..Default::default()
        }),
        ReplayGainMode::Track,
    );
    assert_scaled(&got, &plain, -6.0, "supplied track gain");
    let got = play_loaded_with(
        "sine_16_44100.flac",
        Some(ReplayGainValues {
            album_gain_db: Some(-9.0),
            ..Default::default()
        }),
        ReplayGainMode::Album,
    );
    assert_scaled(&got, &plain, -9.0, "supplied album gain");
}

#[test]
fn supplied_values_replace_only_the_tags_they_name() {
    // The file says track -6.5, album -3. The app knows a better track gain.
    let plain = decode_file("sine_16_44100_rg.flac");
    let values = Some(ReplayGainValues {
        track_gain_db: Some(-2.0),
        ..Default::default()
    });
    let track = play_loaded_with("sine_16_44100_rg.flac", values, ReplayGainMode::Track);
    assert_scaled(&track, &plain, -2.0, "track from the app");
    let album = play_loaded_with("sine_16_44100_rg.flac", values, ReplayGainMode::Album);
    assert_scaled(&album, &plain, -3.0, "album from the file's tag");
}

#[test]
fn supplied_values_that_make_no_sense_are_ignored() {
    let plain = decode_file("sine_16_44100_rg.flac");
    for bad in [f32::NAN, f32::INFINITY, 99.0, -99.0] {
        let values = Some(ReplayGainValues {
            track_gain_db: Some(bad),
            track_peak: Some(bad),
            ..Default::default()
        });
        let got = play_loaded_with("sine_16_44100_rg.flac", values, ReplayGainMode::Track);
        assert_scaled(&got, &plain, -6.5, &format!("{bad} falls back to the tag"));
    }
}

#[test]
fn a_supplied_peak_limits_a_supplied_boost() {
    // +12 dB, with the peak the scan found (0.5): stops at 2x, like a tag would.
    let plain = decode_file("sine_16_44100.flac");
    let got = play_loaded_with(
        "sine_16_44100.flac",
        Some(ReplayGainValues {
            track_gain_db: Some(12.0),
            track_peak: Some(0.5),
            ..Default::default()
        }),
        ReplayGainMode::Track,
    );
    assert_scaled(&got, &plain, 6.0206, "limited by the supplied peak");
}

#[test]
fn set_next_takes_supplied_values_too() {
    let (mut h, captured, _) = gap_harness();
    rg(&mut h, ReplayGainMode::Track, 0.0);
    h.load("sine_16_44100.flac");
    let id = h.send(Command::SetNext {
        path: Some(fixture("sine_16_44100.flac")),
        replay_gain: Some(ReplayGainValues {
            track_gain_db: Some(-12.0),
            ..Default::default()
        }),
        cue: None,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    h.send(Command::Play);
    h.until(|e| *e == Event::Ended);
    let plain = decode_file("sine_16_44100.flac");
    let got = captured.lock().unwrap();
    assert!(
        got[..22_050] == plain[..],
        "the first track has no tags and no values: unchanged"
    );
    assert_scaled(
        &got[22_050..],
        &plain,
        -12.0,
        "the queued track's supplied gain",
    );
}

fn exclusive_dac() -> Vec<ExclusiveFormat> {
    dac_with_channels(&[1, 2])
}

fn dac_with_channels(channels: &[u16]) -> Vec<ExclusiveFormat> {
    let mut v = Vec::new();
    for rate in [44_100, 48_000, 88_200, 96_000, 192_000] {
        for bits in [16, 24, 32] {
            for &channels in channels {
                v.push(ExclusiveFormat {
                    sample_rate: rate,
                    channels,
                    bits,
                });
            }
        }
    }
    v
}

#[test]
fn shared_mode_reports_what_the_device_runs() {
    let mut h = Harness::unpaced();
    h.load("sine_16_44100.flac");
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Shared);
    assert_eq!((info.sample_rate, info.channels), (44_100, 1));
    assert!(!info.converting);
    assert_eq!(info.fallback_reason, None);
}

#[test]
fn exclusive_opens_at_the_files_own_rate_and_depth() {
    let mut h = Harness::with_sink(|| {
        Box::new(NullSink::new(Pace::Unpaced).with_exclusive(exclusive_dac()))
    });
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.expect_ack(id);
    // A 24-bit 96 kHz file.
    h.load("sine_24_96000.flac");
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Exclusive);
    assert_eq!((info.sample_rate, info.bit_depth), (96_000, 24));
    assert!(!info.float);
    assert!(!info.converting, "{info:?}");
    assert_eq!(info.fallback_reason, None);

    // The next file needs another rate: the stream is reopened for it.
    h.load("sine_16_44100.flac");
    let info = h.last_info();
    assert_eq!((info.sample_rate, info.bit_depth), (44_100, 16));
    assert!(!info.converting, "{info:?}");
}

#[test]
fn exclusive_on_a_stereo_only_device_remixes_a_mono_file_and_says_so() {
    let mut h = Harness::with_sink(|| {
        Box::new(NullSink::new(Pace::Unpaced).with_exclusive(dac_with_channels(&[2])))
    });
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.expect_ack(id);
    h.load("sine_16_44100.flac");
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Exclusive);
    assert_eq!((info.sample_rate, info.channels), (44_100, 2));
    assert!(info.converting, "{info:?}");
}

#[test]
fn exclusive_that_is_refused_falls_back_to_shared_and_says_why() {
    let mut h = Harness::with_sink(|| {
        Box::new(
            NullSink::new(Pace::Unpaced)
                .with_exclusive(exclusive_dac())
                .held_by_another_program(),
        )
    });
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.expect_ack(id);
    h.load("sine_24_48000.flac");
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Shared);
    assert!(
        info.fallback_reason
            .as_deref()
            .unwrap_or("")
            .contains("in use"),
        "{info:?}"
    );
    // And it plays.
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);
}

#[test]
fn a_device_without_an_exclusive_mode_falls_back_too() {
    let mut h = Harness::unpaced();
    h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.next();
    h.load("sine_16_44100.flac");
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Shared);
    assert!(info.fallback_reason.is_some());
}

#[test]
fn switching_mode_with_a_track_loaded_reopens_and_keeps_the_position() {
    let mut h = Harness::with_sink(|| {
        Box::new(NullSink::new(Pace::Unpaced).with_exclusive(exclusive_dac()))
    });
    h.load("sine_24_48000.flac");
    assert_eq!(h.last_info().mode, OutputMode::Shared);
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    let info = h.last_info();
    assert_eq!(info.mode, OutputMode::Exclusive);
    assert_eq!((info.sample_rate, info.bit_depth), (48_000, 24));
    // Back to shared.
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Shared,
        bit_perfect: false,
        dop: false,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    assert_eq!(h.last_info().mode, OutputMode::Shared);
    // The track still plays to the end.
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);
}

#[test]
fn set_output_with_no_track_does_not_leave_a_stale_stream() {
    let mut h = Harness::with_sink(|| {
        Box::new(NullSink::new(Pace::Unpaced).with_exclusive(exclusive_dac()))
    });
    h.load("sine_24_48000.flac");
    h.send(Command::Stop);
    // A failed load leaves nothing loaded but the old stream open.
    h.send(Command::Load {
        path: fixture("missing.flac"),
        replay_gain: None,
        cue: None,
    });
    h.until(|e| matches!(e, Event::Error { .. }));
    let id = h.send(Command::SetOutput {
        device: None,
        mode: OutputMode::Exclusive,
        bit_perfect: false,
        dop: false,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
    // Same format as before; it must still reopen, in the new mode.
    h.load("sine_24_48000.flac");
    assert_eq!(h.last_info().mode, OutputMode::Exclusive);
}

#[test]
fn list_devices_carries_exclusive_capabilities() {
    let mut h = Harness::with_sink(|| {
        Box::new(NullSink::new(Pace::Unpaced).with_exclusive(exclusive_dac()))
    });
    h.send(Command::ListDevices);
    let Event::Devices { devices } = h.next() else {
        panic!("expected devices")
    };
    let caps = devices[0].capabilities.clone().expect("capabilities");
    assert!(caps.exclusive);
    assert_eq!(
        caps.sample_rates,
        vec![44_100, 48_000, 88_200, 96_000, 192_000]
    );
    assert_eq!(caps.bit_depths, vec![16, 24, 32]);
    assert_eq!(caps.max_channels, 2);
}

/// A sink that hands the test the failure flag of every stream it opens, and
/// can be told to refuse the next open.
struct FragileSink {
    inner: NullSink,
    flags: Arc<Mutex<Vec<FailureFlag>>>,
    refuse_next: Arc<AtomicBool>,
}

impl AudioSink for FragileSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        self.inner.devices()
    }

    fn open(
        &mut self,
        format: StreamFormat,
        device: Option<&str>,
    ) -> Result<OutputStream, SinkError> {
        if self.refuse_next.swap(false, Ordering::Relaxed) {
            return Err(SinkError::Backend("device is gone".into()));
        }
        let stream = self.inner.open(format, device)?;
        self.flags.lock().unwrap().push(stream.failure_flag());
        Ok(stream)
    }
}

fn fragile_harness() -> (Harness, Arc<Mutex<Vec<FailureFlag>>>, Arc<AtomicBool>) {
    let flags = Arc::new(Mutex::new(Vec::new()));
    let refuse = Arc::new(AtomicBool::new(false));
    let (f, r) = (flags.clone(), refuse.clone());
    let h = Harness::with_sink(move || {
        Box::new(FragileSink {
            inner: NullSink::new(Pace::Realtime),
            flags: f,
            refuse_next: r,
        })
    });
    (h, flags, refuse)
}

#[test]
fn a_lost_device_is_reopened_and_playback_goes_on() {
    let (mut h, flags, _) = fragile_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Play);
    h.expect_ack(id);
    // Let it play a little, then lose the device.
    h.until(|e| matches!(e, Event::Position { position_ms, .. } if *position_ms >= 100));
    flags.lock().unwrap()[0].set();

    // A second open_output happens, so a second output_info arrives, and the
    // track still plays to its end.
    h.until(|e| *e == Event::Ended);
    assert_eq!(
        flags.lock().unwrap().len(),
        2,
        "the stream was reopened once"
    );
    assert!(h.infos.borrow().len() >= 2);
}

#[test]
fn a_device_that_cannot_be_reopened_stops_playback_with_an_error() {
    let (mut h, flags, refuse) = fragile_harness();
    h.load("sine_16_44100.flac");
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::Position { .. }));
    refuse.store(true, Ordering::Relaxed);
    flags.lock().unwrap()[0].set();
    let events = h.until(|e| matches!(e, Event::Error { .. }));
    let Some(Event::Error { code, .. }) = events.last() else {
        unreachable!()
    };
    assert_eq!(*code, ErrorCode::DeviceFailed);
}

fn bit_perfect_command(h: &mut Harness, mode: OutputMode, bit_perfect: bool) {
    let id = h.send(Command::SetOutput {
        device: None,
        mode,
        bit_perfect,
        dop: false,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
}

/// Set a volume, an equaliser boost and ReplayGain that would all change the
/// samples, then play and capture what reaches the device.
fn play_with_dsp_on(h: &mut Harness, name: &str) {
    let id = h.send(Command::SetVolume { volume: 0.3 });
    h.expect_ack(id);
    let id = h.send(Command::SetEq {
        gains_db: vec![6.0; 10],
    });
    h.expect_ack(id);
    let id = h.send(Command::SetReplayGain {
        mode: echovault_protocol::ReplayGainMode::Track,
        preamp_db: -3.0,
    });
    h.expect_ack(id);
    let id = h.send(Command::Load {
        path: fixture(name),
        replay_gain: Some(echovault_protocol::ReplayGainValues {
            track_gain_db: Some(-4.0),
            ..Default::default()
        }),
        cue: None,
    });
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);
}

#[test]
fn bit_perfect_sends_the_decoded_samples_untouched_whatever_the_dsp_says() {
    let (mut h, captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    play_with_dsp_on(&mut h, "sine_24_48000.flac");
    assert!(h.last_info().bit_perfect, "{:?}", h.last_info());
    let want = decode_file("sine_24_48000.flac");
    let got = captured.lock().unwrap();
    assert!(*got == want, "samples differ from a direct decode");
}

#[test]
fn without_bit_perfect_the_same_settings_change_the_samples() {
    // The control for the test above: the DSP really is active otherwise.
    let (mut h, captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Exclusive, false);
    play_with_dsp_on(&mut h, "sine_24_48000.flac");
    assert!(!h.last_info().bit_perfect);
    let want = decode_file("sine_24_48000.flac");
    assert!(*captured.lock().unwrap() != want);
}

#[test]
fn bit_perfect_is_refused_in_shared_mode_and_says_so() {
    let (mut h, captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Shared, true);
    play_with_dsp_on(&mut h, "sine_24_48000.flac");
    assert!(!h.last_info().bit_perfect);
    let want = decode_file("sine_24_48000.flac");
    assert!(
        *captured.lock().unwrap() != want,
        "DSP stays on in shared mode"
    );
}

#[test]
fn bit_perfect_is_not_claimed_when_the_device_is_shallower_than_the_file() {
    // The capture sink pretends to be 24-bit; a 32-bit float WavPack is deeper.
    let (mut h, _captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    h.load("sine_float_44100.wv");
    assert!(!h.last_info().bit_perfect, "{:?}", h.last_info());
}

#[test]
fn bit_perfect_is_not_claimed_when_the_device_needs_conversion() {
    let (mut h, _captured) = capture_harness_on(Some((
        vec![FormatRange {
            channels: 2,
            min_rate: 48_000,
            max_rate: 48_000,
        }],
        StreamFormat {
            sample_rate: 48_000,
            channels: 2,
        },
    )));
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    h.load("sine_16_44100.flac");
    let info = h.last_info();
    assert!(info.converting && !info.bit_perfect, "{info:?}");
}

#[test]
fn volume_comes_back_when_bit_perfect_is_switched_off() {
    let (mut h, captured) = capture_harness();
    let id = h.send(Command::SetVolume { volume: 0.5 });
    h.expect_ack(id);
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    h.load("sine_24_48000.flac");
    bit_perfect_command(&mut h, OutputMode::Exclusive, false);
    assert!(!h.last_info().bit_perfect);
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);
    let want = decode_file("sine_24_48000.flac");
    let got = captured.lock().unwrap();
    let ratio = got
        .iter()
        .zip(&want)
        .find(|(_, w)| w.abs() > 0.05)
        .map(|(g, w)| g / w)
        .unwrap();
    assert!(
        (ratio - 0.125).abs() < 1e-3,
        "volume 0.5 is gain 0.125, got {ratio}"
    );
}

/// A pretend exclusive device that counts how many of its streams are open.
struct CountingSink {
    inner: NullSink,
    open: Arc<std::sync::atomic::AtomicUsize>,
    opened: Arc<std::sync::atomic::AtomicUsize>,
}

struct CountOnDrop(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AudioSink for CountingSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        self.inner.devices()
    }

    fn open(&mut self, f: StreamFormat, d: Option<&str>) -> Result<OutputStream, SinkError> {
        self.inner.open(f, d)
    }

    fn open_output(
        &mut self,
        r: &echovault_output::OpenRequest<'_>,
    ) -> Result<OutputStream, SinkError> {
        let mut stream = self.inner.open_output(r)?;
        self.open.fetch_add(1, Ordering::Relaxed);
        self.opened.fetch_add(1, Ordering::Relaxed);
        let counter = CountOnDrop(self.open.clone());
        stream.keep_alive(Box::new(counter));
        Ok(stream)
    }
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timed out: {what}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_idle_exclusive_device_is_released_and_reopened_where_it_was() {
    use std::sync::atomic::AtomicUsize;
    let (open, opened) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (o, p) = (open.clone(), opened.clone());
    let mut h = Harness::with_sink_idle(Duration::from_millis(300), move || {
        Box::new(CountingSink {
            inner: NullSink::new(Pace::Realtime).with_exclusive(exclusive_dac()),
            open: o,
            opened: p,
        })
    });
    bit_perfect_command(&mut h, OutputMode::Exclusive, false);
    h.load("sine_24_48000.flac");
    assert_eq!(open.load(Ordering::Relaxed), 1);

    // Play a bit, pause, and the device is let go after the idle time.
    let id = h.send(Command::Play);
    h.expect_ack(id);
    let paused_at = match h
        .until(|e| matches!(e, Event::Position { position_ms, .. } if *position_ms >= 100))
        .last()
    {
        Some(Event::Position { position_ms, .. }) => *position_ms,
        _ => unreachable!(),
    };
    let id = h.send(Command::Pause);
    h.until(|e| *e == Event::Ack { id: Some(id) });
    wait_until("the idle device is released", || {
        open.load(Ordering::Relaxed) == 0
    });

    // Seeking nowhere in particular: play again reopens and finishes the track.
    let id = h.send(Command::Play);
    h.until(|e| *e == Event::Ack { id: Some(id) });
    assert_eq!(opened.load(Ordering::Relaxed), 2, "reopened once");
    let events = h.until(|e| *e == Event::Ended);
    let first = events.iter().find_map(|e| match e {
        Event::Position { position_ms, .. } => Some(*position_ms),
        _ => None,
    });
    if let Some(first) = first {
        assert!(
            first + 60 >= paused_at,
            "resumed at {first} ms, paused at {paused_at} ms"
        );
    }
}

#[test]
fn a_shared_device_is_never_released_when_idle() {
    let mut h = Harness::with_sink_idle(Duration::from_millis(100), || {
        Box::new(NullSink::new(Pace::Unpaced))
    });
    h.load("sine_16_44100.flac");
    thread::sleep(Duration::from_millis(800));
    h.send(Command::Seek { position_ms: 10 });
    // No second output_info: the stream was never reopened.
    h.next();
    assert_eq!(h.infos.borrow().len(), 1);
}

#[test]
fn bit_perfect_is_not_claimed_for_dsd_converted_to_pcm() {
    let path = dsf::Dsf::new(2_822_400, &[1_000.0], 0.1).write("player.dsf");
    let (mut h, _captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    let id = h.send(Command::Load {
        path: path.to_string_lossy().into_owned(),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    let info = h.last_info();
    assert_eq!(info.sample_rate, 176_400);
    assert!(!info.bit_perfect, "{info:?}");
}

#[test]
fn dsd_queued_behind_a_bit_perfect_track_is_still_processed() {
    // A 24-bit mono WAV at the rate DSD converts to, so the join needs no
    // resampling and only the source being DSD tells the two apart.
    let data = vec![0u8; 3 * 17_640];
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for v in [16u32, 0x0001_0001, 176_400, 3 * 176_400, 0x0018_0003] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    let first = dsf::write_bytes("join.wav", &wav);
    let second = dsf::Dsf::new(2_822_400, &[1_000.0], 0.1).write("join.dsf");

    let (mut h, captured) = capture_harness();
    bit_perfect_command(&mut h, OutputMode::Exclusive, true);
    let id = h.send(Command::SetEq {
        gains_db: vec![6.0; 10],
    });
    h.expect_ack(id);
    let id = h.send(Command::Load {
        path: first.to_string_lossy().into_owned(),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    assert!(h.last_info().bit_perfect);
    let id = h.send(Command::SetNext {
        path: Some(second.to_string_lossy().into_owned()),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);

    let mut plain = Vec::new();
    let mut decoder = Decoder::open(&second).unwrap();
    while decoder.read(&mut plain).unwrap().is_some() {}
    let got = captured.lock().unwrap();
    assert_eq!(got.len(), 17_640 + plain.len());
    assert!(
        got[17_640..] != plain[..],
        "the equaliser must apply to DSD"
    );
}

/// The 24-bit words a capture holds.
fn words(captured: &[f32]) -> Vec<u32> {
    captured
        .iter()
        .map(|&s| ((s * 8_388_608.0) as i32 as u32) & 0x00FF_FFFF)
        .collect()
}

/// What a mono, LSB-first DSF should look like packed as DoP (without the
/// alternating markers): two DSD bytes per frame, earliest bit highest.
fn dop_payload(file: &dsf::Dsf) -> Vec<u32> {
    let bytes = file.bytes();
    bytes[92..92 + (file.samples / 8) as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u32::from(b[0].reverse_bits()) << 8 | u32::from(b[1].reverse_bits()))
        .collect()
}

fn assert_dop(words: &[u32], payload: &[u32]) {
    assert_eq!(words.len(), payload.len());
    for (i, (&word, &want)) in words.iter().zip(payload).enumerate() {
        assert_eq!(word & 0xFFFF, want, "payload of frame {i}");
        assert!(matches!(word >> 16, 0x05 | 0xFA), "marker of frame {i}");
        if i > 0 {
            assert_ne!(word >> 16, words[i - 1] >> 16, "markers alternate at {i}");
        }
    }
}

fn set_dop(h: &mut Harness, mode: OutputMode) {
    let id = h.send(Command::SetOutput {
        device: None,
        mode,
        bit_perfect: false,
        dop: true,
    });
    h.until(|e| *e == Event::Ack { id: Some(id) });
}

fn load_path(h: &mut Harness, path: &Path) {
    let id = h.send(Command::Load {
        path: path.to_string_lossy().into_owned(),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
}

fn play_to_end(h: &mut Harness) {
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| *e == Event::Ended);
}

#[test]
fn dop_sends_the_dsd_bits_untouched_whatever_the_volume_says() {
    for (rate, pcm_rate) in [(2_822_400, 176_400), (5_644_800, 352_800)] {
        let file = dsf::Dsf::new(rate, &[1_000.0], 0.05);
        let path = file.write(&format!("dop-{rate}.dsf"));
        let (mut h, captured) = capture_harness();
        set_dop(&mut h, OutputMode::Exclusive);
        let id = h.send(Command::SetVolume { volume: 0.3 });
        h.expect_ack(id);
        let id = h.send(Command::SetEq {
            gains_db: vec![6.0; 10],
        });
        h.expect_ack(id);
        load_path(&mut h, &path);
        let info = h.last_info();
        assert!(info.dop && info.bit_perfect, "{info:?}");
        assert_eq!(info.sample_rate, pcm_rate);
        play_to_end(&mut h);
        assert_dop(&words(&captured.lock().unwrap()), &dop_payload(&file));
    }
}

#[test]
fn dop_in_shared_mode_converts_to_pcm_instead() {
    let path = dsf::Dsf::new(2_822_400, &[1_000.0], 0.05).write("dop-shared.dsf");
    let (mut h, _captured) = capture_harness();
    set_dop(&mut h, OutputMode::Shared);
    load_path(&mut h, &path);
    assert!(!h.last_info().dop, "{:?}", h.last_info());
}

#[test]
fn dop_falls_back_to_pcm_when_the_device_cannot_run_the_rate() {
    let path = dsf::Dsf::new(2_822_400, &[1_000.0], 0.05).write("dop-48k.dsf");
    let (mut h, _captured) = capture_harness_on(Some((
        vec![FormatRange {
            channels: 1,
            min_rate: 48_000,
            max_rate: 48_000,
        }],
        StreamFormat {
            sample_rate: 48_000,
            channels: 1,
        },
    )));
    set_dop(&mut h, OutputMode::Exclusive);
    load_path(&mut h, &path);
    let info = h.last_info();
    assert!(!info.dop && !info.bit_perfect, "{info:?}");
    assert_eq!(info.sample_rate, 48_000);
    play_to_end(&mut h);
}

#[test]
fn two_dop_tracks_join_with_unbroken_markers() {
    // 4_410 bytes of DSD is 2_205 frames: an odd count, so a marker sequence
    // restarted per track would repeat one at the join.
    let mut file = dsf::Dsf::new(2_822_400, &[1_000.0], 0.0);
    file.samples = 4_410 * 8;
    let (first, second) = (file.write("join-a.dsf"), file.write("join-b.dsf"));
    let (mut h, captured) = capture_harness();
    set_dop(&mut h, OutputMode::Exclusive);
    load_path(&mut h, &first);
    let id = h.send(Command::SetNext {
        path: Some(second.to_string_lossy().into_owned()),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    play_to_end(&mut h);
    let mut payload = dop_payload(&file);
    payload.extend(dop_payload(&file));
    assert_dop(&words(&captured.lock().unwrap()), &payload);
}

#[test]
fn a_pcm_track_queued_after_a_dop_one_reopens_the_device() {
    let file = dsf::Dsf::new(2_822_400, &[1_000.0], 0.05);
    let (mut h, captured) = capture_harness();
    set_dop(&mut h, OutputMode::Exclusive);
    load_path(&mut h, &file.write("then-pcm.dsf"));
    let id = h.send(Command::SetNext {
        path: Some(fixture("sine_24_48000.flac")),
        replay_gain: None,
        cue: None,
    });
    h.expect_ack(id);
    let id = h.send(Command::Play);
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    let info = h.last_info();
    assert!(!info.dop, "{info:?}");
    assert_eq!(info.sample_rate, 48_000);
    h.until(|e| *e == Event::Ended);

    let got = captured.lock().unwrap();
    let dsd = dop_payload(&file).len();
    assert_dop(&words(&got[..dsd]), &dop_payload(&file));
    assert!(got[dsd..] == decode_file("sine_24_48000.flac")[..]);
}

#[test]
fn two_cue_ranges_of_one_file_join_into_the_whole_file() {
    let path = fixture("stereo_16_44100.flac");
    let (mut h, captured) = capture_harness();
    let id = h.send(Command::Load {
        path: path.clone(),
        replay_gain: None,
        cue: Some(echovault_protocol::CueRange {
            start: 0,
            end: Some(20),
        }),
    });
    h.expect_ack(id);
    h.until(|e| matches!(e, Event::TrackChanged { .. }));
    let id = h.send(Command::SetNext {
        path: Some(path),
        replay_gain: None,
        cue: Some(echovault_protocol::CueRange {
            start: 20,
            end: None,
        }),
    });
    h.expect_ack(id);
    play_to_end(&mut h);
    assert!(*captured.lock().unwrap() == decode_file("stereo_16_44100.flac"));
}

fn set_spectrum(h: &mut Harness, bands: u32) {
    let id = h.send(Command::SetSpectrum { bands });
    h.expect_ack(id);
}

/// Play the loaded track to its end and return the spectrum events seen.
fn spectra_while_playing(h: &mut Harness) -> Vec<Vec<f32>> {
    let id = h.send(Command::Play);
    h.expect_ack(id);
    let mut seen = Vec::new();
    loop {
        match h.next() {
            Event::Spectrum { bands } => seen.push(bands),
            Event::Ended => return seen,
            _ => {}
        }
    }
}

#[test]
fn the_spectrum_shows_the_tone_that_is_playing() {
    let mut h = Harness::with_sink(|| Box::new(NullSink::new(Pace::Realtime)));
    set_spectrum(&mut h, 16);
    h.load("sine_16_44100.flac");
    let seen = spectra_while_playing(&mut h);
    // Half a second at about 30 a second.
    assert!((8..=20).contains(&seen.len()), "{}", seen.len());
    let middle = &seen[seen.len() / 2];
    assert_eq!(middle.len(), 16);
    // Bands run from 30 Hz to 16 kHz on a log scale: 440 Hz is in the seventh.
    let loudest = (0..16).max_by(|&a, &b| middle[a].total_cmp(&middle[b]));
    assert_eq!(loudest, Some(6), "{middle:?}");
    // The fixture is a sine of amplitude 0.5, which is -6 dB.
    assert!((middle[6] + 6.0).abs() < 1.5, "{middle:?}");
    assert!(middle[15] < -60.0, "{middle:?}");
}

#[test]
fn no_spectrum_is_sent_unless_asked_for() {
    let mut h = Harness::with_sink(|| Box::new(NullSink::new(Pace::Realtime)));
    set_spectrum(&mut h, 16);
    set_spectrum(&mut h, 0);
    h.load("sine_16_44100.flac");
    assert!(spectra_while_playing(&mut h).is_empty());
}
