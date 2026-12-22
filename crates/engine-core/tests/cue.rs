//! CUE sheets: parsing, and playing one range of a file as a track.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use echovault_core::cue;
use echovault_core::decoder::Decoder;
use echovault_core::Engine;
use echovault_protocol::{Command, CueRange, Event, Request};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn drain(dec: &mut Decoder) -> Vec<f32> {
    let mut out = Vec::new();
    while dec.read(&mut out).unwrap().is_some() {}
    out
}

const SHEET: &str = "\u{feff}REM GENRE Test\r
PERFORMER \"The Band\"\r
TITLE \"The Album\"\r
FILE \"album.flac\" WAVE\r
  TRACK 01 AUDIO\r
    TITLE \"One\"\r
    INDEX 01 00:00:00\r
  TRACK 02 AUDIO\r
    TITLE \"Two\"\r
    PERFORMER \"Guest\"\r
    REM REPLAYGAIN_TRACK_GAIN -3.50 dB\r
    INDEX 00 03:59:00\r
    INDEX 01 04:01:37\r
FILE \"bonus.wav\" WAVE\r
  TRACK 03 AUDIO\r
    INDEX 01 00:02:00\r
";

#[test]
fn a_sheet_gives_its_tracks_with_their_ranges() {
    let sheet = cue::parse(SHEET, Path::new("music")).unwrap();
    assert_eq!(sheet.title.as_deref(), Some("The Album"));
    assert_eq!(sheet.performer.as_deref(), Some("The Band"));
    let t = &sheet.tracks;
    assert_eq!(t.len(), 3);
    assert_eq!(t[0].title.as_deref(), Some("One"));
    assert_eq!(t[0].performer.as_deref(), Some("The Band"));
    assert_eq!(Path::new(&t[0].file), Path::new("music").join("album.flac"));
    // A track ends where the next one in the same file starts (its INDEX 01).
    let two_starts = (4 * 60 + 1) * 75 + 37;
    assert_eq!((t[0].start, t[0].end), (0, Some(two_starts)));
    assert_eq!((t[1].start, t[1].end), (two_starts, None));
    assert_eq!(t[1].performer.as_deref(), Some("Guest"));
    assert_eq!(t[1].replay_gain.and_then(|g| g.track_gain_db), Some(-3.5));
    assert_eq!((t[2].number, t[2].start, t[2].end), (3, 150, None));
}

#[test]
fn nonsense_is_an_error() {
    for text in [
        "",
        "not a cue sheet",
        "TRACK 01 AUDIO\nINDEX 01 00:00:00",
        "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 99999999999999999999:00:00",
        "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:61:00",
    ] {
        assert!(cue::parse(text, Path::new(".")).is_err(), "{text:?}");
    }
}

#[test]
fn a_range_decodes_to_exactly_that_slice_of_the_file() {
    let path = fixture("stereo_16_44100.flac");
    let whole = drain(&mut Decoder::open(&path).unwrap());
    // 1/75 s is 588 frames at 44.1 kHz.
    let mut part = Decoder::open(&path).unwrap();
    part.set_range(CueRange {
        start: 7,
        end: Some(20),
    })
    .unwrap();
    assert_eq!(part.info().total_frames, Some(13 * 588));
    assert_eq!(part.position_frames(), 0);
    let want = &whole[7 * 588 * 2..20 * 588 * 2];
    assert!(drain(&mut part) == want);
    part.seek_frames(1_000).unwrap();
    assert_eq!(part.position_frames(), 1_000);
    assert!(drain(&mut part) == want[2_000..]);

    let mut tail = Decoder::open(&path).unwrap();
    tail.set_range(CueRange {
        start: 20,
        end: None,
    })
    .unwrap();
    assert!(drain(&mut tail) == whole[20 * 588 * 2..]);
}

#[test]
fn a_range_past_the_end_is_refused() {
    let mut dec = Decoder::open(&fixture("sine_16_44100.flac")).unwrap();
    for (start, end) in [(10_000, None), (10, Some(10)), (20, Some(10))] {
        assert!(dec.set_range(CueRange { start, end }).is_err(), "{start}");
    }
}

#[test]
fn read_cue_answers_with_the_sheet_and_tolerates_latin_1() {
    let path = std::env::temp_dir().join(format!("echovault-{}-l1.cue", std::process::id()));
    let mut text =
        b"TITLE \"Caf\xE9\"\nFILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n".to_vec();
    std::fs::write(&path, &mut text).unwrap();

    let (tx, events) = mpsc::channel();
    let mut engine = Engine::new(
        Box::new(|| {
            Box::new(echovault_output::NullSink::new(
                echovault_output::Pace::Unpaced,
            ))
        }),
        tx,
    );
    let request = Request {
        id: Some(4),
        command: Command::ReadCue {
            path: path.to_string_lossy().into_owned(),
        },
    };
    engine.handle(request);
    match events.recv_timeout(Duration::from_secs(5)).unwrap() {
        Event::CueSheet { id, sheet } => {
            assert_eq!(id, Some(4));
            assert_eq!(sheet.title.as_deref(), Some("Café"));
            assert_eq!(sheet.tracks.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}
