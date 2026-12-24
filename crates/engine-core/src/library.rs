//! `library_scan`: walk music folders and describe every audio file in them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::UNIX_EPOCH;

use echovault_protocol::{Event, KnownFile, LibraryTags};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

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
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, found)) = chunk.get(i) else {
                        break;
                    };
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let event = describe(&scan, path, found, known.get(path.as_str()).copied());
                    *results[i].lock().unwrap() = Some(event);
                });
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
            if !extensions.iter().any(|e| lower.ends_with(e.as_str())) && !known.contains_key(path) {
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

fn inspect(
    scan: &Scan,
    path: &str,
    found: &Found,
    known: Option<&KnownFile>,
) -> io::Result<Event> {
    let meta = found.path.metadata()?;
    let size = meta.len();
    let mtime_ms = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let unchanged = known
        .is_some_and(|k| k.size == Some(size) && k.mtime_ms.is_none_or(|m| m == mtime_ms));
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

fn read_tags(_path: &Path, _cover_dir: &str, _hash: &str, _size: u64) -> Option<LibraryTags> {
    None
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
            let dir = std::env::temp_dir().join(format!("ev-library-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }
        fn file(&self, rel: &str, bytes: &[u8]) -> String {
            let path = self.0.join(rel);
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
                Event::LibraryFile { unchanged, hash, .. } => Some((*unchanged, hash.is_some())),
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
        assert!(events.contains(&Event::LibraryTotal { id: Some(1), total: 1 }));
        assert_eq!(events.last(), Some(&Event::LibraryDone { id: Some(1) }));
        let dirs = events.iter().filter(|e| matches!(e, Event::LibraryDir { .. })).count();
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
        let mtime = match scan(&tmp, vec![]).iter().find(|e| matches!(e, Event::LibraryFile { .. })) {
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
        assert!(!events.iter().any(|e| matches!(e, Event::LibraryError { .. })));
    }
}
