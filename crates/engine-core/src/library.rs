//! `library_scan`: walk music folders and describe every audio file in them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::UNIX_EPOCH;

use echovault_protocol::{Event, KnownFile, LibraryTags};
use sha2::{Digest, Sha256};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag, StandardVisualKey};
use walkdir::WalkDir;

use crate::decoder::Decoder;

/// Files are worked in chunks so events stay in path order and stream steadily.
const CHUNK: usize = 64;

pub struct Scan {
    pub id: Option<u64>,
    pub roots: Vec<String>,
    pub extensions: Vec<String>,
    pub cover_dir: String,
    pub known: Vec<KnownFile>,
}

struct Found {
    path: PathBuf,
    dir: String,
}

#[derive(Default)]
struct Walk {
    /// Keyed by path: sorted, and one entry when roots overlap.
    files: BTreeMap<String, Found>,
    dirs: BTreeSet<String>,
    errors: Vec<(String, String)>,
}

pub fn run(scan: Scan, emit: &mut dyn FnMut(Event), cancel: &AtomicBool) {
    let id = scan.id;
    let known: HashMap<&str, &KnownFile> =
        scan.known.iter().map(|k| (k.path.as_str(), k)).collect();
    let extensions: Vec<String> = scan.extensions.iter().map(|e| e.to_lowercase()).collect();
    let Some(walk) = walk(&scan.roots, &extensions, &known, cancel) else {
        return;
    };

    emit(Event::LibraryTotal {
        id,
        total: walk.files.len() as u64,
    });
    for path in walk.dirs {
        emit(Event::LibraryDir { id, path });
    }
    for (path, message) in walk.errors {
        emit(Event::LibraryError { id, path, message });
    }

    let files: Vec<(String, Found)> = walk.files.into_iter().collect();
    let threads = threads();
    for chunk in files.chunks(CHUNK) {
        let next = AtomicUsize::new(0);
        let results: Vec<Mutex<Option<Event>>> = chunk.iter().map(|_| Mutex::new(None)).collect();
        thread::scope(|s| {
            for _ in 0..threads.min(chunk.len()) {
                let work = || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, found)) = chunk.get(i) else {
                        break;
                    };
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let event = guard(scan.id, path, || {
                        describe(&scan, path, found, known.get(path.as_str()).copied())
                    });
                    *results[i].lock().unwrap() = Some(event);
                };
                thread::Builder::new()
                    .name(WORKER_THREAD.into())
                    .spawn_scoped(s, work)
                    .expect("spawn library worker");
            }
        });
        // A cancelled scan must not look complete.
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        for event in results {
            if let Some(event) = event.into_inner().unwrap() {
                emit(event);
            }
        }
    }
    emit(Event::LibraryDone { id });
}

/// A parser that panics on one broken file must not end the whole scan.
fn guard(id: Option<u64>, path: &str, work: impl FnOnce() -> Event) -> Event {
    panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| Event::LibraryError {
        id,
        path: path.to_owned(),
        message: "the file could not be parsed".into(),
    })
}

/// Symphonia guesses the length of an MP3 with no Xing, Info or VBRI header.
fn mp3_length_is_a_guess(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 10];
    file.read_exact(&mut head)?;
    // An ID3v2 tag states its size in four bytes of seven bits each.
    let start = if head.starts_with(b"ID3") {
        10 + head[6..10]
            .iter()
            .fold(0u64, |n, &b| n << 7 | u64::from(b & 0x7f))
    } else {
        0
    };
    file.seek(SeekFrom::Start(start))?;
    let mut frame = Vec::with_capacity(200);
    file.take(200).read_to_end(&mut frame)?;
    // Frame sync, layer III (which tells it from AAC and from other formats).
    let mp3 = frame.len() > 1 && frame[0] == 0xff && frame[1] & 0xe6 == 0xe2;
    Ok(mp3
        && !frame
            .windows(4)
            .any(|w| w == b"Xing" || w == b"Info" || w == b"VBRI"))
}

/// Worker threads carry this name; the binary lets a panic on them unwind.
pub const WORKER_THREAD: &str = "library-worker";

