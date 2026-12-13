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
    ("sine_16_44100.aiff", 44_100, 1, Some(16), true),
    ("sine_24_48000.aiff", 48_000, 1, Some(24), true),
    ("sine_16_44100_alac.m4a", 44_100, 1, Some(16), true),
    ("sine_24_48000_alac.m4a", 48_000, 1, Some(24), true),
    ("sine_16_44100.wv", 44_100, 1, Some(16), true),
    ("sine_24_48000.wv", 48_000, 1, Some(24), true),
    ("stereo_16_44100.wv", 44_100, 2, Some(16), true),
    ("sine_44100.ogg", 44_100, 1, None, false),
    ("sine_44100.mp3", 44_100, 1, None, false),
    ("sine_44100.m4a", 44_100, 1, None, false),
    ("sine_48000.opus", 48_000, 1, None, false),
    ("stereo_48000.opus", 48_000, 2, None, false),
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
        "sine_16_44100.aiff",
        "sine_24_48000.aiff",
        "sine_16_44100_alac.m4a",
        "sine_24_48000_alac.m4a",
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
        "sine_16_44100.aiff",
        "sine_24_48000.aiff",
        "sine_16_44100_alac.m4a",
        "sine_24_48000_alac.m4a",
        "sine_16_44100.wv",
        "sine_24_48000.wv",
        "stereo_16_44100.wv",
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

/// Opus is always 48 kHz. The encoder adds a 312 frame pre-skip and pads the
/// end; the file's real length is 26 packets of 960 minus both.
const OPUS_FRAMES: u64 = 24_312;

#[test]
fn opus_length_excludes_the_pre_skip_and_matches_what_decodes() {
    for (name, channels) in [("sine_48000.opus", 1u64), ("stereo_48000.opus", 2)] {
        let (samples, dec) = decode_all(name);
        assert_eq!(
            samples.len() as u64 / channels,
            OPUS_FRAMES,
            "{name} decoded"
        );
        assert_eq!(dec.info().total_frames, Some(OPUS_FRAMES), "{name} stated");
        assert_eq!(dec.info().duration_ms(), Some(506), "{name} duration");
    }
}

#[test]
fn opus_stereo_channels_stay_in_order() {
    let (samples, _) = decode_all("stereo_48000.opus");
    let crossings = |ch: usize| {
        let v: Vec<f32> = samples.iter().skip(ch).step_by(2).copied().collect();
        v.windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count()
    };
    // 440 Hz and 880 Hz over 24312 frames (0.5065 s): about 446 and 892 crossings.
    let (left, right) = (crossings(0) as i32, crossings(1) as i32);
    assert!((left - 446).abs() < 8, "left {left}");
    assert!((right - 892).abs() < 12, "right {right}");
}

#[test]
fn opus_decodes_the_sine_in_the_right_place() {
    // The pre-skip is dropped, so frame 0 is the start of the tone, not 312 late.
    let (samples, _) = decode_all("sine_48000.opus");
    for (i, s) in samples.iter().enumerate().take(24_000).skip(2_000) {
        let want = sine(48_000, 440.0, i as u64);
        assert!((s - want).abs() < 0.05, "frame {i}: {s} vs {want}");
    }
}

/// Seek to `target`, read to the end, and compare with the same slice of an
/// uninterrupted decode.
fn assert_opus_seek_matches(name: &str, target: u64, dec: &mut Decoder, reference: &[f32]) {
    let channels = usize::from(dec.info().channels);
    dec.seek_frames(target).unwrap();
    assert_eq!(dec.position_frames(), target, "{name} position after seek");
    let mut got = Vec::new();
    while dec.read(&mut got).unwrap().is_some() {}
    let want = &reference[target as usize * channels..];
    assert_eq!(got.len(), want.len(), "{name} @ {target}: frames left");
    let worst = got
        .iter()
        .zip(want)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max);
    assert!(worst < 0.01, "{name} @ {target}: worst error {worst}");
}

#[test]
fn opus_seek_lands_on_the_right_frame() {
    for name in ["sine_48000.opus", "stereo_48000.opus"] {
        let (reference, _) = decode_all(name);
        // Mid-file, just past the pre-roll window, near the end, and the very start.
        for target in [0, 100, 9_600, 9_601, 11_025, 20_000, 24_000] {
            let mut dec = Decoder::open(&fixture(name)).unwrap();
            assert_opus_seek_matches(name, target, &mut dec, &reference);
        }
    }
}

