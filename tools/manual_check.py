#!/usr/bin/env python3
"""Drive a built echovault-engine through every check in the README's
"Manual testing" section and print a report to paste back.

Standard library only. Part A uses --null-output and needs no sound card.
Part D checks exclusive output.
Part B plays the fixtures on the real default output device and (unless
--no-listen) asks you whether you heard each one.

    python tools/manual_check.py                  # parts A and B, asks you to listen
    python tools/manual_check.py --part a         # no sound at all
    python tools/manual_check.py --no-listen      # play on the device, do not ask
    python tools/manual_check.py --part a --file "D:/Music/song.flac" --file song.m4a
    python tools/manual_check.py --part a --transitions --file one.flac --file two.flac
    python tools/manual_check.py --engine path/to/echovault-engine
"""
import argparse
import json
import os
import pathlib
import platform
import queue
import subprocess
import sys
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "crates/engine-core/tests/fixtures"
EXE = "echovault-engine.exe" if os.name == "nt" else "echovault-engine"

# file -> (duration in ms the engine should report, what it exercises)
PLAYABLE = {
    "sine_16_44100.flac": (500, "FLAC 16-bit 44.1 kHz mono"),
    "stereo_16_44100.flac": (500, "FLAC stereo (440 Hz left, 880 Hz right)"),
    "sine_24_48000.flac": (500, "FLAC 24-bit 48 kHz"),
    "sine_24_96000.flac": (500, "FLAC 24-bit 96 kHz"),
    "sine_16_44100.wav": (500, "WAV 16-bit"),
    "sine_24_48000.wav": (500, "WAV 24-bit 48 kHz"),
    "sine_16_44100.aiff": (500, "AIFF 16-bit"),
    "sine_24_48000.aiff": (500, "AIFF 24-bit 48 kHz"),
    "sine_16_44100_alac.m4a": (500, "ALAC 16-bit (Apple Lossless)"),
    "sine_24_48000_alac.m4a": (500, "ALAC 24-bit 48 kHz"),
    "sine_16_44100_alac_smpb.m4a": (453, "ALAC, trimmed to 20000 frames by iTunSMPB"),
    "sine_16_44100.wv": (500, "WavPack 16-bit"),
    "sine_24_48000.wv": (500, "WavPack 24-bit 48 kHz"),
    "stereo_16_44100.wv": (500, "WavPack stereo"),
    "sine_16_44100_hybrid.wv": (500, "WavPack hybrid, lossy half"),
    "sine_float_44100.wv": (500, "WavPack 32-bit float"),
    "sine_44100.mp3": (500, "MP3, exact length (LAME trim)"),
    "sine_44100.ogg": (500, "Ogg Vorbis, exact length"),
    "sine_44100_elst.m4a": (500, "AAC, trimmed from the edit list"),
    "sine_44100_smpb.m4a": (500, "AAC, trimmed from iTunSMPB"),
    "sine_48000.opus": (506, "Opus mono (pre-skip removed)"),
    "stereo_48000.opus": (506, "Opus stereo"),
}


