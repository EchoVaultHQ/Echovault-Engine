//! Engine logic, kept free of stdin/stdout so it can be tested without a host.
//!
//! [`Engine::handle`] takes one request and returns at once. Every reply and
//! every later event (position, track_changed, ended) comes out of the event
//! channel given to [`Engine::new`], so a single writer can own stdout.

pub mod analysis;
pub mod convert;
pub mod cue;
pub mod decoder;
mod dff;
pub mod dsd;
mod dsf;
pub mod dsp;
mod id3;
mod library;
pub use library::WORKER_THREAD;
pub mod loudness;
pub mod mp4_gapless;
mod player;
pub mod replaygain;
pub mod spectrum;
pub mod wavpack;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

use echovault_protocol::{Command, ErrorCode, Event, Request, PROTOCOL_VERSION};

use player::Msg;
pub use player::SinkFactory;

pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Engine {
    events: Sender<Event>,
    player: Option<(Sender<Msg>, JoinHandle<()>)>,
    /// Loudness scans run on their own thread, started with the first one.
    scanner: Option<(Sender<ScanJob>, Vec<JoinHandle<()>>)>,
    library: Option<JoinHandle<()>>,
    /// Set when the engine stops, so that a long scan ends at its next packet.
    cancel: Arc<AtomicBool>,
}

enum ScanJob {
    Loudness {
        id: Option<u64>,
        paths: Vec<String>,
    },
    Analyze {
        id: Option<u64>,
        path: String,
        points: usize,
    },
}

/// More paths than this in one `scan` is a mistake (batch them).
const MAX_SCAN_PATHS: usize = 5000;

/// How many loudness scans or analyses run at once: half the cores, so playback
/// keeps headroom, and at most 4, because more would thrash a hard disk.
fn scan_workers() -> usize {
    thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 4))
}

/// Measure each file of each job in turn, reporting as it goes. Several of these
/// share one queue, so jobs finish in any order.
fn scan_worker(
    jobs: Arc<Mutex<Receiver<ScanJob>>>,
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    loop {
        // The lock is only for taking the next job, not for running it.
        let Ok(job) = jobs.lock().unwrap().recv() else {
            return;
        };
        let (id, paths) = match job {
            ScanJob::Loudness { id, paths } => (id, paths),
            ScanJob::Analyze { id, path, points } => {
                let report = analysis::analyze(Path::new(&path), points, &cancel);
                let (waveform, dr, integrity, error) = match report {
                    Ok(None) => return,
                    Ok(Some(r)) => (r.waveform, r.dr, Some(r.integrity), None),
                    Err(e) => (Vec::new(), None, None, Some(e.to_string())),
                };
                let event = Event::Analysis {
                    id,
                    path,
                    waveform,
                    dr,
                    integrity,
                    error,
                };
                if events.send(event).is_err() {
                    return;
                }
                continue;
            }
        };
        let mut measured = Vec::new();
        for path in &paths {
            let event = match loudness::measure(Path::new(path), &cancel) {
                Err(loudness::ScanError::Cancelled) => return,
                Err(e) => Event::Scanned {
                    id,
                    path: path.clone(),
                    loudness: None,
                    error: Some(e.to_string()),
                },
                Ok(m) => match m.loudness() {
                    Ok(l) => {
                        measured.push(m);
                        Event::Scanned {
                            id,
                            path: path.clone(),
                            loudness: Some(l),
                            error: None,
                        }
                    }
                    Err(why) => Event::Scanned {
                        id,
                        path: path.clone(),
                        loudness: None,
                        error: Some(why),
                    },
                },
            };
            if events.send(event).is_err() {
                return;
            }
        }
        let album = loudness::album(&measured.iter().collect::<Vec<_>>());
        if events.send(Event::ScanDone { id, album }).is_err() {
            return;
        }
    }
}

impl Engine {
    /// `sink` runs on the player thread (some platform stream handles are not
    /// `Send`), so the output is created there, not here.
    pub fn new(sink: SinkFactory, events: Sender<Event>) -> Self {
        Self::with_idle_release(sink, events, player::IDLE_RELEASE)
    }