#[test]
fn opus_seek_works_after_reading_and_after_reaching_the_end() {
    let name = "stereo_48000.opus";
    let (reference, _) = decode_all(name);
    let mut dec = Decoder::open(&fixture(name)).unwrap();
    let mut scratch = Vec::new();
    for _ in 0..5 {
        dec.read(&mut scratch).unwrap();
    }
    assert_opus_seek_matches(name, 12_000, &mut dec, &reference);
    // The file has been read to the end now; seeking back must still work.
    assert_opus_seek_matches(name, 5_000, &mut dec, &reference);
    assert_opus_seek_matches(name, 0, &mut dec, &reference);
}

#[test]
fn mp3_and_vorbis_are_already_sample_exact() {
    // Symphonia applies the LAME/Xing and Vorbis granule trimming itself.
    for name in ["sine_44100.mp3", "sine_44100.ogg"] {
        let (samples, dec) = decode_all(name);
        assert_eq!(samples.len(), 22_050, "{name} decoded frames");
        assert_eq!(dec.info().total_frames, Some(22_050), "{name} stated");
    }
}

/// The two ways a real M4A says where its audio is, on the same stream: 1024
/// frames of priming, 22050 of tone, 478 of padding.
const GAPLESS_AAC: [&str; 2] = ["sine_44100_elst.m4a", "sine_44100_smpb.m4a"];

#[test]
fn aac_gapless_data_trims_the_priming_and_the_padding() {
    for name in GAPLESS_AAC {
        let (samples, dec) = decode_all(name);
        assert_eq!(samples.len(), 22_050, "{name} decoded frames");
        assert_eq!(dec.info().total_frames, Some(22_050), "{name} stated");
        assert_eq!(dec.info().duration_ms(), Some(500), "{name} duration");
        assert_eq!(dec.position_frames(), 22_050, "{name} position at the end");
    }
}

#[test]
fn aac_without_the_trim_would_be_1024_frames_off() {
    // The same audio with no start trim: the tone arrives 1024 frames late.
    // This is what the trimmed files above are compared against.
    let (untrimmed, _) = decode_all("sine_44100.m4a");
    let (trimmed, _) = decode_all("sine_44100_elst.m4a");
    assert_eq!(&untrimmed[1024..1024 + 20_000], &trimmed[..20_000]);
}

#[test]
fn aac_tone_starts_where_the_source_does() {
    for name in GAPLESS_AAC {
        let (samples, _) = decode_all(name);
        for (i, s) in samples.iter().enumerate().take(21_000).skip(1_000) {
            let want = sine(44_100, 440.0, i as u64);
            assert!((s - want).abs() < 0.05, "{name} frame {i}: {s} vs {want}");
        }
    }
}

#[test]
fn an_edit_list_that_only_trims_the_end_is_applied() {
    let (samples, dec) = decode_all("sine_44100.m4a");
    assert_eq!(samples.len(), 23_074);
    assert_eq!(dec.info().total_frames, Some(23_074));
}

#[test]
fn aac_seek_lands_on_the_right_frame() {
    for name in GAPLESS_AAC {
        let (reference, _) = decode_all(name);
        for target in [0, 1, 500, 2_047, 2_048, 11_025, 20_000, 22_049] {
            let mut dec = Decoder::open(&fixture(name)).unwrap();
            dec.seek_frames(target).unwrap();
            assert_eq!(dec.position_frames(), target, "{name} position after seek");
            let mut got = Vec::new();
            while dec.read(&mut got).unwrap().is_some() {}
            assert_eq!(
                got.len(),
                reference.len() - target as usize,
                "{name} @ {target}: frames left"
            );
            let worst = got
                .iter()
                .zip(&reference[target as usize..])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(worst < 0.01, "{name} @ {target}: worst error {worst}");
        }
    }
}

#[test]
fn aac_seek_works_after_reading_and_after_reaching_the_end() {
    let name = "sine_44100_smpb.m4a";
    let (reference, _) = decode_all(name);
    let mut dec = Decoder::open(&fixture(name)).unwrap();
    let mut scratch = Vec::new();
    while dec.read(&mut scratch).unwrap().is_some() {}
    for target in [10_000u64, 0, 22_050] {
        dec.seek_frames(target).unwrap();
        let mut got = Vec::new();
        while dec.read(&mut got).unwrap().is_some() {}
        assert_eq!(got.len(), reference.len() - target as usize, "@ {target}");
    }
}

#[test]
fn alac_reports_its_bit_depth_and_aiff_is_big_endian_pcm() {
    for (name, depth) in [
        ("sine_16_44100_alac.m4a", 16),
        ("sine_24_48000_alac.m4a", 24),
        ("sine_16_44100.aiff", 16),
        ("sine_24_48000.aiff", 24),
    ] {
        let dec = Decoder::open(&fixture(name)).unwrap();
        assert_eq!(dec.info().bit_depth, Some(depth), "{name}");
        assert_eq!(dec.info().duration_ms(), Some(500), "{name}");
    }
}

