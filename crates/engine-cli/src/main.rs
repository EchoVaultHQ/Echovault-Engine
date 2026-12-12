//! Host loop: one JSON request per stdin line, one JSON event per stdout line.
//! stdout carries protocol only; diagnostics go to stderr.

use std::io::{self, BufRead, Write};

use echovault_core::Engine;
use echovault_protocol::{ErrorCode, Event, Request};

fn emit(out: &mut impl Write, event: &Event) -> io::Result<()> {
    serde_json::to_writer(&mut *out, event)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn main() -> io::Result<()> {
    let mut engine = Engine::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    emit(&mut stdout, &engine.ready_event())?;

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                let outcome = engine.handle(req);
                for event in &outcome.events {
                    emit(&mut stdout, event)?;
                }
                if outcome.shutdown {
                    break;
                }
            }
            Err(err) => emit(
                &mut stdout,
                &Event::Error {
                    id: None,
                    code: ErrorCode::BadRequest,
                    message: err.to_string(),
                },
            )?,
        }
    }
    // stdin closed (the app exited): leave quietly.
    Ok(())
}
