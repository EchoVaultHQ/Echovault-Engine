//! Converting the engine's `f32` samples to the integers an exclusive-mode
//! device takes. Platform-independent and allocation-free, so it is tested in
//! CI and safe to call from a device loop.
//!
//! A sample `x` in -1.0..=1.0 becomes `round(x * 2^(n-1))` clamped to the
//! range of an `n`-bit integer. For a source of at most 24 bits that is exact:
//! the decoder made `x` by dividing an integer by `2^(n-1)`, and an `f32` has a
//! 24-bit significand, so the round trip gives the original integer back.

/// How samples are laid out in the device's buffer, little endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackFormat {
    /// 16-bit integer in a 16-bit container.
    I16,
    /// 24-bit integer in a 24-bit (3 byte) container.
    I24Packed,
    /// 24-bit integer left-justified in a 32-bit container (low byte zero).
    I24In32,
    /// 24-bit integer in the low three bytes of a 32-bit container, sign
    /// extended (ALSA's `S24_LE`).
    I24Low32,
    /// 32-bit integer.
    I32,
}

impl PackFormat {
    /// Bytes one sample takes in the device's buffer.
    pub fn container_bytes(self) -> usize {
        match self {
            PackFormat::I16 => 2,
            PackFormat::I24Packed => 3,
            PackFormat::I24In32 | PackFormat::I24Low32 | PackFormat::I32 => 4,
        }
    }

    /// Bits of audio in a sample.
    pub fn bits(self) -> u16 {
        match self {
            PackFormat::I16 => 16,
            PackFormat::I24Packed | PackFormat::I24In32 | PackFormat::I24Low32 => 24,
            PackFormat::I32 => 32,
        }
    }
}

/// Converts blocks of `f32` to a [`PackFormat`], with optional TPDF dither.
pub struct Packer {
    format: PackFormat,
    dither: bool,
    rng: u64,
}

