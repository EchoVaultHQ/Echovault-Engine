//! Host loop: one JSON request per stdin line, one JSON event per stdout line.
//! stdout carries protocol only; diagnostics go to stderr.

use std::io::{self, BufRead, Write};

use echovault_core::{Engine, ENGINE_VERSION};
use echovault_output::cpal_sink::CpalSink;
use echovault_output::{AudioSink, NullSink, Pace};
use echovault_protocol::{ErrorCode, Event, Request};

const USAGE: &str = "\
echovault-engine: audio engine for EchoVault (JSON lines on stdin/stdout)

USAGE: echovault-engine [OPTIONS]

OPTIONS:
    --null-output    Play to a null device (paced like real time). For CI and tests.
    --list-devices   Print the output devices and exit.
    -V, --version    Print the version and exit.
    -h, --help       Print this help and exit.";

#[derive(Default)]
struct Args {
    null_output: bool,
    list_devices: bool,
}

enum Parsed {
    Run(Args),
    Exit(i32),
}

fn parse_args(args: impl Iterator<Item = String>) -> Parsed {
    let mut parsed = Args::default();
    for arg in args {
        match arg.as_str() {
            "--null-output" => parsed.null_output = true,
            "--list-devices" => parsed.list_devices = true,
            "-V" | "--version" => {
                println!("echovault-engine {ENGINE_VERSION}");
                return Parsed::Exit(0);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Parsed::Exit(0);
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{USAGE}");
                return Parsed::Exit(2);
            }
        }
    }
    Parsed::Run(parsed)
}

/// The sink the player will use. Built on the player thread, since some
/// platform stream handles cannot move between threads.
fn make_sink(null_output: bool) -> Box<dyn AudioSink> {
    if null_output {
        Box::new(NullSink::new(Pace::Realtime))
    } else {
        Box::new(CpalSink::new())
    }
}

fn emit(out: &mut impl Write, event: &Event) -> io::Result<()> {
    serde_json::to_writer(&mut *out, event)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn main() -> io::Result<()> {
    let args = match parse_args(std::env::args().skip(1)) {
        Parsed::Run(args) => args,
        Parsed::Exit(code) => std::process::exit(code),
    };

    if args.list_devices {
        match make_sink(args.null_output).devices() {
            Ok(devices) => {
                for d in devices {
                    let mark = if d.is_default { " (default)" } else { "" };
                    println!("{}\t{}{mark}", d.id, d.name);
                }
                return Ok(());
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }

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
