//! Encoder delay and padding for MP4 / M4A files.
//!
//! AAC encoders put about 1024 frames of priming in front of the audio and pad
//! the last packet. Symphonia's MP4 reader reports neither, so decoding such a
//! file as is plays a short silence first and a stray tail last, which is
//! audible between gapless tracks. Two places record the real boundaries:
//!
//! 1. the `iTunSMPB` tag iTunes (and most taggers) write, which holds the
//!    delay, the padding and the exact number of playable frames;
//! 2. the track's edit list (`elst`), which ffmpeg writes: the first entry's
//!    media time is the delay and its duration is the playable length.
//!
//! `iTunSMPB` wins when both exist. Anything this module does not understand
//! returns `None`, which leaves the file decoding exactly as before.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Frames at the track's own sample rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gapless {
    /// Frames to drop from the start of the decoded stream.
    pub delay: u64,
    /// Frames to play after the delay.
    pub length: u64,
}

/// `moov` boxes are small (tens of KB even for long files); refuse anything absurd.
const MAX_MOOV: u64 = 64 * 1024 * 1024;

/// Read the gapless information of the MP4 file at `path`, if it has any.
/// `sample_rate` is the decoded rate, used to convert the file's time scales.
pub fn read(path: &Path, sample_rate: u32) -> Option<Gapless> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut head = [0u8; 16];
        let got = file.read(&mut head).ok()?;
        if got < 8 {
            return None;
        }
        let (size, header) = match u32::from_be_bytes(head[0..4].try_into().ok()?) {
            0 => (len - pos, 8),
            1 if got >= 16 => (u64::from_be_bytes(head[8..16].try_into().ok()?), 16),
            n => (u64::from(n), 8),
        };
        if size < header || pos + size > len {
            return None;
        }
        // Raw ADTS and other non-MP4 AAC files do not start with `ftyp`.
        if pos == 0 && &head[4..8] != b"ftyp" {
            return None;
        }
        if &head[4..8] == b"moov" {
            let body = size - header;
            if body > MAX_MOOV {
                return None;
            }
            let mut buf = vec![0u8; body as usize];
            file.seek(SeekFrom::Start(pos + header)).ok()?;
            file.read_exact(&mut buf).ok()?;
            return parse_moov(&buf, sample_rate);
        }
        pos += size;
    }
    None
}

/// Iterate the boxes in `buf`: `(type, body)`. Stops at the first malformed one.
fn boxes(buf: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let rest = buf.get(pos..)?;
        if rest.len() < 8 {
            return None;
        }
        let mut size = u64::from(u32::from_be_bytes(rest[0..4].try_into().ok()?));
        let typ: [u8; 4] = rest[4..8].try_into().ok()?;
        let mut header = 8usize;
        if size == 1 {
            size = u64::from_be_bytes(rest.get(8..16)?.try_into().ok()?);
            header = 16;
        } else if size == 0 {
            size = rest.len() as u64;
        }
        let size = usize::try_from(size).ok()?;
        if size < header || size > rest.len() {
            return None;
        }
        pos += size;
        Some((typ, &rest[header..size]))
    })
}

