//! CUE sheets: the track list of an album ripped into one (or a few) files.
//!
//! Positions are in CD frames, 1/75 s, as the sheet writes them, so a range
//! lands on the exact sample at 44.1 and 48 kHz. A track runs from its
//! `INDEX 01` to the next one in the same file; a pre-gap (`INDEX 00`) is
//! left at the end of the track before, as CD players do.

use std::fs;
use std::io::Read;
use std::path::Path;

use echovault_protocol::{CueSheet, CueTrack, ReplayGainValues};

use crate::replaygain::Tags;

/// A sheet is text a few kilobytes long.
const MAX_SHEET_BYTES: u64 = 1 << 20;

/// Read and parse the sheet at `path`. Text that is not UTF-8 is taken as
/// Latin-1, which older rippers wrote.
pub fn read(path: &Path) -> Result<CueSheet, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_SHEET_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_SHEET_BYTES {
        return Err(format!("{}: too large for a CUE sheet", path.display()));
    }
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| e.into_bytes().iter().map(|&b| char::from(b)).collect());
    let folder = path.parent().unwrap_or(Path::new("."));
    parse(&text, folder).map_err(|e| format!("{}: {e}", path.display()))
}

/// A value, without its quotes if it has them.
fn unquote(value: &str) -> String {
    let value = value.trim();
    value
        .strip_prefix('"')
        .and_then(|v| v.split('"').next())
        .unwrap_or(value)
        .to_string()
}

/// `mm:ss:ff` in CD frames.
fn time(value: &str) -> Option<u64> {
    let mut parts = value.trim().split(':').map(|p| p.parse::<u64>().ok());
    let (m, s, f) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() || s >= 60 || f >= 75 {
        return None;
    }
    m.checked_mul(60 * 75)?.checked_add(s * 75 + f)
}

#[derive(Default)]
struct Pending {
    number: u32,
    title: Option<String>,
    performer: Option<String>,
    file: String,
    start: Option<u64>,
    gain: Vec<(String, String)>,
}

/// Parse a sheet whose relative file names are relative to `folder`. Lines
/// that are not understood are ignored; a sheet without a single playable
/// track is an error.
pub fn parse(text: &str, folder: &Path) -> Result<CueSheet, String> {
    let (mut title, mut performer, mut file) = (None, None, None::<String>);
    let mut tracks: Vec<Pending> = Vec::new();
    let mut in_track = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        let track = in_track.then(|| tracks.last_mut()).flatten();
        match word.to_ascii_uppercase().as_str() {
            "FILE" => {
                // `FILE "name" TYPE`; an unquoted name ends before the type.
                let name = if rest.starts_with('"') {
                    unquote(rest)
                } else {
                    rest.rsplit_once(char::is_whitespace)
                        .map_or(rest, |(name, _)| name)
                        .to_string()
                };
                file = Some(folder.join(name).to_string_lossy().into_owned());
                in_track = false;
            }
            "TRACK" => {
                let mut words = rest.split_whitespace();
                let number = words.next().and_then(|n| n.parse().ok());
                let audio = words
                    .next()
                    .is_some_and(|k| k.eq_ignore_ascii_case("AUDIO"));
                in_track = false;
                if let (Some(number), true) = (number, audio) {
                    let file = file.clone().ok_or("a track before any FILE")?;
                    tracks.push(Pending {
                        number,
                        file,
                        ..Pending::default()
                    });
                    in_track = true;
                }
            }
            "TITLE" => match track {
                Some(t) => t.title = Some(unquote(rest)),
                None => title = Some(unquote(rest)),
            },
            "PERFORMER" => match track {
                Some(t) => t.performer = Some(unquote(rest)),
                None => performer = Some(unquote(rest)),
            },
            "INDEX" => {
                let mut words = rest.split_whitespace();
                if let (Some(t), Some(1)) = (track, words.next().and_then(|n| n.parse().ok())) {
                    let at = words.next().and_then(time);
                    t.start = Some(at.ok_or_else(|| format!("bad time in `{line}`"))?);
                }
            }
            "REM" => {
                if let (Some(t), Some((key, value))) = (track, rest.split_once(char::is_whitespace))
                {
                    t.gain.push((key.to_string(), unquote(value)));
                }
            }
            _ => {}
        }
    }

    tracks.retain(|t| t.start.is_some());
    if tracks.is_empty() {
        return Err("no tracks".into());
    }
    let ends: Vec<Option<u64>> = (0..tracks.len())
        .map(|i| {
            let next = tracks.get(i + 1).filter(|n| n.file == tracks[i].file);
            next.and_then(|n| n.start)
                .filter(|&end| Some(end) > tracks[i].start)
        })
        .collect();
    let tracks = tracks
        .into_iter()
        .zip(ends)
        .map(|(t, end)| {
            let tags = Tags::from_raw(t.gain.iter().map(|(k, v)| (k.as_str(), v.clone())));
            CueTrack {
                number: t.number,
                title: t.title,
                performer: t.performer.or_else(|| performer.clone()),
                file: t.file,
                start: t.start.unwrap_or(0),
                end,
                replay_gain: (!tags.is_empty()).then_some(ReplayGainValues {
                    track_gain_db: tags.track_gain_db,
                    track_peak: tags.track_peak,
                    album_gain_db: tags.album_gain_db,
                    album_peak: tags.album_peak,
                }),
            }
        })
        .collect();
    Ok(CueSheet {
        title,
        performer,
        tracks,
    })
}
