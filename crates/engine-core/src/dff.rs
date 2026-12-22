//! The `.dff` container (Philips DSDIFF): big-endian chunks, channels
//! interleaved byte by byte, earliest sample in the most significant bit.
//! DST compression is not supported.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::decoder::DecodeError;
use crate::dsd::{read_tag, Layout, Stream};

/// Far more chunks than a real file has: a bound against endless loops.
const MAX_CHUNKS: usize = 1000;

/// The id and body length of the chunk at `at`, or `None` past the end.
fn chunk_at(file: &mut File, at: u64, length: u64) -> Option<([u8; 4], u64)> {
    if at.checked_add(12)? > length {
        return None;
    }
    let mut header = [0u8; 12];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut header).ok()?;
    let (id, size) = header.split_first_chunk::<4>()?;
    Some((*id, u64::from_be_bytes(*size.first_chunk::<8>()?)))
}

/// Where the chunk after this one starts (bodies are padded to even lengths).
fn after(at: u64, size: u64) -> u64 {
    at.saturating_add(12)
        .saturating_add(size)
        .saturating_add(size & 1)
}

fn bytes_at<const N: usize>(file: &mut File, at: u64) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut out).ok()?;
    Some(out)
}

pub(crate) fn read(file: &mut File, length: u64, path: &Path) -> Result<Stream, DecodeError> {
    let failed = |why: &str| DecodeError::Failed(format!("{}: {why}", path.display()));
    let unsupported = |why: &str| DecodeError::Unsupported(format!("{}: {why}", path.display()));

    if bytes_at::<4>(file, 12) != Some(*b"DSD ") {
        return Err(failed("not a DSDIFF file"));
    }
    let (mut rate, mut channels, mut data) = (None, None, None);
    let mut id3 = Vec::new();
    let mut at = 16;
    for _ in 0..MAX_CHUNKS {
        let Some((id, size)) = chunk_at(file, at, length) else {
            break;
        };
        let body = at + 12;
        // A truncated file cuts its last chunk short.
        let present = size.min(length - body);
        match &id {
            b"PROP" => {
                let end = body + present;
                let mut inner = body + 4;
                for _ in 0..MAX_CHUNKS {
                    let Some((id, size)) = chunk_at(file, inner, end) else {
                        break;
                    };
                    match &id {
                        b"FS  " => {
                            rate = bytes_at::<4>(file, inner + 12).map(u32::from_be_bytes);
                        }
                        b"CHNL" => {
                            channels = bytes_at::<2>(file, inner + 12).map(u16::from_be_bytes);
                        }
                        b"CMPR" if bytes_at::<4>(file, inner + 12) != Some(*b"DSD ") => {
                            return Err(unsupported("DST-compressed DSDIFF is not supported"));
                        }
                        _ => {}
                    }
                    inner = after(inner, size);
                }
            }
            b"DSD " => data = Some((body, present)),
            b"DST " => return Err(unsupported("DST-compressed DSDIFF is not supported")),
            b"ID3 " => id3 = read_tag(file, body, present),
            _ => {}
        }
        at = after(at, size);
    }

    let channels = u32::from(channels.ok_or_else(|| failed("no channel count"))?);
    let (data_start, size) = data.ok_or_else(|| failed("no DSD data"))?;
    Ok(Stream {
        channels,
        rate: rate.ok_or_else(|| failed("no sample rate"))?,
        data_start,
        bytes: size / u64::from(channels.max(1)),
        layout: Layout::Interleaved,
        lsb_first: false,
        id3,
    })
}
