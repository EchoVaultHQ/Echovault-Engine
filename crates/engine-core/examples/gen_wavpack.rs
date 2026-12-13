//! Writes the WavPack test fixtures (`cargo run -p echovault-core --example gen_wavpack`).
//!
//! The audio is decoded from the FLAC fixtures, so the integers inside each
//! `.wv` are exactly the ones inside the FLAC: a correct decoder must give the
//! same samples from both. Run `tools/gen_fixtures.py` afterwards to add the
//! ReplayGain tags (it needs `mutagen`). WavPack's writer cannot write tags.

use std::path::Path;

use echovault_core::decoder::Decoder;
use wavpack::WavpackWriter;

const CONFIG_HYBRID_FLAG: i32 = 0x8;
const CONFIG_BITRATE_KBPS: i32 = 0x2000;

struct Out<'a> {
    name: &'a str,
    from: &'a str,
    /// Bits per sample of the source integers.
    bits: i32,
    flags: i32,
    bitrate_kbps: Option<f32>,
    float: bool,
}

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let outs = [
        Out {
            name: "sine_16_44100.wv",
            from: "sine_16_44100.flac",
            bits: 16,
            flags: 0,
            bitrate_kbps: None,
            float: false,
        },
        Out {
            name: "sine_24_48000.wv",
            from: "sine_24_48000.flac",
            bits: 24,
            flags: 0,
            bitrate_kbps: None,
            float: false,
        },
        Out {
            name: "stereo_16_44100.wv",
            from: "stereo_16_44100.flac",
            bits: 16,
            flags: 0,
            bitrate_kbps: None,
            float: false,
        },
        // Hybrid without a correction file: the lossy half.
        Out {
            name: "sine_16_44100_hybrid.wv",
            from: "sine_16_44100.flac",
            bits: 16,
            flags: CONFIG_HYBRID_FLAG | CONFIG_BITRATE_KBPS,
            bitrate_kbps: Some(96.0),
            float: false,
        },
        Out {
            name: "sine_float_44100.wv",
            from: "sine_16_44100.flac",
            bits: 16,
            flags: 0,
            bitrate_kbps: None,
            float: true,
        },
    ];
    for o in outs {
        let mut dec = Decoder::open(&dir.join(o.from)).expect("open source");
        let info = dec.info().clone();
        let mut audio = Vec::new();
        while dec.read(&mut audio).expect("decode").is_some() {}
        let scale = f64::from(1u32 << (o.bits - 1));
        let mut ints: Vec<i32> = if o.float {
            // WavPack takes float samples as their 32-bit patterns.
            audio.iter().map(|&s| s.to_bits() as i32).collect()
        } else {
            audio
                .iter()
                .map(|&s| (f64::from(s) * scale).round() as i32)
                .collect()
        };
        let channels = i32::from(info.channels);
        let mut builder = WavpackWriter::create(dir.join(o.name))
            .expect("create")
            .add_num_channels(channels)
            .add_channel_mask(if channels == 1 { 4 } else { 3 })
            .add_sample_rate(info.sample_rate as i32)
            .add_block_samples(4410)
            .add_flags(o.flags);
        builder = if o.float {
            builder
                .add_bytes_per_sample(4)
                .add_bits_per_sample(32)
                .add_float_norm_exp(127)
        } else {
            builder
                .add_bytes_per_sample((o.bits + 7) / 8)
                .add_bits_per_sample(o.bits)
        };
        if let Some(kbps) = o.bitrate_kbps {
            builder = builder.add_bitrate(kbps);
        }
        let mut writer = builder.build().expect("build writer");
        writer.pack_samples(&mut ints).expect("pack");
        writer.flush().expect("flush");
        writer.close().expect("close");
        println!(
            "wrote {} ({} frames)",
            o.name,
            audio.len() / usize::from(info.channels)
        );
    }
}
