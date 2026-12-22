# EchoVault native audio engine: implementation plan

This is the hand-off document. A new session should be able to read this file,
`docs/PROTOCOL.md` and the skeleton, then start at the first unchecked task.

- **Engine repo:** `EchoVaultHQ/echovault-engine` (this repo). Rust workspace, ships a single `echovault-engine` binary per platform.
- **App repo:** `EchoVaultHQ/EchoVault` (Electron + Vue). Spawns the engine as a child process.
- **Scope decision:** APE is dropped. Formats in scope are listed in section 4.

## 1. Why this exists

Playback today is Chromium's `<audio>` element plus a Web Audio graph
(`src/frontend/store/player.js` in the app repo). That path cannot do:

| Gap | Cause |
| --- | --- |
| ALAC, AIFF, WavPack, DSD | Chromium's bundled ffmpeg does not enable them |
| True gapless | `<audio>` swaps sources; there is a gap and no encoder-delay trimming |
| Bit-perfect / exclusive output | Web Audio always runs through the OS shared mixer at one sample rate |
| Real ReplayGain / R128 | Only a 1.5 s RMS estimate exists |

The engine replaces decode + DSP + output. Everything else (library, DB,
covers, lyrics, Last.fm, Enhance Studio, UI) stays in the app.

## 2. Architecture

```
Vue UI -> Pinia player store -> preload (window.api.engine.*) -> main process
   -> backend/main/engine.js (spawn, supervise, JSON lines) -> echovault-engine
         stdin:  Request  { id?, cmd, ... }
         stdout: Event    { event, ... }
         stderr: logs only (forwarded to electron-log)
```

Inside the engine:

```
 control thread (stdin loop) --commands--> player thread
 player thread: owns decoders, the gapless queue, DSP chain
   decoder (symphonia / pure-Rust parsers)
     -> f32/f64 frames -> DSP (gain, EQ, resample only if needed)
     -> lock-free SPSC ring buffer (rtrb)
 output thread (audio callback or exclusive-mode loop)
   pops frames from the ring buffer, never blocks, never allocates
   counts frames played -> position source of truth
```

Rules that must hold from phase 1:

- The audio callback never locks, allocates, logs or does I/O. Only the ring buffer and atomics.
- Position and "ended" come from frames actually handed to the device, not from the decoder.
- stdout is protocol only. A stray `println!` corrupts the stream. Use `eprintln!`/`log` to stderr.
- The engine exits when stdin closes, so it never outlives the app.
- Every protocol change bumps `PROTOCOL_VERSION`; the app refuses a mismatched engine.

## 3. Repository layout

```
crates/engine-protocol   serde types: Request, Command, Event, ErrorCode (no logic)
crates/engine-core       Engine: command handling, player thread, decode, DSP
crates/engine-output     (phase 1+) AudioSink trait and backends, one module per OS API
crates/engine-cli        main.rs host loop (stdin/stdout), `--null-output`, `--version`
docs/PLAN.md PROTOCOL.md
```

Split `engine-output` out of core in phase 1 so platform-specific code and
`unsafe` stay in one crate.

## 4. Format and library choices

| Need | Choice | Notes |
| --- | --- | --- |
| FLAC, WAV, MP3, AAC, ALAC (in `.m4a`), Ogg Vorbis, AIFF | `symphonia` (MPL-2.0) | Enable only the features used. Verify each format against fixtures, do not trust the feature list |
| Opus | `symphonia-adapter-libopus` (bundled libopus, BSD-3-Clause) | Symphonia has no Opus decoder. Chromium plays Opus today, so this was a regression risk. Chosen over the pure-Rust `opus-decoder` (0.1.x, single maintainer, unproven) because libopus is the reference decoder. Costs a `cmake` and C compiler at build time; all three CI runners have both |
| WavPack | libwavpack via FFI (BSD) | No mature pure-Rust decoder. Vendor it as a build-script dependency |
| DSD (`.dsf`, `.dff`) | Own small parsers + DSD to PCM | Containers are simple. See phase 4 |
| Output (shared, all OS) | `cpal` (Apache-2.0) | cpal's WASAPI backend is shared mode only |
| Output (WASAPI exclusive) | `wasapi` crate (MIT) or `windows` crate directly | |
| Output (CoreAudio exclusive) | `coreaudio-rs` / raw `AudioObject*` calls | Hog mode and nominal sample rate |
| Output (ALSA direct) | `alsa` crate | `hw:` devices, exact format negotiation |
| Resampling | `rubato` (MIT) | Used only when the device cannot take the file's rate |
| Ring buffer | `rtrb` | |
| Tags / ReplayGain | `lofty` for tags; symphonia metadata for the playback path | |

