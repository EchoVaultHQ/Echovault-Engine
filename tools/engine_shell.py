#!/usr/bin/env python3
"""A tiny shell for talking to a built echovault-engine by hand.

    python tools/engine_shell.py              # real output device
    python tools/engine_shell.py --null       # no sound

Commands:  load PATH | play | pause | stop | seek SECONDS | vol 0..1
           devices | device N | device default | quit
Events are printed as they arrive; the position line updates in place.
"""
import argparse
import json
import os
import pathlib
import subprocess
import sys
import threading

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE = "echovault-engine.exe" if os.name == "nt" else "echovault-engine"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine")
    ap.add_argument("--null", action="store_true", help="use --null-output")
    args = ap.parse_args()
    exe = args.engine or next(
        (str(ROOT / "target" / p / EXE) for p in ("release", "debug") if (ROOT / "target" / p / EXE).exists()),
        None,
    )
    if not exe:
        sys.exit("No built engine found. Run `cargo build -p echovault-engine` first.")
    proc = subprocess.Popen(
        [exe] + (["--null-output"] if args.null else []),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, encoding="utf-8", bufsize=1,
    )
    devices = []
    next_id = [1]

    def send(cmd, **fields):
        line = json.dumps({"id": next_id[0], "cmd": cmd, **fields})
        next_id[0] += 1
        proc.stdin.write(line + "\n")
        proc.stdin.flush()

    def out():
        for line in proc.stdout:
            try:
                ev = json.loads(line)
            except ValueError:
                print(f"\n  ?? {line.strip()}")
                continue
            if ev["event"] == "position":
                print(f"\r  position {ev['position_ms'] / 1000:7.1f} / {ev['duration_ms'] / 1000:.1f} s   ", end="", flush=True)
            elif ev["event"] == "devices":
                devices[:] = ev["devices"]
                print()
                for i, d in enumerate(devices):
                    print(f"  {i}: {d['name']}{'  (default)' if d['is_default'] else ''}")
            elif ev["event"] == "ack":
                pass
            else:
                print(f"\n  {json.dumps(ev)}")

    def err():
        for line in proc.stderr:
            print(f"\n  [engine log] {line.rstrip()}")

    threading.Thread(target=out, daemon=True).start()
    threading.Thread(target=err, daemon=True).start()
    send("hello", protocol_version=1)
    print(__doc__.split("Commands:")[1].split("Events")[0].strip().replace("\n  ", "\n"))
    while proc.poll() is None:
        try:
            line = input("\n> ").strip()
        except (EOFError, KeyboardInterrupt):
            break
        if not line:
            continue
        cmd, _, rest = line.partition(" ")
        rest = rest.strip().strip('"')
        if cmd in ("quit", "exit", "q"):
            break
        elif cmd == "load":
            send("load", path=str(pathlib.Path(rest).resolve()))
        elif cmd in ("play", "pause", "stop"):
            send(cmd)
        elif cmd == "seek":
            send("seek", position_ms=int(float(rest) * 1000))
        elif cmd == "vol":
            send("set_volume", volume=float(rest))
        elif cmd == "devices":
            send("list_devices")
        elif cmd == "device":
            if rest == "default":
                send("set_device", device=None)
            elif rest.isdigit() and int(rest) < len(devices):
                send("set_device", device=devices[int(rest)]["id"])
            else:
                print("  run `devices` first, then `device N`")
        else:
            print("  unknown command")
    try:
        send("shutdown")
        proc.wait(timeout=3)
    except Exception:
        proc.kill()


if __name__ == "__main__":
    main()
