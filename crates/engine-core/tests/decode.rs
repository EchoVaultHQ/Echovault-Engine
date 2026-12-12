use std::path::{Path, PathBuf};

use echovault_core::decoder::{DecodeError, Decoder};
use md5::{Digest, Md5};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn decode_all(name: &str) -> (Vec<f32>, Decoder) {
    let mut dec = Decoder::open(&fixture(name)).unwrap();
    let mut out = Vec::new();
    while dec.read(&mut out).unwrap().is_some() {}
    (out, dec)
}

fn sine(rate: u32, freq: f32, i: u64) -> f32 {
    0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin()
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// (file, rate, channels, bit depth if the codec has one, lossless)
const FIXTURES: &[(&str, u32, u16, Option<u32>, bool)] = &[
    ("sine_16_44100.flac", 44_100, 1, Some(16), true),
    ("sine_24_48000.flac", 48_000, 1, Some(24), true),
    ("sine_24_96000.flac", 96_000, 1, Some(24), true),
    ("stereo_16_44100.flac", 44_100, 2, Some(16), true),
    ("sine_16_44100.wav", 44_100, 1, Some(16), true),
    ("sine_24_48000.wav", 48_000, 1, Some(24), true),
    ("sine_44100.ogg", 44_100, 1, None, false),
    ("sine_44100.mp3", 44_100, 1, None, false),
    ("sine_44100.m4a", 44_100, 1, None, false),
];

#[test]
fn every_format_reports_its_properties() {
    for &(name, rate, channels, depth, _) in FIXTURES {
        let dec = Decoder::open(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let info = dec.info();
        assert_eq!(info.sample_rate, rate, "{name} rate");
        assert_eq!(info.channels, channels, "{name} channels");
        if depth.is_some() {
            assert_eq!(info.bit_depth, depth, "{name} bit depth");
        }
    }
}

#[test]
fn every_format_decodes_to_a_half_second_sine() {
    for &(name, rate, channels, _, lossless) in FIXTURES {
        let (samples, dec) = decode_all(name);
        let frames = samples.len() as u64 / u64::from(channels);
        let expected = u64::from(rate) / 2;

        if lossless {
            assert_eq!(frames, expected, "{name} frame count");
            assert_eq!(
                dec.info().total_frames,
                Some(expected),
                "{name} stated length"
            );
            assert_eq!(dec.info().duration_ms(), Some(500), "{name} duration");
        } else {
            // Lossy encoders add priming/padding; allow a couple of packets.
            assert!(frames.abs_diff(expected) <= 4096, "{name}: {frames} frames");
        }
        assert!(samples.iter().all(|s| s.is_finite()), "{name} has NaN/inf");

        // Middle of the file, clear of any encoder delay: RMS of 0.5*sin is 0.354.
        let ch0: Vec<f32> = samples.iter().step_by(channels as usize).copied().collect();
        let mid = &ch0[ch0.len() / 4..ch0.len() * 3 / 4];
        assert!((rms(mid) - 0.3536).abs() < 0.02, "{name} rms {}", rms(mid));
    }
}

#[test]
fn lossless_files_decode_to_the_exact_sine() {
    for name in [
        "sine_16_44100.wav",
        "sine_24_48000.wav",
        "sine_16_44100.flac",
    ] {
        let (samples, dec) = decode_all(name);
        let rate = dec.info().sample_rate;
        for (i, s) in samples.iter().enumerate() {
            assert!(
                (s - sine(rate, 440.0, i as u64)).abs() < 2e-4,
                "{name} frame {i}: {s}"
            );
        }
    }
}

#[test]
fn stereo_channels_stay_in_order() {
    let (samples, _) = decode_all("stereo_16_44100.flac");
    let crossings = |ch: usize| {
        let v: Vec<f32> = samples.iter().skip(ch).step_by(2).copied().collect();
        v.windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count()
    };
    let (left, right) = (crossings(0), crossings(1));
    // 440 Hz vs 880 Hz over half a second: about 440 and 880 zero crossings.
    assert!((left as i32 - 440).abs() < 6, "left {left}");
    assert!((right as i32 - 880).abs() < 6, "right {right}");
}

/// MD5 of the raw PCM that FLAC stores in STREAMINFO (signed little-endian,
/// `bits/8` bytes per sample, interleaved).
fn streaminfo_md5(path: &Path) -> [u8; 16] {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"fLaC");
    assert_eq!(bytes[4] & 0x7f, 0, "first metadata block is STREAMINFO");
    // 4 byte block header, then 34 bytes; the MD5 is the last 16.
    bytes[4 + 4 + 18..4 + 4 + 34].try_into().unwrap()
}

#[test]
fn flac_decodes_bit_exactly_against_the_stored_md5() {
    for name in [
        "sine_16_44100.flac",
        "sine_24_48000.flac",
        "sine_24_96000.flac",
        "stereo_16_44100.flac",
    ] {
        let (samples, dec) = decode_all(name);
        let bits = dec.info().bit_depth.expect("flac has a bit depth");
        let scale = (1i64 << (bits - 1)) as f32;
        let bytes_per_sample = (bits / 8) as usize;

        let mut md5 = Md5::new();
        for s in &samples {
            let v = (s * scale).round() as i32;
            md5.update(&v.to_le_bytes()[..bytes_per_sample]);
        }
        let got: [u8; 16] = md5.finalize().into();
        let stored = streaminfo_md5(&fixture(name));
        assert_ne!(stored, [0u8; 16], "{name}: encoder stored no MD5");
        assert_eq!(got, stored, "{name}: PCM differs from STREAMINFO MD5");
    }
}

#[test]
fn lossless_seek_lands_on_the_exact_frame() {
    for name in [
        "sine_16_44100.flac",
        "sine_24_96000.flac",
        "sine_16_44100.wav",
    ] {
        let mut dec = Decoder::open(&fixture(name)).unwrap();
        let rate = dec.info().sample_rate;
        for target_ms in [0u64, 100, 250, 400] {
            let target = u64::from(rate) * target_ms / 1000;
            dec.seek_frames(target).unwrap();
            assert_eq!(dec.position_frames(), target, "{name} reported position");

            let mut out = Vec::new();
            dec.read(&mut out).unwrap().unwrap();
            let want = sine(rate, 440.0, target);
            assert!(
                (out[0] - want).abs() < 2e-4,
                "{name} @ {target_ms} ms: first sample {} want {want}",
                out[0]
            );
        }
    }
}

#[test]
fn lossy_seek_is_within_a_packet() {
    for name in ["sine_44100.mp3", "sine_44100.m4a", "sine_44100.ogg"] {
        let (all, _) = decode_all(name);
        let total = all.len() as u64;

        let mut dec = Decoder::open(&fixture(name)).unwrap();
        let target = 11_025; // 250 ms at 44.1 kHz
        dec.seek_frames(target).unwrap();
        let mut rest = Vec::new();
        while dec.read(&mut rest).unwrap().is_some() {}
        let remaining = rest.len() as u64;

        let expected = total - target;
        assert!(
            remaining.abs_diff(expected) <= 2304,
            "{name}: {remaining} frames left, expected about {expected}"
        );
    }
}

#[test]
fn seeking_past_the_end_reads_nothing() {
    let mut dec = Decoder::open(&fixture("sine_16_44100.flac")).unwrap();
    dec.seek_frames(10_000_000).unwrap();
    let mut out = Vec::new();
    assert_eq!(dec.read(&mut out).unwrap(), None);
}

#[test]
fn a_missing_file_is_not_found() {
    let err = Decoder::open(&fixture("nope.flac")).err().unwrap();
    assert!(matches!(err, DecodeError::NotFound(_)), "{err:?}");
}

#[test]
fn a_file_that_is_not_audio_is_unsupported() {
    let err = Decoder::open(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .err()
        .unwrap();
    assert!(matches!(err, DecodeError::Unsupported(_)), "{err:?}");
}

#[test]
fn a_decoder_can_be_rewound_after_reaching_the_end() {
    for name in ["sine_16_44100.flac", "sine_44100.mp3", "sine_44100.ogg"] {
        let mut dec = Decoder::open(&fixture(name)).unwrap();
        let mut first = Vec::new();
        while dec.read(&mut first).unwrap().is_some() {}
        dec.seek_frames(0).unwrap();
        let mut second = Vec::new();
        while dec.read(&mut second).unwrap().is_some() {}
        assert_eq!(first.len(), second.len(), "{name}: second pass differs");
    }
}

#[test]
fn consecutive_seeks_without_reading_work() {
    let mut dec = Decoder::open(&fixture("sine_16_44100.flac")).unwrap();
    dec.seek_frames(11_025).unwrap();
    dec.seek_frames(11_025).unwrap();
    let mut out = Vec::new();
    while dec.read(&mut out).unwrap().is_some() {}
    assert_eq!(out.len(), 11_025);
}