#[test]
fn alac_gapless_data_trims_a_lossless_stream_exactly() {
    // The same ALAC audio, told to skip 1000 frames and play 20000. Lossless
    // means the result must be the untrimmed decode, sliced, bit for bit.
    let (full, _) = decode_all("sine_16_44100_alac.m4a");
    let (trimmed, dec) = decode_all("sine_16_44100_alac_smpb.m4a");
    assert_eq!(dec.info().total_frames, Some(20_000));
    assert!(
        trimmed == full[1_000..21_000],
        "not the untrimmed decode, sliced"
    );

    // And seeking inside it lands on the exact frame.
    let mut dec = Decoder::open(&fixture("sine_16_44100_alac_smpb.m4a")).unwrap();
    for target in [0u64, 1, 7_777, 19_999] {
        dec.seek_frames(target).unwrap();
        assert_eq!(dec.position_frames(), target);
        let mut got = Vec::new();
        while dec.read(&mut got).unwrap().is_some() {}
        assert!(got == trimmed[target as usize..], "seek to {target}");
    }
}

#[test]
fn replaygain_tags_are_read_from_every_format() {
    // Written by mutagen the way each format's taggers write them: Vorbis
    // comments (FLAC, Ogg), ID3v2 TXXX (MP3), iTunes free-form atoms (M4A),
    // and R128_* for Opus (-6 dB re -23 LUFS is -1 dB in ReplayGain terms).
    for (name, track, album) in [
        ("sine_16_44100_rg.flac", -6.5, Some(-3.0)),
        ("sine_44100_rg.mp3", -6.5, Some(-3.0)),
        ("sine_44100_rg.ogg", -6.5, Some(-3.0)),
        ("sine_44100_rg.m4a", -6.5, Some(-3.0)),
        ("sine_48000_rg.opus", -1.0, Some(2.0)),
    ] {
        let tags = Decoder::open(&fixture(name)).unwrap().info().replay_gain;
        assert_eq!(tags.track_gain_db, Some(track), "{name} track gain");
        assert_eq!(tags.album_gain_db, album, "{name} album gain");
        if !name.ends_with(".opus") {
            assert_eq!(tags.track_peak, Some(0.5), "{name} track peak");
            assert_eq!(tags.album_peak, Some(0.8), "{name} album peak");
        }
    }
    // Only a track gain and a peak: no album values.
    let loud = Decoder::open(&fixture("sine_16_44100_rg_loud.flac")).unwrap();
    let tags = loud.info().replay_gain;
    assert_eq!(
        (tags.track_gain_db, tags.track_peak),
        (Some(12.0), Some(0.5))
    );
    assert_eq!((tags.album_gain_db, tags.album_peak), (None, None));
}

#[test]
fn untagged_files_have_no_replaygain() {
    for name in [
        "sine_16_44100.flac",
        "sine_44100.mp3",
        "sine_44100.ogg",
        "sine_44100.m4a",
        "sine_48000.opus",
    ] {
        let tags = Decoder::open(&fixture(name)).unwrap().info().replay_gain;
        assert!(tags.is_empty(), "{name}: {tags:?}");
    }
}

#[test]
fn tagging_a_file_does_not_change_its_audio() {
    for (plain, tagged) in [
        ("sine_16_44100.flac", "sine_16_44100_rg.flac"),
        ("sine_44100.mp3", "sine_44100_rg.mp3"),
    ] {
        let (a, da) = decode_all(plain);
        let (b, db) = decode_all(tagged);
        assert!(a == b, "{tagged}: audio differs from {plain}");
        assert_eq!(
            da.info().total_frames,
            db.info().total_frames,
            "{tagged} length"
        );
    }
}

// ---- WavPack (libwavpack; symphonia has no decoder) ----------------------

#[test]
fn wavpack_decodes_to_exactly_what_the_same_flac_decodes() {
    // The .wv files hold the very integers that are in the FLAC fixtures
    // (examples/gen_wavpack.rs), so a correct decoder gives identical samples.
    for (flac, wv) in [
        ("sine_16_44100.flac", "sine_16_44100.wv"),
        ("sine_24_48000.flac", "sine_24_48000.wv"),
        ("stereo_16_44100.flac", "stereo_16_44100.wv"),
    ] {
        let (a, _) = decode_all(flac);
        let (b, dec) = decode_all(wv);
        assert_eq!(a.len(), b.len(), "{wv} length");
        assert!(a == b, "{wv} differs from {flac}");
        assert_eq!(
            dec.info().total_frames,
            Some(a.len() as u64 / u64::from(dec.info().channels))
        );
    }
}