Every dependency goes into `THIRD_PARTY_LICENSES.md` in the same PR that adds
it.

### Licence rules

- Engine licence is MIT. Allowed deps: MIT, Apache-2.0, BSD, MPL-2.0 (file-level copyleft, fine as an unmodified dependency).
- GPL or LGPL code is not added without a written decision here. In particular: do not link FFmpeg.
- Do not add the Steinberg ASIO SDK until its licence has been read. ASIO is deferred (section 9).

## 5. Phases

Each phase ends with a tagged release (`v0.N.0`) that the app can consume.
Check boxes as work lands.

### Phase 0: skeleton and CI (done in the first session)

- [x] Cargo workspace, protocol crate, core crate with the handshake, CLI host loop
- [x] CI: fmt, clippy `-D warnings`, tests on Windows/macOS/Linux, stdio smoke test
- [x] Release workflow: tag `v*.*.*` builds 3 targets, publishes binaries, `SHA256SUMS`, `engine-manifest.json`
- [ ] Confirm the first CI run is green (the skeleton was written without a local Rust toolchain; fix any fmt/clippy complaints)
- [ ] Add `CONTRIBUTING.md` and issue templates if wanted

### Phase 1: decode and shared-mode output (target 2 to 3 weeks)

Engine:

- [x] `engine-output` crate with `AudioSink` trait: `open(format) -> Sink`, `write(frames)`, `latency()`, `device_list()`. Backends: `cpal` shared and `NullSink` (for CI, selected by `--null-output`)
- [x] Decoder wrapper over symphonia: open path, probe, expose `duration`, `sample_rate`, `channels`, `bit_depth`, seekable decode to interleaved `f32`
- [x] Player thread: `load`, `play`, `pause`, `stop`, `seek`, `set_volume` (apply the v^3 taper the app uses today)
- [x] Ring buffer between player and output; underrun counter exposed in a debug event
- [x] Events: `position` about every 100 ms while playing, `track_changed`, `ended`, `error` with a proper `ErrorCode`
- [x] `list_devices` and `set_device` (add the command, bump protocol if needed), with `default` fallback when the device disappears
- [x] Format negotiation and conversion: when the device cannot take the file's format, open the closest one and remix channels / resample with `rubato` (`engine-core/src/convert.rs`, `engine-output/src/negotiate.rs`). Verified with restricted-device tests; the resampler has not yet run on real hardware (needs a device without the file's rate)
- [x] Formats: FLAC, WAV, MP3, AAC/M4A (AAC), Ogg Vorbis (each verified against a fixture). Opus can slip to phase 2 but must land before the native engine becomes the default
- [x] Opus (mono and stereo fixtures): length excludes the pre-skip, seeks decode 200 ms of pre-roll so libopus has settled at the target (80 ms, the RFC minimum, left 4 to 13% error on the test tone), and a seek before the first read or into the pre-skip is handled by the decoder rather than by libopus. Not yet covered: multichannel Opus (channel mapping family 1), and files that switch between SILK and CELT, whose pre-roll may need to be longer

Engine tests:

- [x] Fixture set (committed, ~200 KB, regenerate with `tools/gen_fixtures.py`): 0.5 s sines, FLAC at 16/44.1, 24/48, 24/96 plus a stereo file, WAV 16/44.1 and 24/48, and one each of MP3, M4A (AAC) and Ogg Vorbis. Not the full rate x depth matrix; add cases as bugs need them
- [x] FLAC bit-exactness: decode and compare the PCM MD5 with the MD5 stored in FLAC STREAMINFO
- [x] Seek accuracy: seek to N ms, first frame is within one packet of N
- [x] Null-sink end-to-end: `load` then `play` reaches `ended` with the expected frame count

App integration (in `EchoVaultHQ/EchoVault`):