/// `ECHOVAULT_SCAN_THREADS`, else up to 4: more would thrash a hard disk.
fn threads() -> usize {
    std::env::var("ECHOVAULT_SCAN_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get().min(4)))
}

/// `None` when cancelled.
fn walk(
    roots: &[String],
    extensions: &[String],
    known: &HashMap<&str, &KnownFile>,
    cancel: &AtomicBool,
) -> Option<Walk> {
    let mut walk = Walk::default();
    for root in roots {
        for entry in WalkDir::new(root).follow_links(true) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let entry = match entry {
                Ok(entry) => entry,
                // A link back up the tree: already walked, nothing is missing.
                Err(e) if e.loop_ancestor().is_some() => continue,
                Err(e) => {
                    let path = e.path().unwrap_or_else(|| Path::new(root));
                    walk.errors
                        .push((path.to_string_lossy().into_owned(), e.to_string()));
                    continue;
                }
            };
            let Some(path) = entry.path().to_str() else {
                eprintln!("library: skipping a non-UTF-8 name: {:?}", entry.path());
                continue;
            };
            if entry.file_type().is_dir() {
                walk.dirs.insert(path.to_owned());
                continue;
            }
            let lower = path.to_lowercase();
            if !extensions.iter().any(|e| lower.ends_with(e.as_str())) && !known.contains_key(path)
            {
                continue;
            }
            let dir = entry.path().parent().and_then(Path::to_str).unwrap_or(root);
            walk.files.insert(
                path.to_owned(),
                Found {
                    path: entry.path().to_path_buf(),
                    dir: dir.to_owned(),
                },
            );
        }
    }
    Some(walk)
}

fn describe(scan: &Scan, path: &str, found: &Found, known: Option<&KnownFile>) -> Event {
    match inspect(scan, path, found, known) {
        Ok(event) => event,
        Err(e) => Event::LibraryError {
            id: scan.id,
            path: path.to_owned(),
            message: e.to_string(),
        },
    }
}

fn inspect(scan: &Scan, path: &str, found: &Found, known: Option<&KnownFile>) -> io::Result<Event> {
    let meta = found.path.metadata()?;
    let size = meta.len();
    let mtime_ms = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let unchanged =
        known.is_some_and(|k| k.size == Some(size) && k.mtime_ms.is_none_or(|m| m == mtime_ms));
    let (hash, tags) = if unchanged {
        (None, None)
    } else {
        let hash = sha256(&found.path)?;
        let tags = read_tags(&found.path, &scan.cover_dir, &hash, size);
        (Some(hash), tags)
    };
    Ok(Event::LibraryFile {
        id: scan.id,
        path: path.to_owned(),
        dir: found.dir.clone(),
        size,
        mtime_ms,
        unchanged,
        hash,
        tags,
    })
}

