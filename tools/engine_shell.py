#!/usr/bin/env python3
"""A tiny shell for talking to a built echovault-engine by hand.

    python tools/engine_shell.py              # real output device
    python tools/engine_shell.py --null       # no sound

Commands:  load PATH | play | pause | stop | seek SECONDS | vol 0..1
           eq PRESET | eq BAND DB | eq flat | rg off|track|album [PREAMP_DB]
           scan PATH [PATH...] | devices | device N | device default | quit
           (scan measures loudness (EBU R128) without playing: one line per file,
            then the album; the gain it prints is what ReplayGain would apply)
           (rg follows the ReplayGain tags in the file; the engine logs the gain it
            applies, e.g. "replaygain -6.50 dB on ...", and plays untagged files as is)
           (eq PRESET uses the app's presets: bass, treble, vocal, rock, pop, jazz,
            classical, electronic, acoustic; eq BAND DB sets one band, 0 to 9 from
            31 Hz to 16 kHz, e.g. "eq 4 12" lifts 500 Hz by 12 dB)
Events are printed as they arrive; the position line updates in place.
"""
import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import threading

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE = "echovault-engine.exe" if os.name == "nt" else "echovault-engine"


# The app's presets (src/frontend/utils/eqPresets.js), bands 31 Hz .. 16 kHz.
EQ_PRESETS = {
    "flat": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    "bass": [6, 5, 4, 2, 0, 0, 0, 0, 0, 0],
    "treble": [0, 0, 0, 0, 0, 1, 2, 4, 5, 6],
    "vocal": [-2, -2, -1, 1, 3, 4, 3, 1, 0, -1],
    "rock": [4, 3, 2, 0, -1, 0, 2, 3, 4, 4],
    "pop": [-1, 1, 3, 3, 1, -1, -1, 1, 2, 2],
    "jazz": [3, 2, 1, 2, -1, -1, 0, 1, 2, 3],
    "classical": [4, 3, 2, 1, -1, -1, 0, 2, 3, 4],
    "electronic": [5, 4, 1, 0, -2, 2, 1, 1, 4, 5],
    "acoustic": [3, 3, 2, 1, 1, 2, 3, 3, 2, 2],
}
eq_gains = [0] * 10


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
            elif ev["event"] == "scanned":
                name = pathlib.Path(ev["path"]).name
                if "loudness" in ev:
                    l = ev["loudness"]
                    print(f"\n  {name}\n      {l['integrated_lufs']:.1f} LUFS   range {l['loudness_range_lu']:.1f} LU   "
                          f"true peak {l['true_peak']:.3f}   ReplayGain {l['replaygain_gain_db']:+.2f} dB   {l['duration_ms'] / 1000:.0f} s")
                else:
                    print(f"\n  {name}: {ev.get('error')}")
            elif ev["event"] == "scan_done":
                a = ev.get("album")
                print("\n  album: " + (f"{a['integrated_lufs']:.1f} LUFS, ReplayGain {a['replaygain_gain_db']:+.2f} dB, peak {a['peak']:.3f}" if a else "nothing measured"))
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
        elif cmd == "eq":
            word = rest.lower()
            parts = rest.split()
            if word in EQ_PRESETS:
                eq_gains[:] = EQ_PRESETS[word]
            elif len(parts) == 2 and parts[0].isdigit() and int(parts[0]) < 10:
                eq_gains[int(parts[0])] = float(parts[1])
            else:
                print("  eq flat | eq PRESET (" + ", ".join(EQ_PRESETS) + ") | eq BAND(0-9) DB")
                continue
            print("  eq now:", eq_gains)
            send("set_eq", gains_db=eq_gains)
        elif cmd == "scan":
            # Paths with spaces are quoted: scan "a b.flac" "c.flac" (or one unquoted path).
            raw = line.partition(" ")[2]
            found = re.findall(r'"([^"]+)"|(\S+)', raw)
            paths = [str(pathlib.Path(q or u).resolve()) for q, u in found]
            if paths:
                send("scan", paths=paths)
                print("  scanning... (results arrive as the files finish)")
            else:
                print("  scan PATH [PATH...]")
        elif cmd == "rg":
            parts = rest.split()
            if parts and parts[0] in ("off", "track", "album"):
                send("set_replaygain", mode=parts[0], preamp_db=float(parts[1]) if len(parts) > 1 else 0.0)
                print("  (takes effect for audio not yet buffered; reload the song to hear it from the start)")
            else:
                print("  rg off | rg track [preamp_db] | rg album [preamp_db]")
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