class Engine:
    """The engine process plus a thread that collects what it prints."""

    def __init__(self, exe, *flags):
        self.proc = subprocess.Popen(
            [str(exe), *flags],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.events = queue.Queue()
        self.seen = []  # every event, in order
        self.log = []  # stderr lines
        self.next_id = 1
        threading.Thread(target=self._read_out, daemon=True).start()
        threading.Thread(target=self._read_err, daemon=True).start()

    def _read_out(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
            except ValueError:
                ev = {"event": "NOT_JSON", "line": line}
            self.seen.append(ev)
            self.events.put(ev)

    def _read_err(self):
        for line in self.proc.stderr:
            self.log.append(line.rstrip())

    def raw(self, text):
        self.proc.stdin.write(text + "\n")
        self.proc.stdin.flush()

    def send(self, cmd, **fields):
        i = self.next_id
        self.next_id += 1
        self.raw(json.dumps({"id": i, "cmd": cmd, **fields}))
        return i

    def wait(self, pred, timeout=5.0):
        """The next event matching `pred`, or None on timeout."""
        end = time.time() + timeout
        while True:
            left = end - time.time()
            if left <= 0:
                return None
            try:
                ev = self.events.get(timeout=left)
            except queue.Empty:
                return None
            if pred(ev):
                return ev

    def reply(self, i, timeout=5.0):
        """The ack or error carrying id `i`."""
        return self.wait(lambda e: e.get("id") == i and e["event"] in ("ack", "error"), timeout)

    def drain(self):
        while True:
            try:
                self.events.get_nowait()
            except queue.Empty:
                return

    def request(self, cmd, **fields):
        return self.reply(self.send(cmd, **fields))

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.proc.kill()


class Report:
    def __init__(self):
        self.rows = []

    def add(self, ident, name, status, detail=""):
        self.rows.append((ident, name, status, detail))
        mark = {"PASS": "PASS", "FAIL": "FAIL", "SKIP": "skip"}[status]
        print(f"  [{mark}] {ident:<5} {name}" + (f"  -- {detail}" if detail else ""))
        sys.stdout.flush()

    def counts(self):
        out = {"PASS": 0, "FAIL": 0, "SKIP": 0}
        for _, _, s, _ in self.rows:
            out[s] += 1
        return out


def check(report, ident, name, fn):
    try:
        result = fn()
    except Exception as e:  # a crashing check is a failed check, not a crashed run
        report.add(ident, name, "FAIL", f"{type(e).__name__}: {e}")
        return
    if result is None or result is True:
        report.add(ident, name, "PASS")
    elif isinstance(result, str) and result.startswith("SKIP:"):
        report.add(ident, name, "SKIP", result[5:].strip())
    elif isinstance(result, str) and result.startswith("OK:"):
        report.add(ident, name, "PASS", result[3:].strip())
    else:
        report.add(ident, name, "FAIL", str(result))


def expect(cond, message):
    if not cond:
        raise AssertionError(message)


def fixture(name):
    return str(FIXTURES / name)


def play_through(eng, name, timeout=8.0):
    """Load and play `name`; return (positions, ended_event, error_event)."""
    eng.drain()
    r = eng.request("load", path=fixture(name))
    expect(r and r["event"] == "ack", f"load: {r}")
    expect(eng.wait(lambda e: e["event"] == "track_changed", 3), "no track_changed")
    r = eng.request("play")
    expect(r and r["event"] == "ack", f"play: {r}")
    positions = []
    end = time.time() + timeout
    while time.time() < end:
        ev = eng.wait(lambda e: e["event"] in ("position", "ended", "error"), 1.0)
        if ev is None:
            continue
        if ev["event"] == "position":
            positions.append(ev)
        else:
            return positions, ev
    return positions, None


# --------------------------------------------------------------------------
# Part A: --null-output, no sound
# --------------------------------------------------------------------------


def part_a(exe, report):
    print("\nPart A: protocol and decoding, no sound (--null-output)")

    def version_flag():
        out = subprocess.run([str(exe), "--version"], capture_output=True, text=True, timeout=10).stdout
        expect(out.strip(), "no output from --version")
        return f"OK: {out.strip()}"

    check(report, "A1", "--version prints a version", version_flag)

    eng = Engine(exe, "--null-output")
    try:

        def ready_and_hello():
            ready = eng.wait(lambda e: e["event"] == "ready", 5)
            expect(ready, "no ready line")
            expect(ready.get("protocol_version") == 1, f"protocol {ready.get('protocol_version')}")
            r = eng.request("hello", protocol_version=1)
            expect(r and r["event"] == "ack", f"hello: {r}")
            return f"OK: engine {ready.get('engine_version')}"

        check(report, "A2", "prints ready, then acks hello", ready_and_hello)

        def mismatch():
            r = eng.request("hello", protocol_version=999)
            expect(r and r["event"] == "error" and r.get("code") == "protocol_mismatch", f"got {r}")

        check(report, "A3", "hello with another version -> protocol_mismatch", mismatch)

        def ping():
            eng.send("ping")
            expect(eng.wait(lambda e: e["event"] == "pong", 3), "no pong")

        check(report, "A4", "ping -> pong", ping)

        def bad_line():
            eng.raw("this is not json")
            ev = eng.wait(lambda e: e["event"] == "error", 3)
            expect(ev and ev.get("code") == "bad_request" and ev.get("id") is None, f"got {ev}")
            eng.send("ping")
            expect(eng.wait(lambda e: e["event"] == "pong", 3), "engine stopped answering after a bad line")

        check(report, "A5", "a malformed line -> bad_request, engine keeps going", bad_line)

        def missing():
            r = eng.request("load", path=fixture("does-not-exist.flac"))
            expect(r and r.get("code") == "file_not_found", f"got {r}")

        check(report, "A6", "load a missing file -> file_not_found", missing)

        def not_audio():
            r = eng.request("load", path=str(ROOT / "Cargo.toml"))
            expect(r and r.get("code") == "unsupported_format", f"got {r}")

        check(report, "A7", "load a text file -> unsupported_format", not_audio)

        def nothing_loaded():
            r = eng.request("play")
            expect(r and r.get("code") == "bad_request", f"got {r}")

        check(report, "A8", "play with nothing loaded -> bad_request", nothing_loaded)

        def devices_null():
            eng.send("list_devices")
            ev = eng.wait(lambda e: e["event"] == "devices", 3)
            expect(ev and len(ev["devices"]) == 1 and ev["devices"][0]["id"] == "null", f"got {ev}")

        check(report, "A9", "list_devices on --null-output -> one null device", devices_null)

        for i, (name, (want_ms, what)) in enumerate(PLAYABLE.items(), 1):

            def run(name=name, want_ms=want_ms):
                positions, end = play_through(eng, name)
                expect(end and end["event"] == "ended", f"ended not reached (last event {end})")
                expect(positions, "no position events")
                dur = positions[-1]["duration_ms"]
                expect(abs(dur - want_ms) <= 2, f"duration_ms {dur}, expected about {want_ms}")
                return f"OK: duration {dur} ms, {len(positions)} position events"

            check(report, f"A10.{i}", f"plays to ended: {what}", run)

        def seek():
            eng.drain()
            eng.request("load", path=fixture("sine_16_44100.flac"))
            r = eng.request("seek", position_ms=250)
            expect(r and r["event"] == "ack", f"seek: {r}")
            pos = eng.wait(lambda e: e["event"] == "position", 3)
            expect(pos and abs(pos["position_ms"] - 250) <= 3, f"position after seek {pos}")
            r = eng.request("seek", position_ms=999999)
            expect(r and r["event"] == "ack", f"seek past the end: {r}")
            pos = eng.wait(lambda e: e["event"] == "position", 3)
            expect(pos and pos["position_ms"] <= pos["duration_ms"], f"not clamped: {pos}")

        check(report, "A11", "seek lands on the time, and past the end clamps", seek)

        def pause_resume():
            eng.drain()
            eng.request("load", path=fixture("sine_24_96000.flac"))
            eng.request("play")
            first = eng.wait(lambda e: e["event"] == "position", 3)
            expect(first, "no position while playing")
            r = eng.request("pause")
            expect(r and r["event"] == "ack", f"pause: {r}")
            time.sleep(0.3)  # let anything already in flight arrive
            eng.drain()
            time.sleep(0.5)
            expect(eng.events.empty(), "position events kept arriving while paused")
            eng.request("play")
            expect(eng.wait(lambda e: e["event"] == "ended", 4), "did not finish after resuming")
            return "OK: no events for 0.5 s while paused"

        check(report, "A12", "pause stops the clock, play resumes to ended", pause_resume)

        def stop_rewinds():
            eng.drain()
            eng.request("load", path=fixture("sine_24_96000.flac"))
            eng.request("play")
            eng.wait(lambda e: e["event"] == "position", 3)
            r = eng.request("stop")
            expect(r and r["event"] == "ack", f"stop: {r}")
            eng.drain()
            eng.request("play")
            pos = eng.wait(lambda e: e["event"] == "position", 3)
            expect(pos and pos["position_ms"] < 200, f"play after stop started at {pos}")
            expect(eng.wait(lambda e: e["event"] == "ended", 4), "no ended")

        check(report, "A13", "stop rewinds: play after stop starts from 0", stop_rewinds)

        def volume():
            for v in (0.5, 0.0, 1.0):
                r = eng.request("set_volume", volume=v)
                expect(r and r["event"] == "ack", f"set_volume {v}: {r}")

        check(report, "A14", "set_volume accepts 0.5, 0 and 1", volume)

        def set_device_null():
            r = eng.request("set_device", device=None)
            expect(r and r["event"] == "ack", f"got {r}")

        check(report, "A15", "set_device null (system default) acks", set_device_null)

        def gapless_null():
            eng.drain()
            eng.request("load", path=fixture("sine_16_44100.flac"))
            r = eng.request("set_next", path=fixture("stereo_48000.opus"))
            expect(r and r["event"] == "ack", f"set_next: {r}")
            eng.request("play")
            changed, positions, ended = [], [], 0
            end = time.time() + 6
            while time.time() < end and not ended:
                ev = eng.wait(lambda e: e["event"] in ("track_changed", "position", "ended", "error"), 1.0)
                if ev is None:
                    continue
                if ev["event"] == "track_changed":
                    changed.append((len(positions), ev["path"]))
                elif ev["event"] == "position":
                    positions.append(ev)
                elif ev["event"] == "ended":
                    ended += 1
                else:
                    raise AssertionError(f"error event: {ev}")
            expect(ended == 1, f"{ended} ended events")
            expect(len(changed) == 1 and changed[0][1].endswith("stereo_48000.opus"),
                   f"track_changed events: {changed}")
            before = positions[:changed[0][0]]
            after = positions[changed[0][0]:]
            expect(before and before[-1]["position_ms"] >= 300, "hand-off came before the first track was nearly played")
            expect(after and all(p["duration_ms"] == 506 for p in after), "positions after the join do not describe the second track")
            return f"OK: join at {before[-1]['position_ms']} ms, then {len(after)} positions of the second track"

        check(report, "A18", "gapless: set_next joins a different format, one track_changed, one ended", gapless_null)

        def next_errors():
            eng.drain()
            eng.request("load", path=fixture("sine_16_44100.flac"))
            r = eng.request("set_next", path=fixture("does-not-exist.flac"))
            expect(r and r.get("code") == "file_not_found", f"got {r}")
            r = eng.request("set_next", path=None)
            expect(r and r["event"] == "ack", f"set_next null: {r}")

        check(report, "A19", "set_next: a missing file errors, null clears the queue", next_errors)

        def eq_protocol():
            eng.drain()
            for bad in ([], [0] * 9, [0] * 11):
                r = eng.request("set_eq", gains_db=bad)
                expect(r and r.get("code") == "bad_request", f"{len(bad)} gains: {r}")
            r = eng.request("set_eq", gains_db=[0] * 10)
            expect(r and r["event"] == "ack", f"flat: {r}")
            r = eng.request("set_eq", gains_db=[6, 5, 4, 2, 0, 0, 0, 0, 0, 0])
            expect(r and r["event"] == "ack", f"bass preset: {r}")
            eng.request("load", path=fixture("stereo_48000.opus"))
            eng.request("play")
            ev = eng.wait(lambda e: e["event"] in ("ended", "error"), 6)
            expect(ev and ev["event"] == "ended", f"did not play to the end with the EQ on: {ev}")
            eng.request("set_eq", gains_db=[0] * 10)
            return "OK: 3 bad requests refused, EQ set, a track played through it"

        check(report, "A20", "set_eq: needs ten gains, plays with the EQ on", eq_protocol)

        def replaygain_protocol():
            eng.drain()
            r = eng.request("set_replaygain", mode="track", preamp_db=float("nan"))
            expect(r is None or r.get("code") == "bad_request", f"NaN preamp: {r}")
            for mode in ("off", "track", "album"):
                r = eng.request("set_replaygain", mode=mode, preamp_db=0)
                expect(r and r["event"] == "ack", f"{mode}: {r}")
            start = len(eng.log)
            eng.request("set_replaygain", mode="track", preamp_db=0)
            seen = {}
            for name, want in (("sine_16_44100_rg.flac", "-6.50"), ("sine_44100_rg.mp3", "-6.50"),
                               ("sine_44100_rg.ogg", "-6.50"), ("sine_44100_rg.m4a", "-6.50"),
                               ("sine_48000_rg.opus", "-1.00"), ("sine_16_44100.flac", None)):
                eng.request("load", path=fixture(name))
                eng.request("play")
                ev = eng.wait(lambda e: e["event"] in ("ended", "error"), 6)
                expect(ev and ev["event"] == "ended", f"{name}: {ev}")
                time.sleep(0.15)
                line = [l for l in eng.log[start:] if "replaygain" in l and name in l]
                if want is None:
                    expect(not line, f"{name} has no tags but got: {line}")
                else:
                    expect(line and f"{want} dB" in line[-1], f"{name}: wanted {want} dB, log says {line}")
                seen[name] = want
            eng.request("set_replaygain", mode="off", preamp_db=0)
            return "OK: tags read from FLAC, MP3, Ogg, M4A and Opus; untagged file left alone"

        check(report, "A21", "set_replaygain: reads the tags of every format and applies them", replaygain_protocol)

        def scan_check():
            eng.drain()
            good = fixture("sine_16_44100.flac")
            missing = fixture("does-not-exist.flac")
            sid = eng.send("scan", paths=[good, missing, fixture("sine_44100.mp3")])
            got = []
            end = time.time() + 20
            while time.time() < end:
                ev = eng.wait(lambda e: e["event"] in ("scanned", "scan_done") and e.get("id") == sid, 1.0)
                if ev:
                    got.append(ev)
                    if ev["event"] == "scan_done":
                        break
            expect(got and got[-1]["event"] == "scan_done", f"no scan_done: {got}")
            scanned = [e for e in got if e["event"] == "scanned"]
            expect(len(scanned) == 3, f"{len(scanned)} scanned events")
            first = scanned[0]["loudness"]
            # 0.5 s of a 0.5-amplitude mono tone played from both speakers: about -6 LUFS.
            expect(-8.5 < first["integrated_lufs"] < -3.5, f"loudness {first}")
            expect(abs(first["replaygain_gain_db"] - (-18 - first["integrated_lufs"])) < 0.01, f"gain {first}")
            expect(scanned[1].get("error") and "loudness" not in scanned[1], f"missing file: {scanned[1]}")
            expect(got[-1].get("album"), "no album")
            return f"OK: {first['integrated_lufs']:.1f} LUFS, gain {first['replaygain_gain_db']:+.1f} dB; a missing file is reported; album {got[-1]['album']['integrated_lufs']:.1f} LUFS"

        check(report, "A22", "scan: measures loudness, reports a bad file, gives the album", scan_check)

        def shutdown():
            r = eng.request("shutdown")
            expect(r and r["event"] == "ack", f"shutdown: {r}")
            eng.proc.wait(timeout=3)
            expect(eng.proc.returncode == 0, f"exit code {eng.proc.returncode}")

        check(report, "A16", "shutdown acks and the process exits with 0", shutdown)
    finally:
        eng.close()

    def stdin_close():
        e2 = Engine(exe, "--null-output")
        e2.wait(lambda e: e["event"] == "ready", 5)
        e2.proc.stdin.close()
        try:
            e2.proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            e2.proc.kill()
            raise AssertionError("did not exit when stdin closed")

    check(report, "A17", "the engine exits when stdin closes", stdin_close)


# --------------------------------------------------------------------------
# Part B: the real output device
# --------------------------------------------------------------------------


def ask(prompt):
    try:
        answer = input(f"      {prompt} [Enter = yes, n = no, s = skip] ").strip().lower()
    except EOFError:
        return "skip"
    return {"": "yes", "y": "yes", "n": "no", "s": "skip"}.get(answer, "skip")


def part_b(exe, report, listen):
    print("\nPart B: the real output device (you will hear short tones)")
    eng = Engine(exe)
    devices = []
    try:
        eng.wait(lambda e: e["event"] == "ready", 5)
        eng.request("hello", protocol_version=1)

        def list_dev():
            eng.send("list_devices")
            ev = eng.wait(lambda e: e["event"] == "devices", 5)
            expect(ev, "no devices event")
            devices.extend(ev["devices"])
            expect(devices, "no output devices found")
            defaults = [d for d in devices if d["is_default"]]
            expect(len(defaults) == 1, f"{len(defaults)} default devices")
            return "OK: " + "; ".join(
                f"{d['name']}{' (default)' if d['is_default'] else ''}" for d in devices
            )

        check(report, "B1", "lists the output devices, one marked default", list_dev)
        if not devices:
            return

        eng.request("set_volume", volume=0.5)
        for i, (name, (want_ms, what)) in enumerate(PLAYABLE.items(), 1):

            def run(name=name, what=what):
                start = len(eng.log)
                positions, end = play_through(eng, name)
                expect(end and end["event"] == "ended", f"ended not reached (last event {end})")
                note = [l for l in eng.log[start:] if "converting" in l]
                text = f"OK: {note[0].split(':: ', 1)[-1]}" if note else "OK: played as is"
                if listen:
                    heard = ask(f"Did you hear a clean ~0.5 s tone ({what})?")
                    if heard == "no":
                        raise AssertionError("you did not hear a clean tone")
                    if heard == "skip":
                        return f"SKIP: not asked or skipped ({text[3:]})"
                return text

            check(report, f"B2.{i}", f"on the device: {what}", run)

        def stereo_sides():
            if not listen:
                return "SKIP: needs listening"
            eng.request("set_volume", volume=0.5)
            play_through(eng, "stereo_16_44100.flac")
            heard = ask("In the stereo file the RIGHT channel is an octave higher than the LEFT. Could you hear two different pitches?")
            if heard == "skip":
                return "SKIP: skipped"
            expect(heard == "yes", "no")

        check(report, "B3", "stereo channels are not swapped or merged", stereo_sides)

        def volume_audible():
            if not listen:
                return "SKIP: needs listening"
            for v in (0.1, 1.0):
                eng.request("set_volume", volume=v)
                play_through(eng, "sine_16_44100.wav")
            heard = ask("The first tone was very quiet and the second much louder. Right?")
            eng.request("set_volume", volume=0.5)
            if heard == "skip":
                return "SKIP: skipped"
            expect(heard == "yes", "no")

        check(report, "B4", "set_volume is audible (0.1 then 1.0)", volume_audible)

        def eq_audible():
            if not listen:
                return "SKIP: needs listening"
            eng.request("set_volume", volume=0.25)
            for gains in ([0] * 10, [0, 0, 0, 0, 12, 0, 0, 0, 0, 0]):
                eng.request("set_eq", gains_db=gains)
                play_through(eng, "sine_16_44100.wav")
            eng.request("set_eq", gains_db=[0] * 10)
            eng.request("set_volume", volume=0.5)
            heard = ask("The second tone was clearly louder than the first (the EQ lifts 500 Hz by 12 dB). Right?")
            if heard == "skip":
                return "SKIP: skipped"
            expect(heard == "yes", "the EQ made no audible difference")

        check(report, "B12", "the equaliser is audible (flat, then +12 dB at 500 Hz)", eq_audible)

        def replaygain_audible():
            if not listen:
                return "SKIP: needs listening"
            eng.request("set_volume", volume=0.5)
            eng.request("set_replaygain", mode="off", preamp_db=0)
            play_through(eng, "sine_16_44100_rg.flac")
            eng.request("set_replaygain", mode="track", preamp_db=0)
            play_through(eng, "sine_16_44100_rg.flac")
            eng.request("set_replaygain", mode="off", preamp_db=0)
            heard = ask("The same tone twice; the second was clearly quieter (it is tagged -6.5 dB). Right?")
            if heard == "skip":
                return "SKIP: skipped"
            expect(heard == "yes", "ReplayGain made no audible difference")

        check(report, "B13", "ReplayGain is audible (tagged -6.5 dB: off, then track)", replaygain_audible)

        def gapless_listen(name, what):
            def run():
                eng.drain()
                start = len(eng.log)
                eng.request("set_volume", volume=0.5)
                eng.request("load", path=fixture(name))
                eng.request("set_next", path=fixture(name))
                eng.request("play")
                ev = eng.wait(lambda e: e["event"] in ("ended", "error"), 6)
                expect(ev and ev["event"] == "ended", f"did not end: {ev}")
                time.sleep(0.2)
                dry = [l for l in eng.log[start:] if "underrun" in l]
                expect(not dry, f"the device ran dry during the join: {dry[0] if dry else ''}")
                if not listen:
                    return "OK: no underrun (not asked what you heard)"
                heard = ask(f"Two {what} tones played back to back. Was it ONE steady 1-second tone, with no click, gap or change at the half-second mark?")
                if heard == "skip":
                    return "SKIP: skipped"
                expect(heard == "yes", "you heard a break at the join")
            return run

        check(report, "B9", "gapless on the device: FLAC then FLAC", gapless_listen("sine_16_44100.flac", "FLAC"))
        check(report, "B10", "gapless on the device: MP3 then MP3 (LAME trim)", gapless_listen("sine_44100.mp3", "MP3"))
        check(report, "B11", "gapless on the device: AAC then AAC (gapless data)", gapless_listen("sine_44100_smpb.m4a", "AAC"))

        def switch_device():
            eng.drain()
            eng.request("load", path=fixture("sine_24_96000.flac"))
            eng.request("play")
            before = eng.wait(lambda e: e["event"] == "position", 3)
            expect(before, "no position")
            r = eng.request("set_device", device=None)
            expect(r and r["event"] == "ack", f"set_device: {r}")
            after = eng.wait(lambda e: e["event"] in ("position", "ended"), 3)
            expect(after, "nothing after switching device")
            expect(after["event"] == "ended" or after["position_ms"] >= before["position_ms"] - 50,
                   f"position went backwards: {before['position_ms']} -> {after}")
            eng.wait(lambda e: e["event"] == "ended", 4)

        check(report, "B5", "set_device while playing keeps going from the same place", switch_device)

        def bad_device():
            eng.drain()
            r = eng.request("set_device", device="no-such-device")
            expect(r and r["event"] == "error" and r.get("code") == "device_failed", f"got {r}")

        check(report, "B6", "set_device with an unknown id -> device_failed", bad_device)

        def after_error():
            positions, end = play_through(eng, "sine_16_44100.flac")
            expect(end and end["event"] == "ended", f"got {end}")

        check(report, "B7", "still plays after the failed set_device", after_error)

        def switch_each():
            if len(devices) < 2:
                return "SKIP: only one output device on this machine"
            for d in devices:
                r = eng.request("set_device", device=d["id"])
                expect(r and r["event"] == "ack", f"{d['name']}: {r}")
                positions, end = play_through(eng, "sine_16_44100.wav")
                expect(end and end["event"] == "ended", f"{d['name']}: {end}")
            eng.request("set_device", device=None)
            return f"OK: played on {len(devices)} devices"

        check(report, "B8", "plays on every listed device", switch_each)
    finally:
        eng.close()


# --------------------------------------------------------------------------


def part_c(exe, report, files, listen):
    print("\nPart C: your own files on the real device")
    eng = Engine(exe)
    try:
        eng.wait(lambda e: e["event"] == "ready", 5)
        eng.request("hello", protocol_version=1)
        eng.request("set_volume", volume=0.5)
        for n, path in enumerate(files, 1):
            name = pathlib.Path(path).name

            def run(path=path, name=name):
                start = len(eng.log)
                eng.drain()
                r = eng.request("load", path=str(pathlib.Path(path).resolve()))
                expect(r and r["event"] == "ack", f"load: {r}")
                expect(eng.wait(lambda e: e["event"] == "track_changed", 5), "no track_changed")
                eng.request("play")
                first = eng.wait(lambda e: e["event"] == "position", 5)
                expect(first, "no position events")
                dur = first["duration_ms"]
                print(f"      playing {name} ({dur / 1000:.1f} s); jumping to the middle after 3 s...")
                time.sleep(3)
                if dur > 12000:
                    eng.request("seek", position_ms=dur // 2)
                    time.sleep(3)
                eng.request("stop")
                notes = [l.split(":: ", 1)[-1] for l in eng.log[start:] if "converting" in l]
                text = f"{dur / 1000:.1f} s" + (f"; {notes[0]}" if notes else "")
                if listen:
                    heard = ask(f"Did {name} start cleanly, with no click, and sound right after the jump?")
                    if heard == "no":
                        raise AssertionError(f"you reported a problem ({text})")
                    if heard == "skip":
                        return f"SKIP: skipped ({text})"
                return f"OK: {text}"

            check(report, f"C{n}", f"plays {name}", run)
    finally:
        eng.close()


def part_transitions(exe, report, files, listen):
    print("\nPart C2: joining your own songs (the last seconds of each into the next)")
    eng = Engine(exe)
    try:
        eng.wait(lambda e: e["event"] == "ready", 5)
        eng.request("hello", protocol_version=1)
        eng.request("set_volume", volume=0.5)
        for n, (a, b) in enumerate(zip(files, files[1:]), 1):
            na, nb = pathlib.Path(a).name, pathlib.Path(b).name

            def run(a=a, b=b, na=na, nb=nb):
                eng.drain()
                r = eng.request("load", path=str(pathlib.Path(a).resolve()))
                expect(r and r["event"] == "ack", f"load: {r}")
                first = None
                eng.request("play")
                first = eng.wait(lambda e: e["event"] == "position", 5)
                expect(first, "no position")
                dur = first["duration_ms"]
                expect(dur > 8000, f"{na} is only {dur / 1000:.1f} s long, too short to test a transition")
                eng.request("set_next", path=str(pathlib.Path(b).resolve()))
                eng.request("seek", position_ms=dur - 5000)
                # A seek empties the output while it keeps playing, so a brief
                # dry moment right after it is expected. Count from once it has
                # refilled: what matters is the join.
                time.sleep(1.0)
                start = len(eng.log)
                print(f"      playing the last 5 s of {na}, then {nb} for 5 s...")
                changed = eng.wait(lambda e: e["event"] == "track_changed", 12)
                expect(changed, "no track_changed: the join did not happen")
                time.sleep(5)
                eng.request("stop")
                dry = [l for l in eng.log[start:] if "underrun" in l]
                expect(not dry, f"the device ran dry: {dry[0] if dry else ''}")
                if listen:
                    heard = ask("Was the change from one song to the next seamless, with no gap, click or jump?")
                    if heard == "no":
                        raise AssertionError("you heard a break at the join")
                    if heard == "skip":
                        return "SKIP: skipped"
                return "OK: joined"

            check(report, f"C2.{n}", f"{na} -> {nb}", run)
    finally:
        eng.close()


def open_info(eng, mode, file, device=None, bit_perfect=False):
    """set_output, load `file`, and return the output_info the load produced."""
    eng.drain()
    start = len(eng.seen)
    fields = {"mode": mode}
    if device:
        fields["device"] = device
    if bit_perfect:
        fields["bit_perfect"] = True
    r = eng.request("set_output", **fields)
    expect(r and r["event"] == "ack", f"set_output: {r}")
    r = eng.request("load", path=fixture(file))
    expect(r and r["event"] == "ack", f"load: {r}")
    infos = [e for e in eng.seen[start:] if e.get("event") == "output_info"]
    expect(infos, "no output_info event")
    return infos[-1]


def describe(info):
    depth = f"{info['bit_depth']}-bit" + (" float" if info.get("float") else "")
    text = f"{info['mode']} {info['sample_rate']} Hz x{info['channels']} {depth}"
    if info.get("converting"):
        text += ", converting"
    if info.get("bit_perfect"):
        text += ", bit-perfect"
    if info.get("fallback_reason"):
        text += f", fallback: {info['fallback_reason']}"
    return text


def finish(eng, timeout=8.0):
    """Play the loaded track to its end."""
    r = eng.request("play")
    expect(r and r["event"] == "ack", f"play: {r}")
    end = eng.wait(lambda e: e["event"] in ("ended", "error"), timeout)
    expect(end and end["event"] == "ended", f"ended not reached (got {end})")


def part_d(exe, report, listen):
    print("\nPart D: exclusive output (a device that cannot do it falls back; the rest need one that can)")
    eng = Engine(exe)
    devices = []
    try:
        eng.wait(lambda e: e["event"] == "ready", 5)
        eng.request("hello", protocol_version=1)
        eng.request("set_volume", volume=0.5)

        def list_dev():
            eng.send("list_devices")
            ev = eng.wait(lambda e: e["event"] == "devices", 5)
            expect(ev, "no devices event")
            devices.extend(ev["devices"])
            for d in devices:
                caps = d.get("capabilities")
                expect(caps is None or isinstance(caps.get("exclusive"), bool), f"bad capabilities on {d['name']}")
            able = [d for d in devices if (d.get("capabilities") or {}).get("exclusive")]
            return "OK: " + "; ".join(
                f"{d['name']}: " + (
                    f"exclusive {d['capabilities']['sample_rates']} Hz, {d['capabilities']['bit_depths']} bit"
                    if d in able else "no exclusive")
                for d in devices)

        check(report, "D1", "devices report what they accept exclusively", list_dev)
        if not devices:
            return
        able = [d for d in devices if (d.get("capabilities") or {}).get("exclusive")]
        plain = [d for d in devices if not (d.get("capabilities") or {}).get("exclusive")]

        def shared():
            info = open_info(eng, "shared", "sine_24_48000.flac")
            expect(info["mode"] == "shared", f"mode {info['mode']}")
            expect(not info.get("fallback_reason"), "a fallback reason without asking for exclusive")
            expect(not info.get("bit_perfect"), "bit_perfect without asking")
            finish(eng)
            return "OK: " + describe(info)

        check(report, "D2", "shared mode reports itself", shared)

        def unknown():
            eng.drain()
            r = eng.request("set_output", device="no-such-device", mode="exclusive")
            if r and r["event"] == "ack":
                r = eng.request("load", path=fixture("sine_24_48000.flac"))
            expect(r and r["event"] == "error" and r.get("code") == "device_failed", f"got {r}")

        check(report, "D3", "set_output with an unknown device -> device_failed", unknown)
        eng.request("set_output", mode="shared")

        def fallback():
            if not plain:
                return "SKIP: every device here supports exclusive"
            d = plain[0]
            info = open_info(eng, "exclusive", "sine_24_48000.flac", device=d["id"])
            expect(info["mode"] == "shared", f"expected a shared-mode fallback, got {info['mode']}")
            expect(info.get("fallback_reason"), "no fallback_reason")
            finish(eng)
            return f"OK: {d['name']}: {describe(info)}"

        check(report, "D4", "exclusive on a device that cannot do it falls back, with a reason", fallback)
        if not able:
            for ident, name in (("D5", "exclusive plays at the file's own rate"),
                                ("D6", "a 96 kHz file plays at 96 kHz"),
                                ("D7", "bit_perfect is reported honestly"),
                                ("D8", "an idle exclusive device is released and play resumes"),
                                ("D9", "a second engine cannot take a held device")):
                check(report, ident, name, lambda: "SKIP: no device here supports exclusive")
            return

        def pick(rate):
            for d in able:
                if rate in d["capabilities"]["sample_rates"]:
                    return d
            return None

        def own_rate():
            d = pick(48000)
            if not d:
                return "SKIP: no exclusive device takes 48 kHz"
            info = open_info(eng, "exclusive", "sine_24_48000.flac", device=d["id"])
            expect(info["mode"] == "exclusive", f"got {describe(info)}")
            expect(not info.get("fallback_reason"), f"fell back: {info.get('fallback_reason')}")
            expect(info["sample_rate"] == 48000, f"device runs {info['sample_rate']} Hz")
            expect(info["bit_depth"] >= 24, f"device runs {info['bit_depth']} bit for a 24-bit file")
            finish(eng)
            if listen:
                eng.request("seek", position_ms=0)
                heard = ask("Did you hear a clean tone through the exclusive device?")
                if heard == "no":
                    raise AssertionError("you did not hear a clean tone")
            return f"OK: {d['name']}: {describe(info)}"

        check(report, "D5", "exclusive plays at the file's own rate and depth", own_rate)

        def hires():
            d = pick(96000)
            if not d:
                return "SKIP: no exclusive device takes 96 kHz"
            info = open_info(eng, "exclusive", "sine_24_96000.flac", device=d["id"])
            expect(info["mode"] == "exclusive" and info["sample_rate"] == 96000, f"got {describe(info)}")
            finish(eng)
            return f"OK: {d['name']}: {describe(info)}"

        check(report, "D6", "a 96 kHz file plays at 96 kHz", hires)

        def bitperfect():
            # A stereo file, so the only reason to convert is the device.
            for d in able:
                for rate, name in ((44100, "stereo_16_44100.flac"), (48000, "stereo_48000.opus")):
                    if rate in d["capabilities"]["sample_rates"]:
                        info = open_info(eng, "exclusive", name, device=d["id"], bit_perfect=True)
                        expect(info["mode"] == "exclusive", f"got {describe(info)}")
                        expect(info["sample_rate"] == rate, f"device runs {info['sample_rate']} Hz")
                        if info.get("converting"):
                            expect(not info.get("bit_perfect"), "bit_perfect claimed while converting")
                        else:
                            expect(info.get("bit_perfect") is True, "not converting, yet bit_perfect not reported")
                        finish(eng)
                        return f"OK: {d['name']}: {describe(info)}"
            return "SKIP: no exclusive device takes 44.1 or 48 kHz"

        check(report, "D7", "bit_perfect is reported honestly", bitperfect)

        def idle():
            d = pick(48000)
            if not d:
                return "SKIP: no exclusive device takes 48 kHz"
            info = open_info(eng, "exclusive", "sine_24_48000.flac", device=d["id"])
            expect(info["mode"] == "exclusive", f"got {describe(info)}")
            print("      waiting 13 s with the device idle...")
            time.sleep(13)
            eng.drain()
            finish(eng)
            return f"OK: {d['name']}: played to the end after 13 s idle"

        check(report, "D8", "an idle exclusive device is released and play resumes", idle)

        def held():
            d = pick(48000)
            if not d:
                return "SKIP: no exclusive device takes 48 kHz"
            info = open_info(eng, "exclusive", "sine_24_48000.flac", device=d["id"])
            expect(info["mode"] == "exclusive", f"first engine got {describe(info)}")
            second = Engine(exe)
            try:
                second.wait(lambda e: e["event"] == "ready", 5)
                second.request("hello", protocol_version=1)
                second.drain()
                mark = len(second.seen)
                second.request("set_output", device=d["id"], mode="exclusive")
                r = second.request("load", path=fixture("sine_24_48000.flac"))
                infos = [e for e in second.seen[mark:] if e.get("event") == "output_info"]
                if r and r["event"] == "error":
                    # Windows also refuses a shared open on a device held
                    # exclusively, so there is nothing to fall back to.
                    expect(r.get("code") == "device_failed", f"second engine got {r}")
                    outcome = "refused: " + r["message"][:80]
                else:
                    expect(infos, "no output_info")
                    other = infos[-1]
                    expect(other["mode"] == "shared" and other.get("fallback_reason"),
                           f"second engine got {describe(other)}")
                    outcome = describe(other)
            finally:
                second.close()
            return f"OK: {d['name']}: second engine {outcome}"

        check(report, "D9", "a second engine cannot take a held device", held)
    finally:
        eng.close()


def find_engine(given):
    if given:
        return pathlib.Path(given)
    for profile in ("release", "debug"):
        p = ROOT / "target" / profile / EXE
        if p.exists():
            return p
    sys.exit("No built engine found. Run `cargo build -p echovault-engine` first, or pass --engine.")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--engine", help="path to echovault-engine (default: target/release or target/debug)")
    ap.add_argument("--part", choices=["a", "b", "d", "all"], default="all")
    ap.add_argument("--transitions", action="store_true",
                    help="with two or more --file, also play the end of each song joined to the next (gapless)")
    ap.add_argument("--file", action="append", default=[], metavar="PATH",
                    help="also play this file on the device (repeatable); your own music")
    ap.add_argument("--no-listen", action="store_true", help="play on the device but do not ask what you heard")
    ap.add_argument("--report", default="manual-check-report.txt", help="where to write the report")
    args = ap.parse_args()

    exe = find_engine(args.engine)
    missing = [n for n in PLAYABLE if not (FIXTURES / n).exists()]
    if missing:
        sys.exit(f"Missing fixtures (wrong branch?): {', '.join(missing)}")

    version = subprocess.run([str(exe), "--version"], capture_output=True, text=True).stdout.strip()
    print(f"engine   : {exe}")
    print(f"version  : {version}")
    print(f"system   : {platform.platform()}")

    report = Report()
    if args.part in ("a", "all"):
        part_a(exe, report)
    if args.part in ("b", "all"):
        part_b(exe, report, listen=not args.no_listen and sys.stdin.isatty())

    if args.part in ("d", "all"):
        part_d(exe, report, listen=not args.no_listen and sys.stdin.isatty())

    if args.file:
        listen = not args.no_listen and sys.stdin.isatty()
        part_c(exe, report, args.file, listen)

    if args.file and args.transitions:
        if len(args.file) < 2:
            sys.exit("--transitions needs at least two --file")
        listen = not args.no_listen and sys.stdin.isatty()
        part_transitions(exe, report, args.file, listen)

    c = report.counts()
    summary = f"{c['PASS']} passed, {c['FAIL']} failed, {c['SKIP']} skipped"
    print(f"\n{summary}")
    lines = [f"engine: {exe}", f"version: {version}", f"system: {platform.platform()}", ""]
    lines += [f"[{s}] {i} {n}" + (f" -- {d}" if d else "") for i, n, s, d in report.rows]
    lines += ["", summary]
    pathlib.Path(args.report).write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"report written to {args.report}")
    sys.exit(1 if c["FAIL"] else 0)


if __name__ == "__main__":
    main()