fn sha256(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `None` when the file cannot be read or does not say how long it is; the app
/// then reads it with its own parser rather than store a length of 0.
fn read_tags(path: &Path, cover_dir: &str, hash: &str, size: u64) -> Option<LibraryTags> {
    if mp3_length_is_a_guess(path).unwrap_or(false) {
        return None;
    }
    let info = Decoder::open(path).ok()?.info().clone();
    let duration = info.duration_ms().filter(|&ms| ms > 0)? as f64 / 1000.0;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let stream = MediaSourceStream::new(Box::new(File::open(path).ok()?), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;

    let (mut title, mut artist, mut album) = (None, None, None);
    let mut picture: Option<(bool, Box<[u8]>)> = None;
    let mut metadata = format.metadata();
    loop {
        if let Some(revision) = metadata.current() {
            let tracks = revision.per_track.iter().map(|t| &t.metadata);
            // Within a revision the first value wins; a newer revision replaces it.
            let (mut t, mut ar, mut al) = (None, None, None);
            for container in std::iter::once(&revision.media).chain(tracks) {
                for tag in &container.tags {
                    match &tag.std {
                        Some(StandardTag::TrackTitle(v)) => t = t.or(Some(v.to_string())),
                        Some(StandardTag::Artist(v)) => ar = ar.or(Some(v.to_string())),
                        Some(StandardTag::Album(v)) => al = al.or(Some(v.to_string())),
                        _ => {}
                    }
                }
                for visual in &container.visuals {
                    let front = visual.usage == Some(StandardVisualKey::FrontCover);
                    if picture
                        .as_ref()
                        .is_none_or(|(was_front, _)| front && !was_front)
                    {
                        picture = Some((front, visual.data.clone()));
                    }
                }
            }
            title = t.or(title);
            artist = ar.or(artist);
            album = al.or(album);
        }
        // Older revisions first, so a newer value for the same tag wins.
        if metadata.pop().is_none() {
            break;
        }
    }

    let cover = picture.and_then(|(_, data)| write_cover(cover_dir, hash, &data));
    Some(LibraryTags {
        title,
        artist,
        album,
        duration,
        bit_depth: info.bit_depth.unwrap_or(0),
        sample_rate: info.sample_rate,
        bitrate: (size as f64 * 8.0 / duration).round() as u64,
        cover,
    })
}

/// Named by content hash, so two files called `01.flac` keep their own art.
fn write_cover(dir: &str, hash: &str, data: &[u8]) -> Option<String> {
    let path = Path::new(dir).join(format!("{hash}.jpg"));
    let written = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, data));
    if let Err(e) = written {
        eprintln!("library: cannot write {}: {e}", path.display());
        return None;
    }
    path.to_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// A fresh directory, removed on drop.
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Tmp {
            let dir =
                std::env::temp_dir().join(format!("ev-library-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
        fn file(&self, rel: &str, bytes: &[u8]) -> String {
            // Component by component, so Windows gets its own separators.
            let path = rel.split('/').fold(self.0.clone(), |p, c| p.join(c));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            s(&path)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_owned()
    }

    fn scan(tmp: &Tmp, known: Vec<KnownFile>) -> Vec<Event> {
        let mut out = Vec::new();
        run(
            Scan {
                id: Some(1),
                roots: vec![s(&tmp.0)],
                extensions: vec![".flac".into(), ".mp3".into(), ".m4a".into()],
                cover_dir: s(&tmp.0.join("covers")),
                known,
            },
            &mut |e| out.push(e),
            &AtomicBool::new(false),
        );
        out
    }

    fn paths(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::LibraryFile { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    fn known(path: &str, size: Option<u64>, mtime_ms: Option<i64>) -> KnownFile {
        KnownFile {
            path: path.into(),
            size,
            mtime_ms,
        }
    }

    fn unchanged(events: &[Event]) -> (bool, bool) {
        events
            .iter()
            .find_map(|e| match e {
                Event::LibraryFile {
                    unchanged, hash, ..
                } => Some((*unchanged, hash.is_some())),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn finds_files_at_depth_six() {
        let tmp = Tmp::new("deep");
        let x = tmp.file("a/b/c/d/e/f/x.FLAC", b"x");
        let events = scan(&tmp, vec![]);
        assert_eq!(paths(&events), [x]);
        assert!(events.contains(&Event::LibraryTotal {
            id: Some(1),
            total: 1
        }));
        assert_eq!(events.last(), Some(&Event::LibraryDone { id: Some(1) }));
        let dirs = events
            .iter()
            .filter(|e| matches!(e, Event::LibraryDir { .. }))
            .count();
        assert_eq!(dirs, 7);
    }

    #[test]
    fn ignores_other_extensions_unless_known() {
        let tmp = Tmp::new("ext");
        tmp.file("notes.txt", b"n");
        let dsf = tmp.file("old.dsf", b"d");
        assert!(paths(&scan(&tmp, vec![])).is_empty());
        assert_eq!(paths(&scan(&tmp, vec![known(&dsf, None, None)])), [dsf]);
    }

    #[test]
    fn marks_unchanged() {
        let tmp = Tmp::new("same");
        let a = tmp.file("a.flac", b"abc");
        let mtime = match scan(&tmp, vec![])
            .iter()
            .find(|e| matches!(e, Event::LibraryFile { .. }))
        {
            Some(Event::LibraryFile { mtime_ms, .. }) => *mtime_ms,
            _ => panic!("no file"),
        };
        let case = |size, mtime_ms| unchanged(&scan(&tmp, vec![known(&a, size, mtime_ms)]));
        assert_eq!(case(Some(3), Some(mtime)), (true, false));
        assert_eq!(case(Some(3), None), (true, false));
        assert_eq!(case(None, Some(mtime)), (false, true));
        assert_eq!(case(Some(3), Some(mtime - 1)), (false, true));
    }

    #[cfg(unix)]
    #[test]
    fn reports_unreadable_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = Tmp::new("locked");
        tmp.file("locked/a.flac", b"a");
        let locked = tmp.0.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let events = scan(&tmp, vec![]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::LibraryError { path, .. } if *path == s(&locked))));
        assert_eq!(events.last(), Some(&Event::LibraryDone { id: Some(1) }));
    }

    #[cfg(unix)]
    #[test]
    fn survives_symlink_loop() {
        let tmp = Tmp::new("loop");
        let a = tmp.file("sub/a.flac", b"a");
        std::os::unix::fs::symlink(&tmp.0, tmp.0.join("sub/back")).unwrap();
        let events = scan(&tmp, vec![]);
        assert_eq!(paths(&events), [a]);
        assert!(!events
            .iter()
            .any(|e| matches!(e, Event::LibraryError { .. })));
    }

    const FLAC: &[u8] = include_bytes!("../tests/fixtures/library_tagged.flac");
    const MP3: &[u8] = include_bytes!("../tests/fixtures/library_tagged.mp3");

    fn tags_of(events: &[Event]) -> (String, Option<LibraryTags>) {
        events
            .iter()
            .find_map(|e| match e {
                Event::LibraryFile { hash, tags, .. } => Some((hash.clone()?, tags.clone())),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn hashes_reads_tags_and_writes_the_cover() {
        let tmp = Tmp::new("tags");
        tmp.file("a.flac", FLAC);
        let (hash, tags) = tags_of(&scan(&tmp, vec![]));
        assert_eq!(
            hash,
            "f8101fc52193469a998a57c5dab481341da6a5c21aed442648981e47dbc16af6"
        );
        let tags = tags.unwrap();
        assert_eq!(tags.title.as_deref(), Some("Song"));
        assert_eq!(tags.artist.as_deref(), Some("Singer"));
        assert_eq!(tags.album.as_deref(), Some("Record"));
        assert_eq!((tags.sample_rate, tags.bit_depth), (44100, 16));
        assert!((tags.duration - 1.0).abs() < 0.01);
        assert!(tags.bitrate > 0);
        let cover = tags.cover.unwrap();
        assert_eq!(cover, s(&tmp.0.join("covers").join(format!("{hash}.jpg"))));
        assert!(fs::read(cover).unwrap().starts_with(b"\x89PNG"));
    }

    #[test]
    fn mislabelled_file_parses_by_content() {
        let tmp = Tmp::new("mislabelled");
        tmp.file("really-mp3.m4a", MP3);
        let tags = tags_of(&scan(&tmp, vec![])).1.unwrap();
        assert_eq!(tags.title.as_deref(), Some("Song"));
        assert!(tags.cover.is_none());
    }

    #[test]
    fn unreadable_tags_are_null_but_hashed() {
        let tmp = Tmp::new("garbage");
        tmp.file("bad.flac", b"not audio at all");
        let (hash, tags) = tags_of(&scan(&tmp, vec![]));
        assert_eq!((hash.len(), tags), (64, None));
    }

    #[test]
    fn output_is_in_path_order() {
        let tmp = Tmp::new("order");
        let mut made: Vec<String> = (0..150)
            .map(|i| tmp.file(&format!("{}/{i}.flac", i % 3), b"x"))
            .collect();
        made.sort();
        assert_eq!(paths(&scan(&tmp, vec![])), made);
    }

    #[test]
    fn cancelled_scan_never_reports_done() {
        let tmp = Tmp::new("cancel");
        tmp.file("a.flac", b"x");
        let mut out = Vec::new();
        run(
            Scan {
                id: None,
                roots: vec![s(&tmp.0)],
                extensions: vec![".flac".into()],
                cover_dir: s(&tmp.0),
                known: vec![],
            },
            &mut |e| out.push(e),
            &AtomicBool::new(true),
        );
        assert!(out.is_empty());
    }

    /// Symphonia guesses the length of such a file; the app counts its frames.
    #[test]
    fn mp3_without_a_length_header_gives_null_tags() {
        let tmp = Tmp::new("noxing");
        tmp.file(
            "a.mp3",
            include_bytes!("../tests/fixtures/library_no_xing.mp3"),
        );
        assert_eq!(tags_of(&scan(&tmp, vec![])).1, None);
    }

    #[test]
    fn a_panic_on_one_file_is_reported_not_fatal() {
        let event = guard(Some(1), "/m/bad.flac", || panic!("boom"));
        assert!(matches!(event, Event::LibraryError { path, .. } if path == "/m/bad.flac"));
    }
}
