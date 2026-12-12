//! Engine logic, kept free of stdin/stdout so it can be unit tested.
//!
//! Phase 0: only the handshake and housekeeping commands work. Playback
//! commands answer `not_implemented`. Decode (symphonia) and output (cpal)
//! arrive in phase 1; see `docs/PLAN.md`.

pub mod decoder;

use echovault_protocol::{Command, ErrorCode, Event, Request, PROTOCOL_VERSION};

pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What the host loop should do after a request.
pub struct Outcome {
    pub events: Vec<Event>,
    pub shutdown: bool,
}

#[derive(Default)]
pub struct Engine;

impl Engine {
    pub fn new() -> Self {
        Self
    }

    /// The line the engine prints before reading any input.
    pub fn ready_event(&self) -> Event {
        Event::Ready {
            protocol_version: PROTOCOL_VERSION,
            engine_version: ENGINE_VERSION.to_string(),
        }
    }

    pub fn handle(&mut self, req: Request) -> Outcome {
        let id = req.id;
        let mut shutdown = false;
        let events = match req.command {
            Command::Hello { protocol_version } if protocol_version != PROTOCOL_VERSION => {
                vec![Event::Error {
                    id,
                    code: ErrorCode::ProtocolMismatch,
                    message: format!(
                        "app speaks protocol {protocol_version}, engine speaks {PROTOCOL_VERSION}"
                    ),
                }]
            }
            Command::Hello { .. } => vec![Event::Ack { id }],
            Command::Ping => vec![Event::Pong],
            Command::Shutdown => {
                shutdown = true;
                vec![Event::Ack { id }]
            }
            Command::ListDevices => vec![Event::Devices { devices: vec![] }],
            _ => vec![Event::Error {
                id,
                code: ErrorCode::NotImplemented,
                message: "playback is not built yet".to_string(),
            }],
        };
        Outcome { events, shutdown }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(command: Command) -> Request {
        Request {
            id: Some(1),
            command,
        }
    }

    #[test]
    fn hello_with_matching_version_is_acked() {
        let out = Engine::new().handle(req(Command::Hello {
            protocol_version: PROTOCOL_VERSION,
        }));
        assert_eq!(out.events, vec![Event::Ack { id: Some(1) }]);
        assert!(!out.shutdown);
    }

    #[test]
    fn hello_with_wrong_version_is_a_mismatch() {
        let out = Engine::new().handle(req(Command::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
        }));
        assert!(matches!(
            out.events[0],
            Event::Error {
                code: ErrorCode::ProtocolMismatch,
                ..
            }
        ));
    }

    #[test]
    fn shutdown_stops_the_loop() {
        assert!(Engine::new().handle(req(Command::Shutdown)).shutdown);
    }

    #[test]
    fn playback_is_not_implemented_yet() {
        let out = Engine::new().handle(req(Command::Play));
        assert!(matches!(
            out.events[0],
            Event::Error {
                code: ErrorCode::NotImplemented,
                ..
            }
        ));
    }
}
