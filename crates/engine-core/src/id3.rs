//! Just enough ID3v2 (2.3 and 2.4) to find ReplayGain in a DSF file: the
//! `TXXX` text frames. Titles and artists are the app's job.

/// The (description, value) pair of every readable `TXXX` frame. Damaged or
/// unsupported input ends the list early.
pub fn user_text(tag: &[u8]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let Some((&[b'I', b'D', b'3', version, _, flags], rest)) = tag.split_first_chunk::<6>() else {
        return pairs;
    };
    // Unsynchronised and extended-header tags are rare enough to skip.
    if !matches!(version, 3 | 4) || flags & 0xC0 != 0 {
        return pairs;
    }
    let Some((&size, mut frames)) = rest.split_first_chunk::<4>() else {
        return pairs;
    };
    frames = &frames[..frames.len().min(synchsafe(size))];
    while let Some((header, body)) = frames.split_first_chunk::<10>() {
        let size = [header[4], header[5], header[6], header[7]];
        let size = if version == 4 {
            synchsafe(size)
        } else {
            u32::from_be_bytes(size) as usize
        };
        if header[0] == 0 || size > body.len() {
            break;
        }
        if &header[..4] == b"TXXX" {
            if let Some((&encoding, text)) = body[..size].split_first() {
                if let Some(pair) = decode_pair(encoding, text) {
                    pairs.push(pair);
                }
            }
        }
        frames = &body[size..];
    }
    pairs
}

fn synchsafe(bytes: [u8; 4]) -> usize {
    bytes
        .iter()
        .fold(0, |n, &b| (n << 7) | usize::from(b & 0x7F))
}

/// A `TXXX` body after its encoding byte: description, terminator, value.
fn decode_pair(encoding: u8, text: &[u8]) -> Option<(String, String)> {
    let decoded = match encoding {
        0 => text.iter().map(|&b| char::from(b)).collect(),
        3 => String::from_utf8_lossy(text).into_owned(),
        // UTF-16, with a byte-order mark per string (1) or big-endian (2).
        1 | 2 => {
            let mut big = encoding == 2;
            let units = text.chunks(2).filter_map(|c| match *c {
                [0xFF, 0xFE] => {
                    big = false;
                    None
                }
                [0xFE, 0xFF] => {
                    big = true;
                    None
                }
                [a, b] if big => Some(u16::from_be_bytes([a, b])),
                [a, b] => Some(u16::from_le_bytes([a, b])),
                _ => None,
            });
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect::<String>()
        }
        _ => return None,
    };
    let (key, value) = decoded.split_once('\0')?;
    Some((key.into(), value.trim_end_matches('\0').into()))
}
