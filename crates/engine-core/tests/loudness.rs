//! Loudness scans against signals whose loudness is known from the standard.
//!
//! EBU TECH 3341 test case 1: a stereo 1 kHz sine at -23 dBFS reads -23.0 LUFS
//! (±0.1). Every file here is generated: 16-bit PCM WAVs in the temp directory.

use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use echovault_core::loudness::{album, measure, Measured};
use echovault_core::Engine;
use echovault_output::{NullSink, Pace};
use echovault_protocol::{Command, ErrorCode, Event, Request};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A WAV of `secs` of 997 Hz at `dbfs` (peak), the same in every channel.
/// 997 Hz rather than 1000, as the standard's own test signals use, so that the
/// tone does not line up with the sample grid.
fn wav(name: &str, rate: u32, channels: u16, secs: f64, dbfs: f64) -> PathBuf {
    let amp = 10f64.powf(dbfs / 20.0);
    let frames = (secs * f64::from(rate)) as usize;
    let mut data = Vec::with_capacity(frames * usize::from(channels) * 2);
    for n in 0..frames {
        let v = if dbfs.is_finite() {
            (amp * (2.0 * PI * 997.0 * n as f64 / f64::from(rate)).sin() * 32767.0).round() as i16
        } else {
            0
        };
        for _ in 0..channels {
            data.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    let dir = std::env::temp_dir().join("echovault-loudness-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, out).unwrap();
    path
}

fn scan(path: &Path) -> Measured {
    measure(path, &AtomicBool::new(false)).expect("measure")
}

fn lufs(path: &Path) -> f64 {
    scan(path).loudness().expect("loudness").integrated_lufs
}

#[test]
fn ebu_tech_3341_case_1_reads_minus_23_lufs() {
    for rate in [48_000, 44_100, 96_000] {
        let l = lufs(&wav(&format!("c1_{rate}.wav"), rate, 2, 20.0, -23.0));
        assert!((l + 23.0).abs() < 0.1, "{rate} Hz: {l:.3} LUFS");
    }
}

#[test]
fn ten_db_louder_reads_ten_lu_higher() {
    let quiet = lufs(&wav("q.wav", 48_000, 2, 20.0, -33.0));
    let mid = lufs(&wav("m.wav", 48_000, 2, 20.0, -23.0));
    let loud = lufs(&wav("l.wav", 48_000, 2, 20.0, -13.0));
    assert!((mid - quiet - 10.0).abs() < 0.05, "{quiet:.3} {mid:.3}");
    assert!((loud - mid - 10.0).abs() < 0.05, "{mid:.3} {loud:.3}");
}

#[test]
fn a_mono_file_measures_as_the_two_speakers_it_plays_from() {
    // Played through both speakers, a mono -23 dBFS tone sounds like the stereo
    // one: -23 LUFS. Counted as one centre channel it would read 3 LU lower.
    let l = lufs(&wav("mono.wav", 48_000, 1, 20.0, -23.0));
    assert!((l + 23.0).abs() < 0.1, "{l:.3} LUFS");
}

#[test]
fn the_replaygain_gain_is_the_distance_to_minus_18_lufs() {
    let l = scan(&wav("g.wav", 48_000, 2, 20.0, -23.0))
        .loudness()
        .unwrap();
    assert!(
        (l.replaygain_gain_db - 5.0).abs() < 0.1,
        "{}",
        l.replaygain_gain_db
    );
    let l = scan(&wav("g2.wav", 48_000, 2, 20.0, -10.0))
        .loudness()
        .unwrap();
    assert!(
        (l.replaygain_gain_db + 8.0).abs() < 0.1,
        "{}",
        l.replaygain_gain_db
    );
}

#[test]
fn peaks_and_length_are_reported() {
    let l = scan(&wav("p.wav", 48_000, 2, 20.0, -6.0))
        .loudness()
        .unwrap();
    let want = 10f64.powf(-6.0 / 20.0);
    assert!(
        (l.sample_peak - want).abs() < 0.001,
        "sample peak {}",
        l.sample_peak
    );
    // A true peak is at least the sample peak, and for a plain sine close to it.
    assert!(l.true_peak >= l.sample_peak - 1e-9);
    assert!(l.true_peak < want * 1.05, "true peak {}", l.true_peak);
    assert_eq!(l.duration_ms, 20_000);
}

#[test]
fn a_steady_tone_has_no_loudness_range() {
    let l = scan(&wav("lra.wav", 48_000, 2, 30.0, -23.0))
        .loudness()
        .unwrap();
    assert!(l.loudness_range_lu < 0.1, "LRA {}", l.loudness_range_lu);
}

#[test]
fn silence_and_very_short_files_have_no_loudness() {
    let silent = scan(&wav("silent.wav", 48_000, 2, 5.0, f64::NEG_INFINITY));
    let why = silent.loudness().unwrap_err();
    assert!(why.contains("no measurable loudness"), "{why}");
    let short = scan(&wav("short.wav", 48_000, 2, 0.3, -20.0));
    assert!(
        short.loudness().is_err(),
        "0.3 s is shorter than one gating block"
    );
}

#[test]
fn an_album_is_gated_over_all_its_blocks_not_averaged() {
    let loud = scan(&wav("al_a.wav", 48_000, 2, 20.0, -23.0));
    // 10 LU below the album's mean is the relative gate. A track at -33 is
    // above it (the mean of -23 and -33 is about -25.6, so the gate is -35.6),
    // so it counts, and the album reads -25.6 rather than the average -28.
    let quiet = scan(&wav("al_b.wav", 48_000, 2, 20.0, -33.0));
    let a = album(&[&loud, &quiet]).unwrap();
    assert!(
        (a.integrated_lufs + 25.6).abs() < 0.15,
        "{:.3}",
        a.integrated_lufs
    );

    // A track at -40 falls below the gate and does not count at all.
    let very_quiet = scan(&wav("al_c.wav", 48_000, 2, 20.0, -40.0));
    let a = album(&[&loud, &very_quiet]).unwrap();
    assert!(
        (a.integrated_lufs + 23.0).abs() < 0.15,
        "{:.3}",
        a.integrated_lufs
    );
    assert!((a.replaygain_gain_db - 5.0).abs() < 0.15);
    // The album's peak is the highest of its tracks'.
    let tp = |m: &Measured| m.loudness().unwrap().true_peak;
    assert!((a.peak - tp(&loud).max(tp(&very_quiet))).abs() < 1e-9);
    assert!(album(&[]).is_none());
}

#[test]
fn every_format_can_be_scanned() {
    // 0.5 s of a 0.5-amplitude 440 Hz tone, mono: about -6 LUFS in every format.
    for name in [
        "sine_16_44100.flac",
        "sine_24_96000.flac",
        "sine_16_44100.wav",
        "sine_16_44100.aiff",
        "sine_16_44100_alac.m4a",
        "sine_16_44100.wv",
        "sine_24_48000.wv",
        "stereo_16_44100.wv",
        "sine_float_44100.wv",
        "sine_44100.mp3",
        "sine_44100.ogg",
        "sine_44100.m4a",
        "sine_48000.opus",
        "stereo_16_44100.flac",
    ] {
        let l = scan(&fixture(name))
            .loudness()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            (-8.5..-3.5).contains(&l.integrated_lufs),
            "{name}: {:.2} LUFS",
            l.integrated_lufs
        );
        assert!(
            // (the plain AAC fixture has no gapless data, so it keeps its 523 ms)
            (480..=530).contains(&l.duration_ms),
            "{name}: {} ms",
            l.duration_ms
        );
    }
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_not_a_panic() {
    let never = AtomicBool::new(false);
    assert!(measure(&fixture("nope.flac"), &never).is_err());
    let not_audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    assert!(measure(&not_audio, &never).is_err());
    // A scan that has been told to stop does so.
    let stop = AtomicBool::new(true);
    assert!(measure(&wav("c.wav", 48_000, 2, 5.0, -20.0), &stop).is_err());
}

// ---- through the engine -------------------------------------------------

struct Host {
    engine: Engine,
    events: mpsc::Receiver<Event>,
}

impl Host {
    fn new() -> Host {
        let (tx, events) = mpsc::channel();
        let engine = Engine::new(Box::new(|| Box::new(NullSink::new(Pace::Unpaced))), tx);
        Host { engine, events }
    }
    fn send(&mut self, id: u64, command: Command) {
        self.engine.handle(Request {
            id: Some(id),
            command,
        });
    }
    fn next(&self) -> Event {
        self.events
            .recv_timeout(Duration::from_secs(20))
            .expect("timed out waiting for an event")
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn scan_reports_each_file_in_order_then_the_album() {
    let mut h = Host::new();
    let good = wav("e_good.wav", 48_000, 2, 10.0, -23.0);
    let silent = wav("e_silent.wav", 48_000, 2, 3.0, f64::NEG_INFINITY);
    let missing = fixture("does-not-exist.flac");
    h.send(
        7,
        Command::Scan {
            paths: vec![s(&good), s(&missing), s(&silent), s(&good)],
        },
    );
    let mut got = Vec::new();
    loop {
        let e = h.next();
        let done = matches!(e, Event::ScanDone { .. });
        got.push(e);
        if done {
            break;
        }
    }
    assert_eq!(got.len(), 5, "{got:?}");
    let scanned = |i: usize| match &got[i] {
        Event::Scanned {
            id,
            path,
            loudness,
            error,
        } => (*id, path.clone(), *loudness, error.clone()),
        other => panic!("event {i}: {other:?}"),
    };
    let (id, path, loud, err) = scanned(0);
    assert_eq!((id, path), (Some(7), s(&good)));
    assert!((loud.unwrap().integrated_lufs + 23.0).abs() < 0.1 && err.is_none());
    let (_, path, loud, err) = scanned(1);
    assert_eq!(path, s(&missing));
    assert!(
        loud.is_none() && err.is_some(),
        "a missing file is reported, not skipped"
    );
    let (_, _, loud, err) = scanned(2);
    assert!(loud.is_none() && err.unwrap().contains("no measurable loudness"));
    // The album is made of the files that measured: the same file twice here.
    match &got[4] {
        Event::ScanDone { id, album } => {
            assert_eq!(*id, Some(7));
            let a = album.expect("album");
            assert!((a.integrated_lufs + 23.0).abs() < 0.1, "{a:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn separate_scans_run_side_by_side_and_an_empty_scan_is_refused() {
    let mut h = Host::new();
    let long = wav("p_long.wav", 48_000, 2, 40.0, -20.0);
    let short = wav("p_short.wav", 48_000, 2, 1.0, -30.0);
    h.send(
        1,
        Command::Scan {
            paths: vec![s(&long)],
        },
    );
    h.send(
        2,
        Command::Scan {
            paths: vec![s(&short)],
        },
    );
    let mut done = Vec::new();
    let mut measured = Vec::new();
    while done.len() < 2 {
        match h.next() {
            Event::Scanned { id, loudness, .. } => measured.push((
                id.unwrap(),
                loudness.unwrap().integrated_lufs.round() as i32,
            )),
            Event::ScanDone { id, .. } => done.push(id.unwrap()),
            other => panic!("{other:?}"),
        }
    }
    // The short one does not wait for the long one queued ahead of it.
    assert_eq!(done, vec![2, 1]);
    assert_eq!(measured, vec![(2, -30), (1, -20)]);

    h.send(3, Command::Scan { paths: vec![] });
    match h.next() {
        Event::Error { id, code, .. } => {
            assert_eq!((id, code), (Some(3), ErrorCode::BadRequest));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn shutting_down_during_a_scan_does_not_hang() {
    let mut h = Host::new();
    let long = wav("long.wav", 48_000, 2, 40.0, -20.0);
    h.send(
        1,
        Command::Scan {
            paths: (0..200).map(|_| s(&long)).collect(),
        },
    );
    // The shutdown runs on its own thread so that a regression fails here
    // after a deadline instead of hanging the whole test run.
    let (done_tx, done_rx) = mpsc::channel();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        h.send(2, Command::Shutdown);
        let _ = done_tx.send(());
        // Keep the host (and its event channel) alive until the end.
        drop(h);
    });
    assert!(
        done_rx.recv_timeout(Duration::from_secs(15)).is_ok(),
        "shutdown did not return within 15 s: the scan was not stopped"
    );
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[test]
fn the_album_event_combines_every_file_that_measured() {
    // -23 and -33 together read -25.6 (see the gating test above); the first
    // file alone would read -23.
    let mut h = Host::new();
    let a = wav("ae_a.wav", 48_000, 2, 20.0, -23.0);
    let b = wav("ae_b.wav", 48_000, 2, 20.0, -33.0);
    h.send(
        1,
        Command::Scan {
            paths: vec![s(&a), s(&b)],
        },
    );
    let album = loop {
        if let Event::ScanDone { album, .. } = h.next() {
            break album.expect("album");
        }
    };
    assert!((album.integrated_lufs + 25.6).abs() < 0.15, "{album:?}");
    assert!((album.replaygain_gain_db - 7.6).abs() < 0.15, "{album:?}");
}
