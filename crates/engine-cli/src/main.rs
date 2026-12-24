//! Host loop: one JSON request per stdin line, one JSON event per stdout line.
//! stdout carries protocol only; diagnostics go to stderr.

use std::io::{self, BufRead, Write};
use std::sync::mpsc;
use std::thread;

use echovault_core::{Engine, ENGINE_VERSION, WORKER_THREAD};
use echovault_output::{AudioSink, NullSink, Pace, PlatformSink};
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
        Box::new(PlatformSink::new())
    }
}

fn emit(out: &mut impl Write, event: &Event) -> io::Result<()> {
    serde_json::to_writer(&mut *out, event)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn main() -> io::Result<()> {
    // A panic ends the process, so the app sees it and restarts the engine. The
    // exception is a library worker, which reports the bad file and carries on.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        if thread::current().name() != Some(WORKER_THREAD) {
            std::process::abort();
        }
    }));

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

    // One thread owns stdout and writes whole lines, so replies and the
    // player's asynchronous events can never interleave mid-line.
    let (event_tx, event_rx) = mpsc::channel::<Event>();
    let writer = thread::Builder::new()
        .name("stdout".into())
        .spawn(move || {
            let mut stdout = io::stdout().lock();
            for event in event_rx {
                if emit(&mut stdout, &event).is_err() {
                    break; // the app went away
                }
            }
        })?;

    let null_output = args.null_output;
    let mut engine = Engine::new(Box::new(move || make_sink(null_output)), event_tx.clone());
    let _ = event_tx.send(engine.ready_event());

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                if engine.handle(req) {
                    break;
                }
            }
            Err(err) => {
                let _ = event_tx.send(Event::Error {
                    id: None,
                    code: ErrorCode::BadRequest,
                    message: err.to_string(),
                });
            }
        }
    }

    // stdin closed or shutdown: stop the player, then let the writer drain.
    drop(engine);
    drop(event_tx);
    let _ = writer.join();
    Ok(())
}