- [ ] Extract a `PlaybackBackend` interface from `src/frontend/store/player.js` (load, play, pause, seek, setVolume, setEq, `onPosition`, `onEnded`, `onError`). Move the current `<audio>` + Web Audio code behind it unchanged (`WebAudioBackend`). Do this first and ship it alone; it must not change behaviour
- [ ] `src/backend/main/engine.js`: locate the binary, spawn it, do the `hello` handshake, parse lines, restart on crash with backoff, forward stderr to `electron-log` (`"engine :: ..."`), kill on `before-quit`
- [ ] `register*Handlers` module `engine:*` IPC, `window.api.engine.*` in `src/preload.js`, `EngineBackend` in the renderer
- [ ] Settings toggle `playback.engine = web | native`, default `web`
- [ ] Binary location: dev uses `ECHOVAULT_ENGINE_PATH` or downloads via `engine-manifest.json` pinned in the app repo (reuse `src/backend/main/downloader.js`, same pattern as `enhancer-manifest.json`). Packaged builds ship it in `process.resourcesPath/engine/`; update `forge.config.js` and the `closeBundle` copy hook in `vite.main.config.mjs` if the manifest must be copied
- [ ] Add the engine origin/assets to nothing in the CSP: the engine never touches the renderer, so no CSP change is expected
- [ ] i18n keys in both `en.json` and `ja.json` for the toggle and engine errors
- [ ] Tests: mock `window.api.engine` in the frontend project; unit-test `engine.js` against a fake child process

Exit criteria: with `playback.engine = native`, play, pause, seek, skip, volume,
queue advance and output device switching work on all three OSes for the five
formats; no regressions with the setting on `web`.

### Phase 2: gapless, more formats, DSP (2 to 3 weeks)

