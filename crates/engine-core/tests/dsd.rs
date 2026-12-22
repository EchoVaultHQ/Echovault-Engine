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

/// An ID3v2 tag holding the given `TXXX` frames, text in UTF-8 or UTF-16.
fn id3(version: u8, encoding: u8, pairs: &[(&str, &str)]) -> Vec<u8> {
    let text = |s: &str| -> Vec<u8> {
        match encoding {
            1 => std::iter::once(0xFEFFu16)
                .chain(s.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect(),
            _ => s.as_bytes().to_vec(),
        }
    };
    let synchsafe = |n: usize| [21, 14, 7, 0].map(|shift| ((n >> shift) & 0x7F) as u8);
    let mut frames = Vec::new();
    for (key, value) in pairs {
        let mut body = vec![encoding];
        body.extend(text(key));
        body.extend(if encoding == 1 { vec![0, 0] } else { vec![0] });
        body.extend(text(value));
        frames.extend_from_slice(b"TXXX");
        frames.extend(if version == 4 {
            synchsafe(body.len())
        } else {
            (body.len() as u32).to_be_bytes()
        });
        frames.extend_from_slice(&[0, 0]);
        frames.extend(body);
    }
    let mut tag = b"ID3".to_vec();
    tag.extend_from_slice(&[version, 0, 0]);
    tag.extend(synchsafe(frames.len()));
    tag.extend(frames);
    tag
}

fn with_tag(tag: &[u8]) -> Vec<u8> {
    let mut bytes = Dsf::new(DSD64, &[1_000.0], 0.02).bytes();
    let at = bytes.len() as u64;
    bytes[20..28].copy_from_slice(&at.to_le_bytes());
    bytes.extend_from_slice(tag);
    bytes
}

#[test]
fn replay_gain_is_read_from_the_id3_tag() {
    for (version, encoding) in [(3, 0), (3, 1), (4, 3)] {
        let tag = id3(
            version,
            encoding,
            &[
                ("replaygain_track_gain", "-6.50 dB"),
                ("REPLAYGAIN_TRACK_PEAK", "0.5"),
                ("replaygain_album_gain", "-4.00 dB"),
            ],
        );
        let path = write_bytes(&format!("tag{version}{encoding}.dsf"), &with_tag(&tag));
        let gain = Decoder::open(&path).unwrap().info().replay_gain;
        assert_eq!(
            gain.track_gain_db,
            Some(-6.5),
            "v2.{version} enc {encoding}"
        );
        assert_eq!(gain.track_peak, Some(0.5));
        assert_eq!(gain.album_gain_db, Some(-4.0));
        assert_eq!(gain.album_peak, None);
    }
}

#[test]
fn a_damaged_tag_is_ignored() {
    let tag = id3(3, 0, &[("replaygain_track_gain", "-6.50 dB")]);
    let mut huge_frame = tag.clone();
    huge_frame[14..18].copy_from_slice(&u32::MAX.to_be_bytes());
    for (i, broken) in [&tag[..7], &tag[..20], &huge_frame[..]].iter().enumerate() {
        let path = write_bytes(&format!("broken{i}.dsf"), &with_tag(broken));
        assert!(Decoder::open(&path).unwrap().info().replay_gain.is_empty());
    }
}

#[test]
fn a_dff_gives_the_same_audio_as_the_dsf_of_the_same_signal() {
    let file = Dsf::new(DSD64, &[1_000.0, 3_000.0], 0.1);
    let (want, _) = decode(&file.write("same.dsf"));
    let (got, mut dec) = decode(&write_bytes("same.dff", &file.dff(b"DSD ")));
    assert_eq!(dec.info().sample_rate, 176_400);
    assert_eq!(dec.info().channels, 2);
    assert!(dec.info().converted);
    assert!(got == want);
    dec.seek_frames(9_999).unwrap();
    let mut tail = Vec::new();
    while dec.read(&mut tail).unwrap().is_some() {}
    assert!(tail == want[9_999 * 2..]);
}

#[test]
fn a_dff_reads_replay_gain_from_an_id3_chunk() {
    let mut bytes = Dsf::new(DSD64, &[1_000.0], 0.02).dff(b"DSD ");
    let tag = id3(3, 0, &[("replaygain_track_gain", "-3.00 dB")]);
    bytes.extend(dsf::chunk(b"ID3 ", &tag));
    let size = (bytes.len() - 12) as u64;
    bytes[4..12].copy_from_slice(&size.to_be_bytes());
    let dec = Decoder::open(&write_bytes("tagged.dff", &bytes)).unwrap();
    assert_eq!(dec.info().replay_gain.track_gain_db, Some(-3.0));
}

#[test]
fn compressed_and_damaged_dff_files_are_errors_not_panics() {
    let file = Dsf::new(DSD64, &[1_000.0], 0.02);
    let good = file.dff(b"DSD ");
    let mut huge_chunk = good.clone();
    huge_chunk[20..28].copy_from_slice(&u64::MAX.to_be_bytes());
    let cases = [
        ("dst", file.dff(b"DST ")),
        ("header-only", good[..20].to_vec()),
        ("huge-chunk", huge_chunk),
    ];
    for (name, bytes) in cases {
        match Decoder::open(&write_bytes(&format!("{name}.dff"), &bytes)) {
            Err(DecodeError::Unsupported(_) | DecodeError::Failed(_)) => {}
            other => panic!("{name}: {:?}", other.map(|d| d.info().clone())),
        }
    }
    // Cut off in the audio: what is there still plays.
    let (out, _) = decode(&write_bytes("cut.dff", &good[..good.len() - 1_000]));
    assert!(!out.is_empty());
}
