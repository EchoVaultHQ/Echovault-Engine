//! Writes small `.dsf` files: sines run through a second-order sigma-delta
//! modulator, so the tests need no binary fixtures.
//! Each test file uses its own part of this.

#![allow(dead_code)]

use std::path::PathBuf;

const BLOCK: usize = 4096;

#[derive(Clone)]
pub struct Dsf {
    pub rate: u32,
    /// One frequency per channel.
    pub tones: Vec<f64>,
    /// DSD samples per channel.
    pub samples: u64,
    pub msb_first: bool,
}

impl Dsf {
    pub fn new(rate: u32, tones: &[f64], seconds: f64) -> Dsf {
        Dsf {
            rate,
            tones: tones.to_vec(),
            samples: (f64::from(rate) * seconds) as u64,
            msb_first: false,
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let channels = self.tones.len();
        let packed: Vec<Vec<u8>> = self.tones.iter().map(|&f| self.modulate(f)).collect();
        let blocks = packed[0].len().div_ceil(BLOCK);
        let data_len = (blocks * BLOCK * channels) as u64;

        let mut out = Vec::new();
        out.extend_from_slice(b"DSD ");
        out.extend_from_slice(&28u64.to_le_bytes());
        out.extend_from_slice(&(28 + 52 + 12 + data_len).to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());

        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&52u64.to_le_bytes());
        for v in [
            1,
            0,
            channels as u32,
            channels as u32,
            self.rate,
            if self.msb_first { 8 } else { 1 },
        ] {
            out.extend_from_slice(&u32::to_le_bytes(v));
        }
        out.extend_from_slice(&self.samples.to_le_bytes());
        out.extend_from_slice(&(BLOCK as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        out.extend_from_slice(b"data");
        out.extend_from_slice(&(12 + data_len).to_le_bytes());
        for block in 0..blocks {
            for channel in &packed {
                let start = block * BLOCK;
                let end = (start + BLOCK).min(channel.len());
                out.extend_from_slice(&channel[start..end]);
                out.resize(out.len() + BLOCK - (end - start), 0);
            }
        }
        out
    }

    fn modulate(&self, freq: f64) -> Vec<u8> {
        let mut bytes = vec![0u8; (self.samples as usize).div_ceil(8)];
        let (mut a, mut b, mut y) = (0.0f64, 0.0f64, 0.0f64);
        for i in 0..self.samples as usize {
            let phase = std::f64::consts::TAU * freq * i as f64 / f64::from(self.rate);
            a += 0.5 * phase.sin() - y;
            b += a - y;
            y = if b >= 0.0 { 1.0 } else { -1.0 };
            if y > 0.0 {
                let bit = if self.msb_first { 7 - i % 8 } else { i % 8 };
                bytes[i / 8] |= 1 << bit;
            }
        }
        bytes
    }

    pub fn write(&self, name: &str) -> PathBuf {
        write_bytes(name, &self.bytes())
    }
}

pub fn write_bytes(name: &str, bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("echovault-{}-{name}", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    path
}

/// One DSDIFF chunk: id, big-endian length, body, padded to an even length.
pub fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(body.len() as u64).to_be_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
    out
}

impl Dsf {
    /// The same audio as a `.dff` file: channels interleaved byte by byte,
    /// earliest sample in the most significant bit.
    pub fn dff(&self, compression: &[u8; 4]) -> Vec<u8> {
        let mut source = self.clone();
        source.msb_first = true;
        let packed: Vec<Vec<u8>> = source.tones.iter().map(|&f| source.modulate(f)).collect();
        let data: Vec<u8> = (0..packed[0].len())
            .flat_map(|i| packed.iter().map(move |c| c[i]))
            .collect();

        let mut channels = (self.tones.len() as u16).to_be_bytes().to_vec();
        for i in 0..self.tones.len() {
            channels.extend_from_slice(if i == 0 { b"SLFT" } else { b"SRGT" });
        }
        let mut properties = b"SND ".to_vec();
        properties.extend(chunk(b"FS  ", &self.rate.to_be_bytes()));
        properties.extend(chunk(b"CHNL", &channels));
        properties.extend(chunk(b"CMPR", &[&compression[..], &[1, b'x']].concat()));

        let mut body = b"DSD ".to_vec();
        body.extend(chunk(b"FVER", &0x0105_0000u32.to_be_bytes()));
        body.extend(chunk(b"PROP", &properties));
        // An odd-sized chunk before the audio, to check the padding is skipped.
        body.extend(chunk(b"COMT", &[0, 0, 0]));
        body.extend(chunk(b"DSD ", &data));
        chunk(b"FRM8", &body)
    }
}