- [x] Gapless: `set_next` opens a second decoder and pre-decodes about 2 s. The player keeps feeding the same ring from the queued track with no flush and no new `open` on the sink; `track_changed` is sent when the device clock (`frames_played`) reaches the join, so the app's display changes with the sound. Covered by tests with a sink that pulls at real-time speed and records any moment the ring ran dry (the first version of that detector could not see gaps shorter than its 10 ms pull, which a mutation test showed; it now pulls every 1 ms). Not covered: hand-off timing on a real device with a large hardware buffer (manual test B9 to B11 and `--transitions`), and exclusive mode, where a rate change needs a reopen (phase 3)
- [x] Trim encoder delay and padding. Measured on the fixtures: symphonia 0.6 already trims MP3 (LAME/Xing) and Vorbis to the exact frame count; Opus is handled in the decoder (pre-skip). It does **not** apply MP4 gapless data, so `engine-core/src/mp4_gapless.rs` reads `iTunSMPB` and the track's edit list (`elst`) and the decoder drops the priming and padding for AAC. `iTunSMPB` wins over the edit list; several edits or empty edits are ignored rather than guessed at. AAC seeks decode 2048 frames of pre-roll. Fixtures `sine_44100_elst.m4a` and `sine_44100_smpb.m4a` are the PyAV file with its container patched. Still to do with ALAC: it uses the same container, so the same code applies once the decoder is enabled. Not covered: AAC in non-MP4 containers (raw ADTS has no gapless data)
- [x] Format change between tracks (rate or channel count): in shared mode the queued track is converted to the format the stream already runs (remix, `rubato`), so there is no reopen and no gap. A reopen would only be needed in exclusive mode (phase 3)
- [x] Formats: ALAC and AIFF. Symphonia 0.6 already has both; enabling the `alac` and `aiff` features is all it took, no new library or licence. Verified on 16 and 24-bit fixtures: the decode equals the source sine, seeks land on the exact frame, and the output reaches the sink bit for bit. Symphonia does not report ALAC's bit depth, so it is read from the codec's config block. The MP4 gapless code (iTunSMPB, edit list) applies to ALAC too: because it is lossless, a fixture told to skip 1000 frames and play 20000 must equal the untrimmed decode sliced, and it does, bit for bit, including seeks. Not covered: ALAC at 32-bit or 20-bit, AIFF-C (compressed AIFF), and ALAC from iTunes itself
- [x] Formats: WavPack, through libwavpack (BSD-3-Clause, bundled and built from source by the `wavpack` crate, 5.6.0). Symphonia has no WavPack decoder, so `Decoder` now wraps two sources: symphonia, and `wavpack.rs` for `.wv` (recognised by name or by the `wvpk` magic). Covers lossless and hybrid-lossy (played without its `.wvc`, as other players do), 8 to 32-bit integer and 32-bit float, any channel count, sample-accurate seeks, and APEv2 ReplayGain tags. Verified by comparing against the FLAC fixtures: the `.wv` files hold the same integers, so the decode must be identical, and it is, bit for bit, at 16 and 24 bits and in stereo; also float, a lossy hybrid, seeks across blocks, truncated and non-WavPack files, ReplayGain, gapless and scanning. **New build requirement: libclang** (the crate generates its bindings with `bindgen`), plus a CMake 4 workaround in `.cargo/config.toml`. Not covered: DSD-in-WavPack (refused with `unsupported_format`; Phase 4), `.wvc` correction files (the crate cannot open them), 20-bit and other odd depths (assumed right-justified, untested), and real-world files from other encoders
- [x] DSP chain in the engine, ported from the app: 10-band peaking EQ (same band centres as `EQ_BANDS`, Q 1.4, the Web Audio coefficients), in `f64` internally. `set_eq { gains_db: [10] }`; the app keeps the presets and sends the ten gains, so there is one list of presets. Verified against an independent numpy calculation of the response (not only against its own formulas) and a mutation check on Q, the centres and the dB scaling. Master gain was already the volume stage. Not covered: a listening comparison against the Web Audio path, or the EQ on very low sample rates (bands at or above Nyquist are left flat, as Web Audio does)
- [x] ReplayGain: read `REPLAYGAIN_TRACK_GAIN/ALBUM_GAIN/PEAK` tags, apply with clipping protection; `set_replaygain { mode: off | track | album, preamp_db }`. Tags are read from FLAC, Ogg, MP3 (this needed symphonia's `id3v2`/`id3v1` features, which were off), M4A and Opus (`R128_*`, +5 dB to the ReplayGain reference). A stated peak limits a boost; a hard clamp at full scale catches boosts without one (also the equaliser's), and is a clamp, not a limiter. Each track of a gapless pair has its own gain. Tested with tagged fixtures per format, exact levels, and seven mutation checks. Not covered: tags from real taggers beyond mutagen (loudgain, foobar2000, iTunes), APE tags, and a real limiter
- [x] EBU R128 loudness scan (`ebur128` crate, MIT) as an on-demand command the scanner can call to fill missing ReplayGain. `scan { paths }` returns per-file loudness (integrated, range, sample and true peak, the ReplayGain gain) and an album loudness gated over all the files. Verified against the EBU TECH 3341 reference signal (stereo -23 dBFS reads -23.0 LUFS at 44.1, 48 and 96 kHz), ten steps of level, mono counted as both speakers, and gating of an album that is not an average. About 480x real time on a release build here. Added: `load` and `set_next` take optional `replay_gain` values, so the app can store a scan and play untagged files levelled without rewriting them. Not covered: the other EBU TECH 3341/3342 signals (the crate passes them upstream; ours are only a handful), a cancel command, scanning in parallel across files, and writing tags (the app's job)
- [ ] App: switch the EQ and normalization UI to send commands when the native engine is active; keep Web Audio path for `web`
- [x] Gapless tests: 0.5 s of 440 Hz is exactly 220 cycles, so a file played twice is one continuous tone. Lossless output is checked bit for bit (A then B), every neighbouring-sample step is at most the sine's own step, MP3, Vorbis and both AAC fixtures give exactly 44100 frames for the pair, and a mono 44.1 kHz FLAC followed by a stereo 48 kHz Opus file joins with the right length
- [ ] ALAC in the app: remove it from the "cannot play" notes in README and `audioFormats.js` once the native engine is default, and extend `AUDIO_FORMATS` (`.aif`, `.aiff`, `.wv`, `.dsf`, `.dff`) behind the engine capability flag, not unconditionally (the `web` backend still can't play them)

Exit criteria: an album with gapless tracks (a live album or a DJ mix) plays
with no audible gap; ALAC/AIFF/WavPack/Opus play; EQ and ReplayGain work.

### Phase 3: exclusive and bit-perfect output (3 to 4 weeks, the hard part)

- [x] Protocol: `set_output { device, mode: shared | exclusive }`, an `output_info` event (device, mode, rate, bit depth, channels, `converting`, `fallback_reason`), and optional `capabilities` on `devices`. All additive, so `PROTOCOL_VERSION` stays 1. The player falls back to shared mode when exclusive is refused and says why. `AudioSink::open_output` carries the mode; `NullSink::with_exclusive` is a fake exclusive device for CI. Exclusive format choice is pure logic in `negotiate::choose_exclusive` (exact rate, else a clean multiple, channels, depth rounds up), and the `f32` to 16/24/32-bit packing with optional TPDF dither is in `pack.rs`, both unit-tested without hardware
- [ ] **Windows:** WASAPI exclusive in event-driven mode (`wasapi_exclusive.rs`, used through `PlatformSink`). Done and tried on this machine's HDMI outputs (48 kHz / 24-bit integer, played to `ended`; the default Realtek output reports no exclusive support and falls back). Probes `IsFormatSupported` per rate and depth, tries 24-bit packed then 24-in-32, aligns the buffer period, maps device-in-use and exclusive-not-allowed to a fallback. Device loss while playing is handled (the backend raises a failure flag, the player reopens on the same device or the default, gives up with `device_failed` after a repeat within 2 s; tested with a fragile sink, not by pulling a real cable). MMCSS Pro Audio scheduling for the device loop, release of an idle exclusive device after 10 s, and `bit_perfect` (volume, EQ and ReplayGain bypassed, reported honestly in `output_info`) are done and tested. **Still to do:** a listening test on a USB DAC at 96 kHz / 24-bit, `docs/HARDWARE.md`
- [ ] **macOS:** CoreAudio (`coreaudio_exclusive.rs`): written and cross-checked for `aarch64-apple-darwin` in CI, **not yet run on a real device**. Takes hog mode, sets the nominal rate and the stream's integer physical format to the file's own (the IOProc still gets `f32`; the HAL converts), and watches `DeviceIsAlive` for device loss. Restores the previous rate and format and releases hog mode on stop; the previous settings are also written to a temp file and put back by `restore_after_crash()` at start-up. Needs a USB DAC test on a Mac
- [ ] **Linux:** ALSA `hw:` direct access (`alsa_exclusive.rs`): written and compiled in CI, **not yet run on a real card** (this PC is Windows, and CI has no sound hardware). Only `hw:` ids qualify; busy cards and plugin devices fall back to shared with a reason. Format choice, the id mapping and sample packing are unit-tested everywhere. Original task: ALSA `hw:` direct access with exact format negotiation and `snd_pcm_hw_params` failure reporting. PipeWire and PulseAudio stay shared mode through cpal; document that bit-perfect needs `hw:`
- [x] Exclusive sinks pack `f32` to the device's integer format (16, 24 or 24-in-32) with TPDF dither only when the device is shallower than the file (`pack.rs`); a `bit_perfect` mode disables the DSP chain (volume, EQ, ReplayGain) and says so in `output_info`
- [x] Sample-rate switching between tracks: close and reopen exclusive streams. The old stream is faded out first (device-side gain ramps over about 10 ms, then a 20 ms wait before closing), also on a device or mode change. Unit-tested; **not yet checked by ear**, and the new stream gets no fade-in
- [ ] Manual hardware test matrix recorded in `docs/HARDWARE.md`: at least one USB DAC per OS, the built-in output, Bluetooth (shared only)
- [ ] App: output settings page with mode, device, and an "Output: 96 kHz / 24-bit / exclusive" line in the player bar
- [x] CI cannot test drivers. Format negotiation (`choose_exclusive`), ALSA id mapping and sample packing are unit-tested against fake capability tables; the real thing is tested by hand and recorded in `docs/HARDWARE.md`

Exit criteria: on each OS, a 96 kHz/24-bit FLAC plays in exclusive mode with the
device showing 96 kHz/24-bit, and returning to shared mode restores the system.

### Phase 4: DSD and extras

- [ ] `.dsf` and `.dff` parsers (DSD64/128/256), seek, metadata (ID3 in DSF). Done: `.dsf` playback and exact seeks (`engine-core/src/dsf.rs`), tested with generated files. `.dff` too (`dff.rs`; DST compression is refused). To do: real-world files. ReplayGain is read from the ID3v2 `TXXX` frames
- [ ] DoP packing (24-bit PCM carrier at DSD rate / 16 with 0x05/0xFA markers) for DACs that support it. Only valid in exclusive mode with no DSP; add `dop` to `output_info`. Done and tested with a fake device (`set_output {dop}`). **Still to do:** a listening test on a DoP DAC
- [x] DSD to PCM fallback with a decimation FIR for shared mode or DACs without DoP. 176.4 kHz (192 kHz for the 48 kHz family), 24-bit, unity gain (DSD 0 dB is -6 dBFS), 50 kHz low-pass; never reported as bit-perfect. Not yet checked by ear or benchmarked
- [ ] CUE sheet support (single-file albums): parse `.cue`, expose virtual tracks with start/end offsets. Needs scanner and DB changes in the app (a track row per cue entry with an offset). Engine done (`read_cue`, `cue` on `load`/`set_next`); the app part is still to do
- [x] Spectrum / waveform feed: `analyze` returns an overview waveform, `set_spectrum` streams FFT bands. The app has nothing that draws them yet
- [ ] DR meter, ABX comparator (needs two synchronised sinks or fast switching), audio integrity check (decode full file, compare against FLAC MD5). DR and integrity done (`analyze`); the DR figure has not been compared with another DR meter. ABX is left until the app has a design for it
- [ ] Revisit ASIO and Windows ARM. ASIO stays deferred (its SDK licence has not been read). Windows ARM is built and tested in CI; it is not in the release matrix yet

## 6. Protocol evolution

`docs/PROTOCOL.md` is the contract. When adding a command or event:

1. Update `crates/engine-protocol` and its round-trip tests.
2. Update `docs/PROTOCOL.md`.
3. Additive change (new optional field, new command): keep `PROTOCOL_VERSION`. Breaking change: bump it.
4. The app's `engine.js` checks `ready.protocol_version` and the manifest's `protocolVersion` before using a binary.

## 7. Release and distribution

- Tag `vX.Y.Z` in this repo. `release.yml` builds `win32-x64`, `darwin-arm64`, `linux-x64`, uploads the binaries, `SHA256SUMS` and `engine-manifest.json`.
- A tag with a hyphen (`v0.2.0-beta.1`) is published as a prerelease.
- The app repo pins a version by copying that manifest (`engine-manifest.json` at the app repo root), the same way `enhancer-manifest.json` works for the enhancer. Bumping the engine in the app is a one-file PR.
- macOS binaries are unsigned. The app is unsigned too (see the README's first-launch note). When the app gets signed, sign the engine in the same step.
- Not built yet: `aarch64-pc-windows-msvc`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`. Add to the matrix in `release.yml` when there is demand (Linux ARM needs cross-compiled ALSA).

## 8. Testing strategy

| Level | What | Where |
| --- | --- | --- |
| Unit | Protocol round trips, command handling, DSP maths, format negotiation tables | `cargo test`, every push, 3 OSes |
| Decode | Fixtures per format, FLAC MD5 check, seek accuracy | CI, no audio device needed |
| Pipeline | Null sink end to end, gapless continuity | CI |
| stdio | Real binary handshake | `smoke` job in `ci.yml` |
| Hardware | Exclusive mode on real DACs | Manual, `docs/HARDWARE.md` |
| App | Fake child process for `engine.js`, mocked `window.api.engine` | App repo (vitest) |

Keep `RUSTFLAGS=-D warnings` and clippy clean from the start.

## 9. Risks and open questions

- **cpal does not do WASAPI exclusive.** Phase 3 therefore writes its own Windows and macOS sinks. Budget for it; do not assume cpal will grow the feature.
- **WavPack needs a C library.** Opus is decided (bundled libopus through `cmake`, see the formats table); WavPack can follow the same route. Release builds are native per OS, so there is no cross-compile matrix yet. Add one and revisit if that changes.
- **Gapless across sample-rate changes** cannot be fully gapless on exclusive devices. Document it instead of promising it.
- **Crash safety for CoreAudio hog mode and rate changes.** Needs a restore-on-next-launch path.
- **Process boundary latency.** Control latency over a pipe is fine (a few ms). Audio never crosses it. If the UI needs live visualisation, send decimated data at about 30 Hz, never raw frames.
- **Two engines to maintain** until `web` is retired. Keep `web` as the fallback for at least two releases after `native` becomes the default.
- **ASIO** is deferred: needs the SDK licence and a Windows-only code path, and WASAPI exclusive covers most users.
- **Open:** do we want the engine usable headless by `EchoVault-CLI`? The protocol already allows it; decide before phase 3.

## 10. Conventions

- Rust 2021, stable toolchain, `cargo fmt` and clippy clean.
- No `unwrap()`/`expect()` on paths driven by user files or devices; map to `ErrorCode`.
- `unsafe` only in `engine-output` platform modules, each block with a `// SAFETY:` comment.
- Commit messages follow the app repo style: `feat(engine): ...`, `fix(output): ...`, `chore(ci): ...`.
