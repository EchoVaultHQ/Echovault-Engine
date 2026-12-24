# Engine protocol v1

Transport: the app spawns `echovault-engine` and talks over its standard
streams. One JSON object per line, UTF-8, `\n` terminated.

- **stdin:** requests from the app
- **stdout:** events from the engine (protocol only, nothing else)
- **stderr:** human-readable logs
- The engine exits when stdin closes or after a `shutdown` request.

The source of truth is `crates/engine-protocol/src/lib.rs`. If this file and
the code disagree, the code wins; fix this file.

## Startup

The engine prints one line before reading anything:

```json
{"event":"ready","protocol_version":1,"engine_version":"0.0.1"}
```

The app should then send `hello`:

```json
{"id":1,"cmd":"hello","protocol_version":1}
```

Reply is `{"event":"ack","id":1}`, or an `error` with code `protocol_mismatch`.
On a mismatch the app must stop using the engine and fall back to the web
backend.

## Requests

`id` is optional. When present, the matching `ack` or `error` carries it.

| `cmd` | Fields | Reply | Status |
| --- | --- | --- | --- |
| `hello` | `protocol_version` | `ack` / `error` | implemented |
| `ping` | | `pong` | implemented |
| `shutdown` | | `ack`, then exit | implemented |
| `list_devices` | | `devices` | implemented |
| `set_device` | `device` (an id from `devices`, or `null` for the system default) | `ack` / `error` (`device_failed`) | implemented |
| `set_output` | `device` (as `set_device`; may be left out for the default), `mode` (`shared`, `exclusive`), `bit_perfect` (optional, default false), `dop` (optional, default false) | `ack`, then `output_info` once the device is open (see below); `error` (`device_failed`) for an unknown device | implemented (the sinks that honour `exclusive` are added per OS) |
| `read_cue` | `path` of a `.cue` sheet | `cue_sheet`, or `error` `decode_failed` | implemented |
| `load` | `path`, optional `replay_gain`, `cue` | `ack`, then `track_changed`; `error` on failure | implemented |
| `play` / `pause` / `stop` | | `ack` | implemented |
| `seek` | `position_ms` | `ack`, then one `position` | implemented |
| `set_volume` | `volume` (0.0 to 1.0, linear; engine applies the taper) | `ack` | implemented |
| `scan` | `paths` (1 to 5000) | one `scanned` per file, in order, then `scan_done` (no `ack`); `error` `bad_request` for an empty or oversized list | implemented |
| `set_spectrum` | `bands` (0 to 64; 0 stops) | `ack`, then `spectrum` events while playing | implemented |
| `analyze` | `path`, optional `points` (default 1000, at most 4000) | one `analysis` | implemented |
| `set_replaygain` | `mode` (`off`, `track`, `album`), `preamp_db` (optional, default 0, clamped to ±15) | `ack`, or `error` `bad_request` for a non-finite preamp | implemented |
| `set_eq` | `gains_db` (exactly 10 numbers, dB, for 31, 62, 125, 250, 500, 1k, 2k, 4k, 8k, 16 kHz; clamped to ±24) | `ack`, or `error` `bad_request` for the wrong count | implemented |
| `set_next` | `path` or `null`, optional `replay_gain`, `cue` | `ack` / `error` (same codes as `load`; `bad_request` if nothing is loaded) | implemented |
| `library_scan` | `roots`, `extensions` (with the dot), `cover_dir`, `known: [{path, size, mtime_ms}]` | `library_total`, `library_dir` / `library_error`, `library_file` in path order, `library_done` (no `ack`); `error` `bad_request` while one is running | implemented |

Unimplemented commands reply `error` with code `not_implemented`.

Playback semantics:

- `load` stops whatever was playing and leaves the new track stopped at 0; send `play` to start it. A failed `load` leaves nothing loaded.
- `play`, `seek` with no track loaded: `error` `bad_request`.
- `stop` rewinds to the start and keeps the track loaded, so `play` starts it again. The same happens when a track reaches its end, after `ended`.
- `seek` past the end is clamped; if playing, the track ends.
- `set_device` while a track is loaded reopens the output and carries on from the same position. If the chosen device later disappears, the engine falls back to the system default (logged on stderr).
- Volume is applied by the engine as `volume^3`.
- Loudness scan: `scan` measures files without playing them, to EBU R128 / ITU-R BS.1770 (the `ebur128` crate, a port of libebur128 that passes the EBU TECH 3341 and 3342 tests). The files are decoded the way playback decodes them, so what is measured is what is heard (Opus with its header gain, AAC without its priming). Rules:
  - `integrated_lufs` is the gated integrated loudness; `replaygain_gain_db` is the gain to reach the ReplayGain reference, -18 LUFS minus the loudness. `true_peak` is the oversampled peak (use it as the track's peak; it can be above 1.0 on loud masters); `sample_peak` is the highest sample.
  - A mono file is counted as the two speakers it plays from (as the engine's remix does). The LFE channel is not counted; multichannel layouts follow the usual file orders (5.1: L R C LFE Ls Rs), and layouts the standard does not cover are an approximation.
  - A file with no integrated loudness (silent, or shorter than one 400 ms block) reports an `error` instead of `loudness`, as does one that cannot be read. The scan carries on with the next file.
  - `scan_done.album` is the loudness of all the files that measured, taken as one programme: the gating runs over all their blocks, it is not an average of the tracks. Send an album's files in one `scan` to get its album gain.
  - Scans run on their own threads, so playback is not interrupted. Up to half the cores (2 to 4) work at once, each on one `scan`, so separate scans finish in any order: match replies by `id`. The files of one `scan` are measured one at a time (about 480 times real time per thread on a release build here); send several scans to use the other threads. They stop when the engine shuts down. There is no way to cancel one in the meantime.
  - The engine does not write tags. The app stores the numbers (or writes tags itself) and hands them back with `load` or `set_next` as `replay_gain: {track_gain_db, track_peak, album_gain_db, album_peak}`; any value given replaces the file's tag of the same name, and values that make no sense are ignored. This lets an untagged file be levelled without rewriting the user's files.
- ReplayGain: the engine reads the loudness tags a file carries and scales the audio by them, before the equaliser: `REPLAYGAIN_TRACK_GAIN`/`_PEAK`/`_ALBUM_GAIN`/`_ALBUM_PEAK` (Vorbis comments in FLAC and Ogg, ID3v2 `TXXX` in MP3, iTunes free-form atoms in M4A), and `R128_TRACK_GAIN`/`R128_ALBUM_GAIN` in Opus (Q7.8 dB against -23 LUFS, converted to the ReplayGain reference by adding 5 dB; `REPLAYGAIN_*` wins when a file has both). Rules:
  - `track` follows the track tags and falls back to the album ones; `album` the other way round. A file without either plays unchanged, the preamp included. `preamp_db` is added to a tagged gain.
  - If the file states its peak and the gain would take it past full scale, the gain is cut so that the peak reaches exactly full scale. The rule is gain × peak ≤ 1, so for an ordinary file a cut is never touched, while a file whose peak is already above full scale is cut further. A stated peak above 16 or below 0 is ignored as a broken tag. Without a stated peak, the gain is applied as tagged.
  - Whatever happens, output that would exceed full scale is clamped to it when a boost is in play (ReplayGain above 1, or the equaliser). This is a hard clamp, not a limiter: a sound at the edge can distort. Flat, unboosted audio is never touched.
  - Each track of a gapless pair gets its own gain; the change is a step at the join. A `set_replaygain` while a track plays glides over about 10 ms.
  - The engine logs `replaygain +/-X dB on PATH` to stderr when it starts a track at a gain other than 0. It does not measure loudness: for files without tags the loudness scan is a separate command.
- Equaliser: ten peaking filters in series (Q 1.4, the RBJ cookbook coefficients that the Web Audio spec uses), so a preset sounds the same here as in the app's Web Audio path. It runs after the converter and before volume, at the device's rate. Gains glide to a new value over about 10 ms (no click), and all zeros is an exact bypass, bit for bit. The gains belong to the engine, not to a track: they persist across `load`, `set_next` joins and `set_device`. A change reaches the sound after the audio already buffered, up to about 500 ms. A band at or above half the device's sample rate is left flat.
- Gapless: `set_next` queues one track behind the loaded one. The engine opens it at once, so errors come back on the `set_next` itself, and decodes about two seconds ahead. When the loaded track has been played out, the same output stream carries on with the queued one (no flush, no reopen): `track_changed` is sent when the device reaches the join, not when it is decoded, `position` then counts from the start of the new track with its `duration_ms`, and `ended` is sent only after the last track. The app should queue the next one when it sees `track_changed`. Rules:
  - The queued file may have any format: it is converted (channels, sample rate) to the format the output is already running, so a change between tracks needs no reopen. In shared mode that means a 44.1 kHz track after a 96 kHz one is resampled to 96 kHz.
  - A `set_next` that arrives while the loaded track is still audible still joins with no gap, even when the whole track is already buffered. One that arrives after it has been played out is too late: `ended` has already been sent and the app must `load`.
  - `load` clears the queue. `seek`, `stop`, `pause` and `set_device` keep it (a seek or device change restarts its pre-decoding). `set_next` with `null` clears it. A failed `set_next` leaves the existing queue as it was.
  - If the queued track fails to decode while pre-decoding, it is dropped and the loaded track ends with `ended`.
- Output modes: `shared` goes through the system mixer at the rate it runs (what the engine did before). `exclusive` takes the device for the engine alone and opens it at the file's own rate, channel count and bit depth where the device accepts them, so nothing is resampled or mixed. Rules:
  - Nothing resamples inside an exclusive device, so a file the device cannot take is converted by the engine: first to a clean multiple of the file's rate if one is offered (44.1 kHz to 88.2 kHz), else the lowest rate above, else the highest below; channels fall back to stereo; the bit depth is the smallest offered that holds the file's, else the deepest. `output_info.converting` is true whenever the samples do not go out as decoded.
  - If exclusive access is refused (another program holds the device, the device takes none of the formats, or this build has no exclusive backend), the engine plays in shared mode instead of failing, and `output_info.fallback_reason` says why. The app should show it.
  - The mode and device belong to the engine, not to a track: they persist across `load`. `set_output` and `set_device` with a track loaded reopen the device and carry on from the same position; with nothing loaded they only record the choice.
  - `bit_perfect`: with it on, a stream whose samples reach the device as decoded skips volume, the equaliser and ReplayGain. `output_info.bit_perfect` says whether that holds: it needs exclusive mode, the device at the file's own rate and channel count (`converting` false), and a device at least as deep as the file (24 bits assumed when the file does not say). Otherwise it is false and the DSP stays on, so the flag is never claimed falsely. While it holds, `set_volume`, `set_eq` and `set_replaygain` are remembered but not applied; they take effect again when it stops holding. A gapless join to a track that needs converting is processed normally, but the volume stays at unity for that stream.
  - An exclusive device that has been paused or stopped for 10 s is released, so other programs can use the sound card; `play`, `seek` or `set_next` reopens it at the same position (a short delay on the first `play`). A shared device is never released.
  - Linux: exclusive means ALSA `hw:` direct access, and only for a device whose id is a `hw:` PCM (for example `alsa:hw:CARD=PCH,DEV=0`). `default`, PipeWire, PulseAudio, `plughw:` and `front:` are shared only, and exclusive on them (or on the default device) falls back to shared with a reason. A `hw:` card that a sound server already holds is busy and falls back the same way; stop the server or give the card to the engine to get bit-perfect output. The sample format is chosen from what the card offers (S16_LE; S24_3LE, S24_LE or S32_LE for 24-bit; S32_LE).
  - If the device is lost while it is open (unplugged, driver reset, or no wake-up from an exclusive device for 3 s), the engine reopens it on the same device and carries on from the same position; a new `output_info` says what it got. If the device is gone it plays on the default, and an exclusive device another program has taken is reopened in shared mode. A device that fails again within 2 s stops playback with an `error` `device_failed` (`id` null). Loss is noticed on the next command if the player is paused.
  - A track of another rate than the open stream is converted to the stream's rate (gapless playback is kept), so in exclusive mode a gapless join across a rate change is resampled rather than switching the device. A `load` of a file with a different format reopens the device at the new rate.
- DSD (`.dsf`, and uncompressed `.dff`) is converted to PCM: 176.4 kHz (192 kHz for 48 kHz-family rates), 24-bit, DSD 0 dB at -6 dBFS. `bit_perfect` is never reported for it.
- Spectrum: `spectrum` carries `bands`, in dB (0 is a full-scale sine, floor -90), log-spaced from 30 Hz to 16 kHz, lowest first, about 30 times a second while playing. It is taken from the audio after ReplayGain and the equaliser, before the volume. None is sent during DoP.
- Analysis: `analysis` carries `path`, `waveform` (peak level 0 to 1 of each slice of the file, at most `points`), `dr` (DR14 method; absent under 6 s or for silence) and `integrity` (`ok`, `corrupt`, `no_checksum`, `unsupported`; only FLAC up to 24-bit can be checked). On failure `waveform` is empty and `error` says why. It shares the scan threads, so it waits only when all of them are busy.
- CUE: `cue_sheet` carries `{title?, performer?, tracks: [{number, title?, performer?, file, start, end?, replay_gain?}]}`. Positions are in CD frames (1/75 s). To play a track, `load` its `file` with `cue: {start, end}` (and its `replay_gain`, if given); position and duration are then those of the track. `set_next` takes the same, and consecutive tracks of one file join gaplessly. `track_changed.path` is the file, so the app keeps count of which track it queued.
- DoP: with `set_output {dop: true}` in exclusive mode, a DSD file goes to the DAC as 24-bit words at the DSD rate / 16 (176.4 kHz for DSD64, 352.8 for DSD128, 705.6 for DSD256), and `output_info.dop` and `bit_perfect` are true. Volume, the equaliser and ReplayGain do nothing while it holds, so the app should show that. If the device cannot run that rate and channel count at 24 bits or more, the file is converted to PCM as usual. A queued track that cannot share the stream (PCM behind DoP, or another DSD rate) reopens the device when the current one ends, with a short gap. A DAC without DoP support plays quiet noise: offer it only as an opt-in.
- Output formats: the engine opens the device with the file's rate and channel count when it can. Otherwise it opens the closest format on offer (keeping the rate if possible, then stereo) and converts: mono is duplicated to both sides, surround is downmixed to stereo (LFE dropped, no clipping), and a different sample rate is resampled. `position_ms` and `duration_ms` always describe the file, not the device. `load` fails with `device_failed` only when the device offers no usable format.

## Library scan

`library_scan` walks `roots` at any depth, following links once. A file whose size and `mtime_ms` match its `known` entry is reported `unchanged` and not opened; `size: null` forces it to be read, `mtime_ms: null` matches any time. Files listed in `known` are reported even if their extension is not in `extensions`. Other files get `hash` (SHA-256) and `tags` (`title`, `artist`, `album`, `duration` in seconds, `bit_depth`, `sample_rate`, `bitrate`, `cover`), with `tags: null` when the tags or the length cannot be read. Covers are written to `<cover_dir>/<hash>.jpg`. `library_error` names a folder or file that could not be read: do not treat what is under it as deleted. A scan without `library_done` is incomplete. Hashing uses `ECHOVAULT_SCAN_THREADS` threads (default: up to 4). To cancel, stop the process.

## Events

| `event` | Fields | When |
| --- | --- | --- |
| `ready` | `protocol_version`, `engine_version` | once, at startup |
| `pong` | | reply to `ping` |
| `ack` | `id` | command accepted |
| `error` | `id`, `code`, `message` | command failed, or a malformed line (`id` null) |
| `position` | `position_ms`, `duration_ms` (0 if unknown) | about every 100 ms while playing, and once after each `seek` |
| `track_changed` | `path` | a track was loaded, or the queued track (`set_next`) has started playing |
| `ended` | | the loaded track played to its end |
| `devices` | `devices: [{id, name, is_default, capabilities?}]`; `capabilities` is `{exclusive, sample_rates, bit_depths, max_channels}` when the backend can say what the device accepts exclusively | reply to `list_devices` |
| `output_info` | `device`, `device_name`, `mode`, `sample_rate`, `bit_depth` (32 for float), `float`, `channels`, `converting`, `bit_perfect` (only when true), `dop` (only when true), `fallback_reason` (only after a fallback) | every time the device is (re)opened: a `load` that needs another rate, `set_device`, `set_output`. It is sent before the `ack` of a `load` |
| `scanned` | `id`, `path`, and `loudness: {integrated_lufs, loudness_range_lu, sample_peak, true_peak, replaygain_gain_db, duration_ms}` or `error` | one file of a `scan` |
| `scan_done` | `id`, `album: {integrated_lufs, replaygain_gain_db, peak}` (absent if no file measured) | the last event of a `scan` |

## Error codes

`bad_request`, `protocol_mismatch`, `not_implemented`, `file_not_found`,
`unsupported_format`, `decode_failed`, `device_failed`.

## Compatibility

Additive changes (new optional field, new command, new event) keep the version.
The app must ignore unknown events. Anything else bumps `PROTOCOL_VERSION`.