#[test]
fn wavpack_float_files_decode_to_the_floats_they_hold() {
    let (flac, _) = decode_all("sine_16_44100.flac");
    let (wv, dec) = decode_all("sine_float_44100.wv");
    assert_eq!(dec.info().bit_depth, Some(32));
    assert!(flac == wv, "float WavPack differs from the source");
}

#[test]
fn a_lossy_hybrid_wavpack_plays_as_the_lossy_version() {
    // Hybrid mode without its correction file: same length, close but not equal.
    let (source, _) = decode_all("sine_16_44100.flac");
    let (lossy, dec) = decode_all("sine_16_44100_hybrid.wv");
    assert_eq!(lossy.len(), source.len());
    assert_eq!(dec.info().total_frames, Some(22_050));
    assert!(
        lossy != source,
        "a 96 kbps hybrid file should not be lossless"
    );
    let err = (source
        .iter()
        .zip(&lossy)
        .map(|(a, b)| (a - b).powi(2))
        .sum::<f32>()
        / source.len() as f32)
        .sqrt();
    assert!(
        err < 0.01 * rms(&source),
        "error {err} against signal {}",
        rms(&source)
    );
}

#[test]
fn wavpack_replaygain_tags_are_read_from_the_apev2_tag() {
    let tags = Decoder::open(&fixture("sine_16_44100_rg.wv"))
        .unwrap()
        .info()
        .replay_gain;
    assert_eq!(tags.track_gain_db, Some(-6.5));
    assert_eq!(tags.album_gain_db, Some(-3.0));
    assert_eq!((tags.track_peak, tags.album_peak), (Some(0.5), Some(0.8)));
    assert!(Decoder::open(&fixture("sine_16_44100.wv"))
        .unwrap()
        .info()
        .replay_gain
        .is_empty());
    // Tagging does not change the audio.
    assert!(decode_all("sine_16_44100.wv").0 == decode_all("sine_16_44100_rg.wv").0);
}

#[test]
fn wavpack_can_be_read_again_after_the_end_and_seeks_across_blocks() {
    // The fixtures hold 4410-frame blocks, so these seeks cross block borders.
    let (all, _) = decode_all("sine_16_44100.wv");
    let mut dec = Decoder::open(&fixture("sine_16_44100.wv")).unwrap();
    let mut sink = Vec::new();
    while dec.read(&mut sink).unwrap().is_some() {}
    assert_eq!(dec.position_frames(), 22_050);
    for target in [0u64, 4_409, 4_410, 4_411, 13_000, 22_049] {
        dec.seek_frames(target).unwrap();
        assert_eq!(dec.position_frames(), target);
        let mut got = Vec::new();
        while dec.read(&mut got).unwrap().is_some() {}
        assert!(got == all[target as usize..], "seek to {target}");
    }
    // Seeking to the end yields nothing, and a seek back still works.
    dec.seek_frames(22_050).unwrap();
    let mut none = Vec::new();
    assert!(dec.read(&mut none).unwrap().is_none() && none.is_empty());
    dec.seek_frames(1_000).unwrap();
    let mut again = Vec::new();
    while dec.read(&mut again).unwrap().is_some() {}
    assert!(again == all[1_000..]);
}

#[test]
fn bad_wavpack_files_are_errors_not_panics() {
    let dir = std::env::temp_dir().join("echovault-wavpack-tests");
    std::fs::create_dir_all(&dir).unwrap();
    // Not WavPack at all, but named like it.
    let junk = dir.join("junk.wv");
    std::fs::write(&junk, b"this is not a wavpack file, just some text").unwrap();
    assert!(Decoder::open(&junk).is_err());
    // WavPack, cut off half way: opens, and either errors or gives fewer frames.
    let whole = std::fs::read(fixture("sine_16_44100.wv")).unwrap();
    let cut = dir.join("cut.wv");
    std::fs::write(&cut, &whole[..whole.len() / 2]).unwrap();
    if let Ok(mut dec) = Decoder::open(&cut) {
        let mut got = Vec::new();
        while let Ok(Some(_)) = dec.read(&mut got) {}
        assert!(got.len() < 22_050, "a truncated file cannot give all of it");
    }
    assert!(Decoder::open(&dir.join("missing.wv")).is_err());
    // A WavPack file is recognised by its contents too, not only its name.
    let renamed = dir.join("renamed.bin");
    std::fs::write(&renamed, &whole).unwrap();
    assert_eq!(decode_all_path(&renamed).len(), 22_050);
}

fn decode_all_path(path: &std::path::Path) -> Vec<f32> {
    let mut dec = Decoder::open(path).unwrap();
    let mut all = Vec::new();
    while dec.read(&mut all).unwrap().is_some() {}
    all
}
