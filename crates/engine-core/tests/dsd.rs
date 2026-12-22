//! DSD (`.dsf`) converted to PCM.

#[path = "common/dsf.rs"]
mod dsf;

use std::path::Path;

use dsf::{write_bytes, Dsf};
use echovault_core::decoder::{DecodeError, Decoder};

const DSD64: u32 = 2_822_400;

fn decode(path: &Path) -> (Vec<f32>, Decoder) {
    let mut dec = Decoder::open(path).unwrap();
    let mut out = Vec::new();
    while dec.read(&mut out).unwrap().is_some() {}
    (out, dec)
}

/// RMS difference from a 0.5 amplitude sine, ignoring the filter's run-in and
/// run-out at the two ends.
fn error_from_sine(samples: &[f32], channels: usize, channel: usize, freq: f64, rate: u32) -> f64 {
    let ch: Vec<f32> = samples[channel..]
        .iter()
        .step_by(channels)
        .copied()
        .collect();
    let range = 200..ch.len() - 200;
    let n = range.len() as f64;
    let sum: f64 = range
        .map(|i| {
            let want = 0.5 * (std::f64::consts::TAU * freq * i as f64 / f64::from(rate)).sin();
            (f64::from(ch[i]) - want).powi(2)
        })
        .sum();
    (sum / n).sqrt()
}

#[test]
fn reports_the_converted_format() {
    let path = Dsf::new(DSD64, &[1_000.0, 3_000.0], 0.1).write("props.dsf");
    let dec = Decoder::open(&path).unwrap();
    let info = dec.info();
    assert_eq!(info.sample_rate, 176_400);
    assert_eq!(info.channels, 2);
    assert_eq!(info.bit_depth, Some(24));
    assert_eq!(info.total_frames, Some(17_640));
    assert!(info.converted);
}

#[test]
fn each_channel_decodes_to_its_own_sine() {
    let path = Dsf::new(DSD64, &[1_000.0, 3_000.0], 0.1).write("stereo.dsf");
    let (out, _) = decode(&path);
    assert_eq!(out.len(), 17_640 * 2);
    for (channel, freq) in [(0, 1_000.0), (1, 3_000.0)] {
        let error = error_from_sine(&out, 2, channel, freq, 176_400);
        assert!(error < 0.01, "channel {channel}: {error}");
    }
}

#[test]
fn higher_dsd_rates_come_out_at_the_same_pcm_rate() {
    for (multiple, rate, pcm) in [
        (2, DSD64 * 2, 176_400),
        (4, DSD64 * 4, 176_400),
        (1, 3_072_000, 192_000),
    ] {
        let path = Dsf::new(rate, &[1_000.0], 0.05).write(&format!("rate{multiple}-{rate}.dsf"));
        let (out, dec) = decode(&path);
        assert_eq!(dec.info().sample_rate, pcm, "{rate}");
        assert_eq!(out.len() as u32, pcm / 20, "{rate}");
        let error = error_from_sine(&out, 1, 0, 1_000.0, pcm);
        assert!(error < 0.01, "{rate}: {error}");
    }
}

#[test]
fn both_bit_orders_give_the_same_audio() {
    let mut file = Dsf::new(DSD64, &[1_000.0], 0.05);
    let (lsb, _) = decode(&file.write("lsb.dsf"));
    file.msb_first = true;
    let (msb, _) = decode(&file.write("msb.dsf"));
    assert!(!lsb.is_empty());
    assert!(lsb == msb);
}

#[test]
fn a_seek_gives_exactly_the_samples_a_straight_decode_does() {
    let path = Dsf::new(DSD64, &[1_000.0, 3_000.0], 0.1).write("seek.dsf");
    let (all, mut dec) = decode(&path);
    // 2048 frames is one 4096-byte block, so these straddle block edges.
    for target in [0u64, 1, 2_047, 2_048, 9_999, 17_639] {
        dec.seek_frames(target).unwrap();
        assert_eq!(dec.position_frames(), target);
        let mut out = Vec::new();
        while dec.read(&mut out).unwrap().is_some() {}
        assert!(out == all[target as usize * 2..], "seek to {target}");
    }
    dec.seek_frames(1_000_000).unwrap();
    assert_eq!(dec.position_frames(), 17_640);
    assert_eq!(dec.read(&mut Vec::new()).unwrap(), None);
}

#[test]
fn a_dsf_is_recognised_without_its_extension() {
    let path = Dsf::new(DSD64, &[1_000.0], 0.02).write("noextension");
    assert_eq!(Decoder::open(&path).unwrap().info().sample_rate, 176_400);
}

#[test]
fn a_truncated_file_plays_what_is_there() {
    let bytes = Dsf::new(DSD64, &[1_000.0, 3_000.0], 0.1).bytes();
    // Header plus three whole block pairs.
    let path = write_bytes("cut.dsf", &bytes[..92 + 3 * 8192]);
    let (out, dec) = decode(&path);
    assert_eq!(dec.info().total_frames, Some(3 * 2_048));
    assert_eq!(out.len(), 3 * 2_048 * 2);
}

#[test]
fn bad_headers_are_errors_not_panics() {
    let good = Dsf::new(DSD64, &[1_000.0], 0.02).bytes();
    let patched = |at: usize, value: &[u8]| {
        let mut b = good.clone();
        b[at..at + value.len()].copy_from_slice(value);
        b
    };
    let cases: [(&str, Vec<u8>); 7] = [
        ("short", good[..50].to_vec()),
        ("format id", patched(44, &1u32.to_le_bytes())),
        ("channels", patched(52, &0u32.to_le_bytes())),
        ("rate", patched(56, &44_100u32.to_le_bytes())),
        ("bit order", patched(60, &2u32.to_le_bytes())),
        ("block size", patched(72, &0u32.to_le_bytes())),
        ("no data chunk", patched(80, b"junk")),
    ];
    for (name, bytes) in cases {
        let path = write_bytes(&format!("bad-{}.dsf", name.replace(' ', "-")), &bytes);
        match Decoder::open(&path) {
            Err(DecodeError::Unsupported(_) | DecodeError::Failed(_)) => {}
            other => panic!("{name}: {:?}", other.map(|d| d.info().clone())),
        }
    }
}