impl Packer {
    /// `dither` adds triangular noise of one least-significant bit before
    /// rounding. Use it only when the device has fewer bits than the source,
    /// so that the truncation error is noise instead of distortion. Never when
    /// the source fits: it would change samples that were already exact.
    pub fn new(format: PackFormat, dither: bool) -> Self {
        Packer {
            format,
            dither,
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    pub fn format(&self) -> PackFormat {
        self.format
    }

    /// A uniform value in [0, 1) from a xorshift generator. Not for security;
    /// it only has to be cheap and not correlated with the music.
    fn uniform(&mut self) -> f64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Pack `src` into `dst`, which must hold exactly `src.len()` samples in
    /// this format. Panics if it does not (a caller bug, not a data error).
    pub fn pack(&mut self, src: &[f32], dst: &mut [u8]) {
        let width = self.format.container_bytes();
        assert_eq!(dst.len(), src.len() * width, "destination size");
        let bits = self.format.bits();
        // Scale to the integer range of the sample's real bits.
        let scale = (1u64 << (bits - 1)) as f64;
        let max = scale - 1.0;
        for (sample, out) in src.iter().zip(dst.chunks_exact_mut(width)) {
            let mut v = f64::from(*sample) * scale;
            if self.dither {
                v += self.uniform() - self.uniform();
            }
            let v = v.round().clamp(-scale, max) as i64;
            match self.format {
                PackFormat::I16 => out.copy_from_slice(&(v as i16).to_le_bytes()),
                PackFormat::I24Packed => out.copy_from_slice(&(v as i32).to_le_bytes()[..3]),
                PackFormat::I24In32 => out.copy_from_slice(&((v as i32) << 8).to_le_bytes()),
                PackFormat::I24Low32 => out.copy_from_slice(&(v as i32).to_le_bytes()),
                PackFormat::I32 => out.copy_from_slice(&(v as i32).to_le_bytes()),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::chunks_exact_to_as_chunks)] // as_chunks needs a newer MSRV
mod tests {
    use super::*;

    fn pack(format: PackFormat, dither: bool, src: &[f32]) -> Vec<u8> {
        let mut out = vec![0u8; src.len() * format.container_bytes()];
        Packer::new(format, dither).pack(src, &mut out);
        out
    }

    /// What the decoder makes of an `n`-bit integer.
    fn from_int(v: i32, bits: u32) -> f32 {
        v as f32 / (1u64 << (bits - 1)) as f32
    }

    #[test]
    fn sixteen_bit_round_trips_every_value() {
        let ints: Vec<i32> = (-32768..=32767).collect();
        let src: Vec<f32> = ints.iter().map(|&v| from_int(v, 16)).collect();
        let out = pack(PackFormat::I16, false, &src);
        let back: Vec<i32> = out
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as i32)
            .collect();
        assert_eq!(back, ints);
    }

    #[test]
    fn twenty_four_bit_round_trips_in_both_containers() {
        // Every 97th value across the whole range, plus the extremes.
        let mut ints: Vec<i32> = (-8_388_608..=8_388_607).step_by(97).collect();
        ints.extend([-8_388_608, -1, 0, 1, 8_388_607]);
        let src: Vec<f32> = ints.iter().map(|&v| from_int(v, 24)).collect();

        let packed = pack(PackFormat::I24Packed, false, &src);
        let back: Vec<i32> = packed
            .chunks_exact(3)
            .map(|b| {
                i32::from_le_bytes([b[0], b[1], b[2], if b[2] & 0x80 != 0 { 0xFF } else { 0 }])
            })
            .collect();
        assert_eq!(back, ints, "24 in 24");

        let wide = pack(PackFormat::I24In32, false, &src);
        let back: Vec<i32> = wide
            .chunks_exact(4)
            .map(|b| {
                assert_eq!(b[0], 0, "the low byte of a 24-in-32 sample is zero");
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 8
            })
            .collect();
        assert_eq!(back, ints, "24 in 32");

        // ALSA's S24_LE: the value itself, sign extended, in 32 bits.
        let low = pack(PackFormat::I24Low32, false, &src);
        let back: Vec<i32> = low
            .chunks_exact(4)
            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        assert_eq!(back, ints, "24 in the low bytes of 32");
    }

    #[test]
    fn full_scale_does_not_wrap() {
        for (format, max, min) in [
            (PackFormat::I16, i16::MAX as i64, i16::MIN as i64),
            (PackFormat::I32, i32::MAX as i64, i32::MIN as i64),
        ] {
            let out = pack(format, false, &[1.0, -1.0, 2.0, -2.0]);
            let w = format.container_bytes();
            let val = |i: usize| -> i64 {
                let b = &out[i * w..(i + 1) * w];
                match format {
                    PackFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as i64,
                    _ => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64,
                }
            };
            assert_eq!(val(0), max, "{format:?} +1.0 clamps to the top");
            assert_eq!(val(1), min);
            assert_eq!(val(2), max, "{format:?} over-range clamps, not wraps");
            assert_eq!(val(3), min);
        }
    }

    #[test]
    fn thirty_two_bit_keeps_a_24_bit_source_exactly() {
        let ints = [-8_388_608i32, -12345, 0, 1, 7_654_321];
        let src: Vec<f32> = ints.iter().map(|&v| from_int(v, 24)).collect();
        let out = pack(PackFormat::I32, false, &src);
        let back: Vec<i32> = out
            .chunks_exact(4)
            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 8)
            .collect();
        assert_eq!(back, ints);
    }

    #[test]
    fn without_dither_the_output_is_deterministic_and_silence_stays_silent() {
        let out = pack(PackFormat::I16, false, &[0.0; 64]);
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn dither_is_one_lsb_wide_and_averages_out() {
        // A level between two 16-bit steps: 0.3 LSB above zero. Dithered, the
        // output must be 0 or 1 (never further away) and average near 0.3.
        let level = 0.3 / 32768.0;
        let src = vec![level as f32; 200_000];
        let out = pack(PackFormat::I16, true, &src);
        let values: Vec<i32> = out
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as i32)
            .collect();
        assert!(
            values.iter().all(|v| (-1..=1).contains(v)),
            "dither stays within one step"
        );
        let mean = values.iter().map(|&v| f64::from(v)).sum::<f64>() / values.len() as f64;
        assert!((mean - 0.3).abs() < 0.02, "mean {mean}");
        // Without dither the same level just rounds away.
        let plain = pack(PackFormat::I16, false, &src);
        assert!(plain.iter().all(|&b| b == 0));
    }
}
