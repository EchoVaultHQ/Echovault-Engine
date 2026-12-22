//! `analyze`: waveform overview, DR and the FLAC integrity check.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use echovault_core::analysis::analyze;
use echovault_core::Engine;
use echovault_protocol::{Command, Event, Integrity, Request};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn temp(name: &str, bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("echovault-{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    path
}

/// A mono 16-bit WAV at 8 kHz.
fn wav(samples: &[f32]) -> Vec<u8> {
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|&s| ((s * 32_768.0) as i16).to_le_bytes())
        .collect();
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    for v in [16u32, 0x0001_0001, 8_000, 16_000, 0x0010_0002] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

fn run(path: &Path, points: usize) -> echovault_core::analysis::Report {
    analyze(path, points, &AtomicBool::new(false))
        .unwrap()
        .unwrap()
}

#[test]
fn the_waveform_follows_the_loudness_of_the_file() {
    // A quiet first half and a loud second half.
    let samples: Vec<f32> = (0..16_000)
        .map(|i| {
            let level = if i < 8_000 { 0.125 } else { 0.5 };
            if i % 2 == 0 {
                level
            } else {
                -level
            }
        })
        .collect();
    let report = run(&temp("wave.wav", &wav(&samples)), 100);
    assert_eq!(report.waveform.len(), 100);
    assert!(report.waveform[..50].iter().all(|&p| p == 0.125));
    assert!(report.waveform[50..].iter().all(|&p| p == 0.5));
}

#[test]
fn a_file_shorter_than_the_points_gives_one_point_per_frame() {
    let report = run(&temp("tiny.wav", &wav(&[0.25, -0.5, 0.125])), 100);
    assert_eq!(report.waveform, [0.25, 0.5, 0.125]);
}

#[test]
fn dr_is_the_distance_from_the_loud_parts_to_the_peaks() {
    // Four 3 s blocks of a square wave at 0.25, two of them with one sample
    // at 0.5. DR takes the second highest block peak against the loudness of
    // the loudest blocks (RMS with the sine convention, sqrt 2 up):
    // 20 log10(0.5 / (0.25 * sqrt 2)) = 3 dB.
    let mut samples: Vec<f32> = (0..96_000)
        .map(|i| if i % 2 == 0 { 0.25 } else { -0.25 })
        .collect();
    samples[100] = 0.5;
    samples[30_000] = 0.5;
    let dr = run(&temp("dr.wav", &wav(&samples)), 10).dr.unwrap();
    assert!((dr - 3.01).abs() < 0.05, "{dr}");
    // Too short to measure.
    assert_eq!(
        run(&temp("short.wav", &wav(&samples[..8_000])), 10).dr,
        None
    );
}

#[test]
fn flac_is_checked_against_its_own_checksum() {
    for name in [
        "sine_16_44100.flac",
        "sine_24_96000.flac",
        "stereo_16_44100.flac",
    ] {
        assert_eq!(run(&fixture(name), 10).integrity, Integrity::Ok, "{name}");
    }
    let good = std::fs::read(fixture("sine_16_44100.flac")).unwrap();
    // Flip a byte of the stored checksum: the audio no longer matches it.
    let mut wrong = good.clone();
    wrong[4 + 4 + 18] ^= 0xFF;
    assert_eq!(
        run(&temp("md5.flac", &wrong), 10).integrity,
        Integrity::Corrupt
    );
    // A file cut short.
    let cut = temp("cut.flac", &good[..good.len() * 2 / 3]);
    assert_eq!(run(&cut, 10).integrity, Integrity::Corrupt);
    // No checksum stored, and a format without one.
    let mut blank = good;
    blank[4 + 4 + 18..4 + 4 + 34].fill(0);
    assert_eq!(
        run(&temp("none.flac", &blank), 10).integrity,
        Integrity::NoChecksum
    );
    assert_eq!(
        run(&fixture("sine_16_44100.wav"), 10).integrity,
        Integrity::Unsupported
    );
}

#[test]
fn analyze_answers_over_the_protocol() {
    let (tx, events) = mpsc::channel();
    let mut engine = Engine::new(
        Box::new(|| {
            Box::new(echovault_output::NullSink::new(
                echovault_output::Pace::Unpaced,
            ))
        }),
        tx,
    );
    for (id, path) in [
        (1, fixture("sine_16_44100.flac")),
        (2, fixture("missing.flac")),
    ] {
        engine.handle(Request {
            id: Some(id),
            command: Command::Analyze {
                path: path.to_string_lossy().into_owned(),
                points: Some(20),
            },
        });
        match events.recv_timeout(Duration::from_secs(20)).unwrap() {
            Event::Analysis {
                id: got,
                waveform,
                integrity,
                error,
                ..
            } => {
                assert_eq!(got, Some(id));
                if id == 1 {
                    assert_eq!(waveform.len(), 20);
                    assert_eq!(integrity, Some(Integrity::Ok));
                    assert_eq!(error, None);
                } else {
                    assert!(waveform.is_empty() && error.is_some());
                }
            }
            other => panic!("{other:?}"),
        }
    }
}
