//! Engine logic, kept free of stdin/stdout so it can be tested without a host.
//!
//! [`Engine::handle`] takes one request and returns at once. Every reply and
//! every later event (position, track_changed, ended) comes out of the event
//! channel given to [`Engine::new`], so a single writer can own stdout.

pub mod convert;
pub mod decoder;
pub mod dsp;
pub mod mp4_gapless;
mod player;
pub mod replaygain;

use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use echovault_protocol::{Command, ErrorCode, Event, Request, PROTOCOL_VERSION};

use player::Msg;
pub use player::SinkFactory;

pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Engine {
    events: Sender<Event>,
    player: Option<(Sender<Msg>, JoinHandle<()>)>,
}

impl Engine {
    /// `sink` runs on the player thread (some platform stream handles are not
    /// `Send`), so the output is created there, not here.
    pub fn new(sink: SinkFactory, events: Sender<Event>) -> Self {
        let (tx, rx) = mpsc::channel();
        let thread_events = events.clone();
        let handle = thread::Builder::new()
            .name("player".into())
            .spawn(move || player::run(sink, rx, thread_events))
            .expect("spawn player thread");
        Engine {
            events,
            player: Some((tx, handle)),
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
            Command::Load { path } => self.forward(id, Msg::Load { id, path }),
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
            Command::ListDevices => self.forward(id, Msg::ListDevices { id }),
            Command::SetDevice { device } => self.forward(id, Msg::SetDevice { id, device }),
            Command::SetNext { path } => self.forward(id, Msg::SetNext { id, path }),
            Command::Shutdown => {
                self.shutdown(id);
                return true;
            }
        }
        false
    }

    /// Stop the player thread and wait for it. It sends the `ack`.
    fn shutdown(&mut self, id: Option<u64>) {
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
        // stdin closed without a shutdown request: still stop the thread.
        if let Some((tx, handle)) = self.player.take() {
            drop(tx);
            let _ = handle.join();
        }
    }
}