    /// Like [`new`](Self::new), with how long an exclusive device may sit idle
    /// before it is released (see `player::IDLE_RELEASE`).
    pub fn with_idle_release(
        sink: SinkFactory,
        events: Sender<Event>,
        idle_release: std::time::Duration,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let thread_events = events.clone();
        let handle = thread::Builder::new()
            .name("player".into())
            .spawn(move || player::run(sink, rx, thread_events, idle_release))
            .expect("spawn player thread");
        Engine {
            events,
            player: Some((tx, handle)),
            scanner: None,
            library: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The line the engine prints before reading any input.
    pub fn ready_event(&self) -> Event {
        Event::Ready {
            protocol_version: PROTOCOL_VERSION,
            engine_version: ENGINE_VERSION.to_string(),
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn forward(&self, id: Option<u64>, msg: Msg) {
        let sent = self
            .player
            .as_ref()
            .is_some_and(|(tx, _)| tx.send(msg).is_ok());
        if !sent {
            self.emit(Event::Error {
                id,
                code: ErrorCode::DeviceFailed,
                message: "player thread is not running".into(),
            });
        }
    }

    /// Handle one request. Returns true when the host should exit.
    pub fn handle(&mut self, req: Request) -> bool {
        let id = req.id;
        match req.command {
            Command::Hello { protocol_version } if protocol_version != PROTOCOL_VERSION => {
                self.emit(Event::Error {
                    id,
                    code: ErrorCode::ProtocolMismatch,
                    message: format!(
                        "app speaks protocol {protocol_version}, engine speaks {PROTOCOL_VERSION}"
                    ),
                });
            }
            Command::Hello { .. } => self.emit(Event::Ack { id }),
            Command::Ping => self.emit(Event::Pong),
            Command::Load {
                path,
                replay_gain,
                cue,
            } => self.forward(
                id,
                Msg::Load {
                    id,
                    path,
                    replay_gain,
                    cue,
                },
            ),
            Command::ReadCue { path } => match cue::read(Path::new(&path)) {
                Ok(sheet) => self.emit(Event::CueSheet { id, sheet }),
                Err(message) => self.emit(Event::Error {
                    id,
                    code: ErrorCode::DecodeFailed,
                    message,
                }),
            },
            Command::Play => self.forward(id, Msg::Play { id }),
            Command::Pause => self.forward(id, Msg::Pause { id }),
            Command::Stop => self.forward(id, Msg::Stop { id }),
            Command::Seek { position_ms } => self.forward(id, Msg::Seek { id, position_ms }),
            Command::SetVolume { volume } => {
                if volume.is_finite() {
                    self.forward(id, Msg::SetVolume { id, volume });
                } else {
                    self.emit(Event::Error {
                        id,
                        code: ErrorCode::BadRequest,
                        message: "volume must be a finite number".into(),
                    });
                }
            }
            Command::SetEq { gains_db } => {
                match <[f32; dsp::EQ_BAND_COUNT]>::try_from(gains_db.as_slice()) {
                    Ok(gains) if gains.iter().all(|g| g.is_finite()) => {
                        self.forward(id, Msg::SetEq { id, gains });
                    }
                    _ => self.emit(Event::Error {
                        id,
                        code: ErrorCode::BadRequest,
                        message: format!("gains_db must be {} finite numbers", dsp::EQ_BAND_COUNT),
                    }),
                }
            }
            Command::SetReplayGain { mode, preamp_db } => {
                if preamp_db.is_finite() {
                    self.forward(
                        id,
                        Msg::SetReplayGain {
                            id,
                            mode,
                            preamp_db,
                        },
                    );
                } else {
                    self.emit(Event::Error {
                        id,
                        code: ErrorCode::BadRequest,
                        message: "preamp_db must be a finite number".into(),
                    });
                }
            }
            Command::SetSpectrum { bands } => self.forward(id, Msg::SetSpectrum { id, bands }),
            Command::ListDevices => self.forward(id, Msg::ListDevices { id }),
            Command::SetDevice { device } => self.forward(id, Msg::SetDevice { id, device }),
            Command::SetOutput {
                device,
                mode,
                bit_perfect,
                dop,
            } => self.forward(
                id,
                Msg::SetOutput {
                    id,
                    device,
                    bit_perfect,
                    dop,
                    mode: match mode {
                        echovault_protocol::OutputMode::Shared => {
                            echovault_output::OutputMode::Shared
                        }
                        echovault_protocol::OutputMode::Exclusive => {
                            echovault_output::OutputMode::Exclusive
                        }
                    },
                },
            ),
            Command::SetNext {
                path,
                replay_gain,
                cue,
            } => self.forward(
                id,
                Msg::SetNext {
                    id,
                    path,
                    replay_gain,
                    cue,
                },
            ),
            Command::Scan { paths } => self.scan(id, paths),
            Command::LibraryScan {
                roots,
                extensions,
                cover_dir,
                known,
            } => self.library_scan(library::Scan {
                id,
                roots,
                extensions,
                cover_dir,
                known,
            }),
            Command::Analyze { path, points } => {
                let points = points.map_or(analysis::DEFAULT_POINTS, |p| p as usize);
                self.queue_job(ScanJob::Analyze { id, path, points });
            }
            Command::Shutdown => {
                self.shutdown(id);
                return true;
            }
        }
        false
    }

    fn scan(&mut self, id: Option<u64>, paths: Vec<String>) {
        if paths.is_empty() || paths.len() > MAX_SCAN_PATHS {
            self.emit(Event::Error {
                id,
                code: ErrorCode::BadRequest,
                message: format!("scan needs between 1 and {MAX_SCAN_PATHS} paths"),
            });
            return;
        }
        self.queue_job(ScanJob::Loudness { id, paths });
    }

    fn library_scan(&mut self, scan: library::Scan) {
        if self.library.as_ref().is_some_and(|h| !h.is_finished()) {
            self.emit(Event::Error {
                id: scan.id,
                code: ErrorCode::BadRequest,
                message: "a library scan is already running".into(),
            });
            return;
        }
        let (events, cancel) = (self.events.clone(), self.cancel.clone());
        let handle = thread::Builder::new()
            .name("library".into())
            .spawn(move || {
                library::run(scan, &mut |e| drop(events.send(e)), &cancel);
            })
            .expect("spawn library thread");
        self.library = Some(handle);
    }

    /// Hand a job to the scanner thread, starting it on the first one.
    fn queue_job(&mut self, job: ScanJob) {
        if self.scanner.is_none() {
            let (tx, rx) = mpsc::channel();
            let rx = Arc::new(Mutex::new(rx));
            let handles = (0..scan_workers())
                .map(|_| {
                    let (jobs, events, cancel) =
                        (rx.clone(), self.events.clone(), self.cancel.clone());
                    thread::Builder::new()
                        .name("scanner".into())
                        .spawn(move || scan_worker(jobs, events, cancel))
                        .expect("spawn scanner thread")
                })
                .collect();
            self.scanner = Some((tx, handles));
        }
        if let Some((tx, _)) = &self.scanner {
            let _ = tx.send(job);
        }
    }

    /// End the scanner: stop at the next packet and wait for the thread.
    fn stop_scanner(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some((tx, handles)) = self.scanner.take() {
            drop(tx);
            for handle in handles {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.library.take() {
            let _ = handle.join();
        }
    }

    /// Stop the player thread and wait for it. It sends the `ack`.
    fn shutdown(&mut self, id: Option<u64>) {
        self.stop_scanner();
        match self.player.take() {
            Some((tx, handle)) => {
                let _ = tx.send(Msg::Shutdown { id });
                let _ = handle.join();
            }
            None => self.emit(Event::Ack { id }),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_scanner();
        // stdin closed without a shutdown request: still stop the thread.
        if let Some((tx, handle)) = self.player.take() {
            drop(tx);
            let _ = handle.join();
        }
    }
}
