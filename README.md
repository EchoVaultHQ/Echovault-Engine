# echovault-engine

The native audio engine for [EchoVault](https://github.com/EchoVaultHQ/EchoVault).
A small Rust process that decodes and plays audio, controlled by the app over
JSON lines on stdin/stdout.

**Status:** skeleton. The handshake works; playback is built in phases, see
[`docs/PLAN.md`](docs/PLAN.md).

## Goals

Gapless playback, formats Chromium can't play (ALAC, AIFF, WavPack, DSD), and
exclusive / bit-perfect output (WASAPI, CoreAudio, ALSA).

## Try it

Building needs a Rust toolchain, `cmake`, a C compiler and **libclang** (libopus
and libwavpack are compiled from source, and the WavPack bindings are generated
at build time). On Linux, also `libasound2-dev` and `libclang-dev`.

- **Windows:** install LLVM (`winget install LLVM.LLVM`), which provides
  `libclang.dll`; if the build says it cannot find libclang, set `LIBCLANG_PATH`
  to LLVM's `bin` folder (usually `C:\Program Files\LLVM\bin`).
- **macOS:** the Xcode command line tools have it.
- **CMake 4:** WavPack's own build files ask for an old CMake policy level;
  `.cargo/config.toml` sets `CMAKE_POLICY_VERSION_MINIMUM` so that CMake 4
  accepts them. Nothing to do on your side.

```bash
cargo build
printf '{"id":1,"cmd":"hello","protocol_version":1}\n{"cmd":"shutdown"}\n' | cargo run -q -p echovault-engine
```

```
{"event":"ready","protocol_version":1,"engine_version":"0.1.0-alpha.1"}
{"event":"ack","id":1}
{"event":"ack","id":null}
```

## Manual testing

CI proves the engine decodes and plays to a null output on three OSes. It cannot
hear anything, so this section is how a person checks the parts that need a real
sound card and real ears. Run it on each OS you care about and send back the
report file.

### 1. Get the right build

You need the Rust toolchain (`rustup`), `cmake`, a C compiler and libclang
(libopus and libwavpack are built from source; see "Try it" above for where to
get libclang), and Python 3 (standard library only). On Linux also
`sudo apt install libasound2-dev libclang-dev`.

```bash
git switch feat/phase2-gapless      # or main, once PR #5 is merged
cargo build -p echovault-engine     # first build takes a few minutes
```

The checks need the fixtures in `crates/engine-core/tests/fixtures/`, which are
committed. If the script says fixtures are missing, you are on the wrong branch.

### 2. Run the checks

```bash
python tools/manual_check.py
```

Turn your volume to something comfortable first: the script plays about thirty
short tones (half a second each) at half the engine's volume. It runs in parts:

| Part | Needs | What it does |
| --- | --- | --- |
| **A** | nothing (`--null-output`) | The protocol, errors, every format playing to `ended` with the right length, seek, pause, stop, volume, gapless queueing, the equaliser command, ReplayGain from every format, loudness scanning, shutdown. 38 checks, about 12 seconds |
| **B** | speakers or headphones | Plays every fixture on the real default device, then gapless joins and device switching. It asks you what you heard |
| **C** | your own music | `--file PATH`, repeatable: plays each file, jumps to the middle, asks if it sounded right |
| **C2** | your own music | `--transitions` with two or more `--file`: plays the last 5 seconds of each song joined to the next one, and asks if the change was seamless |

Useful flags: `--part a` (no sound at all), `--no-listen` (play on the device but
do not ask questions), `--engine PATH` (test a downloaded binary instead of your
build), `--report FILE` (default `manual-check-report.txt`).

When it asks "Did you hear..." press Enter for yes, `n` for no, `s` to skip.
Answer `n` for anything that is not a clean steady tone: a click or pop at the
start or end, a crackle, a wrong pitch, silence, a stutter.

### 3. Try it on real music

The fixtures are synthetic half-second tones. Real files catch what they cannot,
so pick a few of your own, ideally one of each:

```bash
python tools/manual_check.py --part a --file "D:/Music/song.flac" --file "D:/Music/song.m4a" --file "D:/Music/song.opus"
```

Worth including: a 24-bit or 96 kHz FLAC, an MP3, an M4A ripped by iTunes (it
carries real gapless data), an Opus file, and a mono file. For each, the script
plays it, jumps to the middle of the track after three seconds, and asks if it
started cleanly and sounded right after the jump.

**Gapless.** Checks B9 to B11 queue a half-second tone behind itself (FLAC, MP3, AAC).
Half a second of 440 Hz is exactly 220 cycles, so a perfect join sounds like one
steady one-second tone. A click, a dropout or a pitch change at the half-second
mark is a failure. Besides asking you, the script reads the engine's log and
fails on any `output underrun` during the join, so a gap too short to hear still
shows up. For real music, `--transitions` is the true test; use two tracks that
run into each other (a live album, a DJ mix, a classical work) if you have them:

```bash
python tools/manual_check.py --part a --transitions --file "D:/Music/album/01.flac" --file "D:/Music/album/02.flac"
```

**Equaliser.** B12 plays a 440 Hz tone flat, then with 500 Hz lifted by 12 dB,
and asks if the second was clearly louder. The shell below has the app's presets,
so a real song is the better test: `eq bass`, `eq vocal`, `eq flat`, or one band
at a time with `eq 4 12`. Changes follow the music with up to half a second of
delay (the audio already in the output buffer was filtered before the change).
`eq flat` must sound exactly like it did before you touched anything.

**ReplayGain.** A21 reads the loudness tags of one fixture per format (FLAC, MP3,
Ogg, M4A, Opus) and checks the gain the engine logs for each; B13 plays a tagged
tone with ReplayGain off and then on and asks if the second was quieter. For your
own music, `rg track` in the shell shows the gain the engine finds in each song
(look for `replaygain -x.xx dB on ...` in the log lines). A song without tags plays
unchanged, which is also correct. If you have a library tagged by `loudgain`,
foobar2000 or similar, that is the most useful test: send me the gain it logged
for a few songs and the values the tagger wrote.

**Loudness scan.** A22 scans three fixtures (one good, one missing, one MP3) and checks
the answer. The better test is your own music, in the shell, which prints one line
per song and then the album:

```
scan "C:\path\to\song one.flac" "C:\path\to\song two.flac"
```

Look at the `ReplayGain` value: it is how much the engine would turn the song up
or down to reach -18 LUFS. Loud modern masters read around -6 to -9 LUFS (a gain of
-9 to -12 dB), older and classical recordings much lower. A true peak above 1.000
is normal on loud masters. If you have a tool you trust (foobar2000's ReplayGain
scan, `loudgain`, `ffmpeg -af ebur128`), send me its number for the same song:
they should agree to within 0.1 LU.

### 4. Things only a long track can show

For these use the interactive shell with a track a few minutes long:

```bash
python tools/engine_shell.py
```

```
> load D:/Music/long-song.flac
> play
> seek 90          jump to 1:30: it should sound right at once, with no burst of noise
> pause            silence, and the position stops moving
> play             carries on from the same place
> vol 0.2          quieter
> devices          lists the outputs, with a number each
> device 1         switch to the second one while it plays: the sound moves, the position does not jump
> device default   back to the system default
> quit
```

The unplug test: play a long track on headphones (`device N`), then pull the
headphones out. The engine should fall back to the system default device and
keep playing from the same place (look for a `[engine log]` line saying so), not
stop or crash. Plug them back in and `device N` again.

### 5. What to send back

1. The contents of `manual-check-report.txt` (it lists every check with its
   result, and which files needed format conversion).
2. Your OS and version, and the names of the devices from check B1.
3. In your own words, anything you heard that was not a clean tone: which file,
   where (start, end, after a jump), and what it sounded like.
4. For section 4, what happened on each command.

A `FAIL` line says what it expected and what it got; that is usually enough to
find the bug.

### What the checks cannot tell you

- **Resampling.** The engine only resamples when the device does not offer the
  file's sample rate. Many devices offer every rate, so Part B may show no
  `converting` line with two different Hz values. In that case the resampler was
  not used on your machine; the unit tests cover it, and a device that is
  limited to 48 kHz (many USB and Bluetooth outputs) is the real test.
- **Hardware buffers.** The join is exact in the engine's own clock. A device
  with a very large buffer, or Bluetooth with its own delay, can shift when you
  hear it, but not whether there is a gap.
- **The app.** This tests the engine on its own. The app does not use it yet.

## Layout

| Path | Purpose |
| --- | --- |
| `crates/engine-protocol` | Wire types shared with the app |
| `crates/engine-core` | Command handling, player, decode, DSP |
| `crates/engine-cli` | The `echovault-engine` binary |
| `docs/PLAN.md` | Phased implementation plan |
| `docs/PROTOCOL.md` | The stdin/stdout protocol |
| `tools/manual_check.py`, `tools/engine_shell.py` | Manual test driver and interactive shell (see Manual testing) |

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test --workspace
```

On Linux install `libasound2-dev` first (needed once audio output lands).

## Releases

Tag `vX.Y.Z`. CI builds Windows x64, macOS arm64 and Linux x64, and publishes
the binaries, `SHA256SUMS` and `engine-manifest.json` to a GitHub release. The
app pins a version by copying that manifest.

## License

MIT. Third-party licences are tracked in `THIRD_PARTY_LICENSES.md`.