fn child<'a>(buf: &'a [u8], typ: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(buf).find(|(t, _)| t == typ).map(|(_, b)| b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// `(timescale, duration)` of an `mvhd` or `mdhd` box body.
fn time_header(b: &[u8]) -> Option<(u64, u64)> {
    match *b.first()? {
        0 => Some((u64::from(be32(b, 12)?), u64::from(be32(b, 16)?))),
        1 => Some((u64::from(be32(b, 20)?), be64(b, 24)?)),
        _ => None,
    }
}

/// `ticks` of a `timescale` clock, in frames at `sample_rate`, rounded.
fn to_frames(ticks: u64, timescale: u64, sample_rate: u32) -> Option<u64> {
    if timescale == 0 {
        return None;
    }
    let n = u128::from(ticks) * u128::from(sample_rate) + u128::from(timescale) / 2;
    u64::try_from(n / u128::from(timescale)).ok()
}

fn parse_moov(moov: &[u8], sample_rate: u32) -> Option<Gapless> {
    let movie_scale = child(moov, b"mvhd").and_then(time_header).map(|(s, _)| s);

    // The first sound track.
    let trak = boxes(moov)
        .filter(|(t, _)| t == b"trak")
        .map(|(_, b)| b)
        .find(|trak| {
            child(trak, b"mdia")
                .and_then(|m| child(m, b"hdlr"))
                .and_then(|h| h.get(8..12))
                == Some(b"soun".as_slice())
        })?;
    let mdia = child(trak, b"mdia")?;
    let (media_scale, media_duration) = child(mdia, b"mdhd").and_then(time_header)?;
    let media_frames = to_frames(media_duration, media_scale, sample_rate)?;

    let gapless = itunes_smpb(moov)
        .or_else(|| edit_list(trak, movie_scale?, media_scale, media_frames, sample_rate))?;

    // A delay or length the stream cannot satisfy means the numbers are wrong.
    if gapless.length == 0 || gapless.delay >= media_frames {
        return None;
    }
    Some(Gapless {
        delay: gapless.delay,
        length: gapless.length.min(media_frames - gapless.delay),
    })
}

/// `moov/udta/meta/ilst/----` with `mean` = `com.apple.iTunes`, `name` = `iTunSMPB`.
fn itunes_smpb(moov: &[u8]) -> Option<Gapless> {
    let udta = child(moov, b"udta")?;
    // `meta` is a full box: four bytes of version and flags come first.
    let meta = child(udta, b"meta")?.get(4..)?;
    let ilst = child(meta, b"ilst")?;
    for (typ, item) in boxes(ilst) {
        if &typ != b"----" {
            continue;
        }
        let name = child(item, b"name").and_then(|b| b.get(4..));
        if name != Some(b"iTunSMPB".as_slice()) {
            continue;
        }
        // `data`: type and locale (8 bytes), then the text.
        let text = std::str::from_utf8(child(item, b"data")?.get(8..)?).ok()?;
        return parse_smpb(text);
    }
    None
}

/// `" 00000000 00000840 000001F4 0000000000A5F5C4 ..."`: the second field is
/// the delay, the third the padding and the fourth the playable length.
fn parse_smpb(text: &str) -> Option<Gapless> {
    let mut fields = text.split_whitespace();
    fields.next()?;
    let delay = u64::from_str_radix(fields.next()?, 16).ok()?;
    let _padding = fields.next()?;
    let length = u64::from_str_radix(fields.next()?, 16).ok()?;
    Some(Gapless { delay, length })
}

/// The track's edit list, when it is a single plain edit. Several edits or
/// empty edits (a silent lead-in) are left alone rather than guessed at.
fn edit_list(
    trak: &[u8],
    movie_scale: u64,
    media_scale: u64,
    media_frames: u64,
    sample_rate: u32,
) -> Option<Gapless> {
    let elst = child(child(trak, b"edts")?, b"elst")?;
    let version = *elst.first()?;
    let count = be32(elst, 4)?;
    if count != 1 {
        return None;
    }
    let (segment, media_time) = match version {
        0 => (u64::from(be32(elst, 8)?), i64::from(be32(elst, 12)? as i32)),
        1 => (be64(elst, 8)?, be64(elst, 16)? as i64),
        _ => return None,
    };
    if media_time < 0 {
        return None;
    }
    let delay = to_frames(media_time as u64, media_scale, sample_rate)?;
    // A segment of 0 means "to the end of the media".
    let length = if segment == 0 {
        media_frames.checked_sub(delay)?
    } else {
        to_frames(segment, movie_scale, sample_rate)?
    };
    // Nothing to trim: an edit that covers the whole stream from the start.
    if delay == 0 && length >= media_frames {
        return None;
    }
    Some(Gapless { delay, length })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        v
    }

    fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn mvhd(scale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 100];
        b[12..16].copy_from_slice(&scale.to_be_bytes());
        b[16..20].copy_from_slice(&duration.to_be_bytes());
        mk(b"mvhd", &b)
    }

    fn mdhd(scale: u32, duration: u32) -> Vec<u8> {
        let mut b = vec![0u8; 24];
        b[12..16].copy_from_slice(&scale.to_be_bytes());
        b[16..20].copy_from_slice(&duration.to_be_bytes());
        mk(b"mdhd", &b)
    }

    fn hdlr(kind: &[u8; 4]) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 13]);
        mk(b"hdlr", &b)
    }

    fn elst_v0(entries: &[(u32, i32)]) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (dur, time) in entries {
            b.extend_from_slice(&dur.to_be_bytes());
            b.extend_from_slice(&time.to_be_bytes());
            b.extend_from_slice(&[0, 1, 0, 0]);
        }
        mk(b"elst", &b)
    }

    fn trak(kind: &[u8; 4], media_scale: u32, media_dur: u32, elst: Option<Vec<u8>>) -> Vec<u8> {
        let mdia = mk(b"mdia", &cat(&[mdhd(media_scale, media_dur), hdlr(kind)]));
        match elst {
            Some(e) => mk(b"trak", &cat(&[mk(b"edts", &e), mdia])),
            None => mk(b"trak", &mdia),
        }
    }

    fn smpb(delay: u32, padding: u32, total: u64) -> Vec<u8> {
        let text = format!(
            " 00000000 {delay:08X} {padding:08X} {total:016X} 00000000 00000000 00000000 00000000"
        );
        let mean = mk(b"mean", &[&[0u8; 4][..], b"com.apple.iTunes"].concat());
        let name = mk(b"name", &[&[0u8; 4][..], b"iTunSMPB"].concat());
        let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
        data.extend_from_slice(text.as_bytes());
        mk(b"----", &cat(&[mean, name, mk(b"data", &data)]))
    }

    fn udta_with(items: Vec<u8>) -> Vec<u8> {
        let meta = [&[0u8; 4][..], &mk(b"hdlr", &[0; 25]), &mk(b"ilst", &items)].concat();
        mk(b"udta", &mk(b"meta", &meta))
    }

    // 44.1 kHz everywhere: the movie and media time scales are both 44100.
    const RATE: u32 = 44_100;

    fn parse(parts: &[Vec<u8>]) -> Option<Gapless> {
        parse_moov(&cat(parts), RATE)
    }

    #[test]
    fn a_file_with_no_information_is_left_alone() {
        let moov = [mvhd(44_100, 23_552), trak(b"soun", 44_100, 23_552, None)];
        assert_eq!(parse(&moov), None);
    }

    #[test]
    fn an_edit_list_gives_the_delay_and_length() {
        // What ffmpeg writes: skip the 1024 priming, play 22050 frames.
        let moov = [
            mvhd(44_100, 22_050),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(22_050, 1024)]))),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1024,
                length: 22_050
            })
        );
    }

    #[test]
    fn an_edit_list_that_only_trims_the_end_still_counts() {
        let moov = [
            mvhd(44_100, 23_074),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(23_074, 0)]))),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 0,
                length: 23_074
            })
        );
    }

    #[test]
    fn an_edit_that_covers_everything_changes_nothing() {
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(23_552, 0)]))),
        ];
        assert_eq!(parse(&moov), None);
    }

    #[test]
    fn time_scales_are_converted_to_frames() {
        // Movie clock at 1000 Hz, media clock at 48000 Hz, decoded at 48000.
        let moov = [
            mvhd(1000, 500),
            trak(b"soun", 48_000, 26_000, Some(elst_v0(&[(500, 1024)]))),
        ];
        assert_eq!(
            parse_moov(&cat(&moov), 48_000),
            Some(Gapless {
                delay: 1024,
                length: 24_000
            })
        );
    }

    #[test]
    fn several_edits_or_an_empty_edit_are_not_guessed_at() {
        let two = [
            mvhd(44_100, 100),
            trak(
                b"soun",
                44_100,
                23_552,
                Some(elst_v0(&[(10, 0), (10, 5000)])),
            ),
        ];
        assert_eq!(parse(&two), None);
        let empty = [
            mvhd(44_100, 100),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(22_050, -1)]))),
        ];
        assert_eq!(parse(&empty), None);
    }

    #[test]
    fn itunsmpb_gives_the_delay_and_length() {
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 23_552, None),
            udta_with(smpb(1024, 478, 22_050)),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1024,
                length: 22_050
            })
        );
    }

    #[test]
    fn itunsmpb_wins_over_the_edit_list() {
        let moov = [
            mvhd(44_100, 23_074),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(23_074, 0)]))),
            udta_with(smpb(1105, 1037, 22_050)),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1105,
                length: 22_050
            })
        );
    }

    #[test]
    fn other_ilst_items_are_skipped() {
        let tool = mk(b"\xa9too", &mk(b"data", &[0, 0, 0, 1, 0, 0, 0, 0, b'x']));
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 23_552, None),
            udta_with(cat(&[tool, smpb(1024, 478, 22_050)])),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1024,
                length: 22_050
            })
        );
    }

    #[test]
    fn numbers_the_stream_cannot_satisfy_are_ignored() {
        // A delay beyond the end of the media.
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 23_552, None),
            udta_with(smpb(99_999, 0, 100)),
        ];
        assert_eq!(parse(&moov), None);
        // A length of zero.
        let zero = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 23_552, None),
            udta_with(smpb(1024, 0, 0)),
        ];
        assert_eq!(parse(&zero), None);
    }

    #[test]
    fn a_length_longer_than_the_media_is_clamped() {
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"soun", 44_100, 5_000, None),
            udta_with(smpb(1024, 0, 22_050)),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1024,
                length: 3_976
            })
        );
    }

    #[test]
    fn only_the_sound_track_counts() {
        let moov = [
            mvhd(44_100, 23_552),
            trak(b"vide", 90_000, 1, Some(elst_v0(&[(1, 0)]))),
            trak(b"soun", 44_100, 23_552, Some(elst_v0(&[(22_050, 1024)]))),
        ];
        assert_eq!(
            parse(&moov),
            Some(Gapless {
                delay: 1024,
                length: 22_050
            })
        );
    }

    #[test]
    fn garbage_does_not_panic() {
        for bytes in [vec![], vec![0; 3], vec![0xff; 40], mk(b"moov", &[1, 2, 3])] {
            assert_eq!(parse_moov(&bytes, RATE), None);
        }
        // Truncated smpb text.
        assert_eq!(parse_smpb(" 00000000 4"), None);
        assert_eq!(parse_smpb(" zz zz zz zz"), None);
    }
}
