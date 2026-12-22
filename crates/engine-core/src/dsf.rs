//! The `.dsf` container (Sony): little-endian, channels in 4096-byte blocks,
//! an ID3v2 tag wherever the header points.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::decoder::DecodeError;
use crate::dsd::{read_tag, Layout, Stream};

/// "DSD " chunk, "fmt " chunk and the "data" chunk's own header.
const HEADER_BYTES: u64 = 28 + 52 + 12;

/// Bytes per channel in one block; the format allows no other size.
const BLOCK: u64 = 4096;

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

pub(crate) fn read(file: &mut File, length: u64, path: &Path) -> Result<Stream, DecodeError> {
    let failed = |why: &str| DecodeError::Failed(format!("{}: {why}", path.display()));
    let unsupported = |why: &str| DecodeError::Unsupported(format!("{}: {why}", path.display()));

    let mut header = [0u8; HEADER_BYTES as usize];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|_| failed("too short to be a DSF file"))?;
    if &header[0..4] != b"DSD " || &header[28..32] != b"fmt " || le64(&header, 32) != 52 {
        return Err(failed("not a DSF file"));
    }
    if le32(&header, 40) != 1 || le32(&header, 44) != 0 {
        return Err(unsupported("unknown DSF version or compression"));
    }
    let channels = le32(&header, 52);
    let lsb_first = match le32(&header, 60) {
        1 => true,
        8 => false,
        _ => return Err(unsupported("unknown bit order")),
    };
    if u64::from(le32(&header, 72)) != BLOCK {
        return Err(unsupported("unsupported block size"));
    }
    if &header[80..84] != b"data" {
        return Err(failed("no data chunk"));
    }

    // A truncated file holds fewer whole block groups than it claims.
    let group = BLOCK * u64::from(channels.max(1));
    let present = (length - HEADER_BYTES) / group * BLOCK;
    let bytes = (le64(&header, 64) / 8).min(present);

    let tag_at = le64(&header, 20);
    let id3 = if tag_at >= HEADER_BYTES && tag_at < length {
        read_tag(file, tag_at, length - tag_at)
    } else {
        Vec::new()
    };

    Ok(Stream {
        channels,
        rate: le32(&header, 56),
        data_start: HEADER_BYTES,
        bytes,
        layout: Layout::Blocks(BLOCK),
        lsb_first,
        id3,
    })
}
