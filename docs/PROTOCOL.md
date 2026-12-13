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
| `load` | `path` | `ack`, then `track_changed`; `error` on failure | implemented |
| `play` / `pause` / `stop` | | `ack` | implemented |
| `seek` | `position_ms` | `ack`, then one `position` | implemented |
| `set_volume` | `volume` (0.0 to 1.0, linear; engine applies the taper) | `ack` | implemented |
| `set_replaygain` | `mode` (`off`, `track`, `album`), `preamp_db` (optional, default 0, clamped to ±15) | `ack`, or `error` `bad_request` for a non-finite preamp | implemented |
| `set_eq` | `gains_db` (exactly 10 numbers, dB, for 31, 62, 125, 250, 500, 1k, 2k, 4k, 8k, 16 kHz; clamped to ±24) | `ack`, or `error` `bad_request` for the wrong count | implemented |
| `set_next` | `path` or `null` | `ack` / `error` (same codes as `load`; `bad_request` if nothing is loaded) | implemented |

Unimplemented commands reply `error` with code `not_implemented`.

Playback semantics:

- `load` stops whatever was playing and leaves the new track stopped at 0; send `play` to start it. A failed `load` leaves nothing loaded.
- `play`, `seek` with no track loaded: `error` `bad_request`.
- `stop` rewinds to the start and keeps the track loaded, so `play` starts it again. The same happens when a track reaches its end, after `ended`.
- `seek` past the end is clamped; if playing, the track ends.
- `set_device` while a track is loaded reopens the output and carries on from the same position. If the chosen device later disappears, the engine falls back to the system default (logged on stderr).
- Volume is applied by the engine as `volume^3`.
- ReplayGain: the engine reads the loudness tags a file carries and scales the audio by them, before the equaliser: `REPLAYGAIN_TRACK_GAIN`/`_PEAK`/`_ALBUM_GAIN`/`_ALBUM_PEAK` (Vorbis comments in FLAC and Ogg, ID3v2 `TXXX` in MP3, iTunes free-form atoms in M4A), and `R128_TRACK_GAIN`/`R128_ALBUM_GAIN` in Opus (Q7.8 dB against -23 LUFS, converted to the ReplayGain reference by adding 5 dB; `REPLAYGAIN_*` wins when a file has both). Rules:
  - `track` follows the track tags and falls back to the album ones; `album` the other way round. A file without either plays unchanged, the preamp included. `preamp_db` is added to a tagged gain.
  - If the file states its peak and the gain would take it past full scale, the gain is cut so that the peak reaches exactly full scale. Cuts are never limited. Without a stated peak, the gain is applied as tagged.
  - Whatever happens, output that would exceed full scale is clamped to it when a boost is in play (ReplayGain above 1, or the equaliser). This is a hard clamp, not a limiter: a sound at the edge can distort. Flat, unboosted audio is never touched.
  - Each track of a gapless pair gets its own gain; the change is a step at the join. A `set_replaygain` while a track plays glides over about 10 ms.
  - The engine logs `replaygain +/-X dB on PATH` to stderr when it starts a track at a gain other than 0. It does not measure loudness: for files without tags the loudness scan is a separate command.
- Equaliser: ten peaking filters in series (Q 1.4, the RBJ cookbook coefficients that the Web Audio spec uses), so a preset sounds the same here as in the app's Web Audio path. It runs after the converter and before volume, at the device's rate. Gains glide to a new value over about 10 ms (no click), and all zeros is an exact bypass, bit for bit. The gains belong to the engine, not to a track: they persist across `load`, `set_next` joins and `set_device`. A change reaches the sound after the audio already buffered, up to about 500 ms. A band at or above half the device's sample rate is left flat.
- Gapless: `set_next` queues one track behind the loaded one. The engine opens it at once, so errors come back on the `set_next` itself, and decodes about two seconds ahead. When the loaded track has been played out, the same output stream carries on with the queued one (no flush, no reopen): `track_changed` is sent when the device reaches the join, not when it is decoded, `position` then counts from the start of the new track with its `duration_ms`, and `ended` is sent only after the last track. The app should queue the next one when it sees `track_changed`. Rules:
  - The queued file may have any format: it is converted (channels, sample rate) to the format the output is already running, so a change between tracks needs no reopen. In shared mode that means a 44.1 kHz track after a 96 kHz one is resampled to 96 kHz.
  - A `set_next` that arrives while the loaded track is still audible still joins with no gap, even when the whole track is already buffered. One that arrives after it has been played out is too late: `ended` has already been sent and the app must `load`.
  - `load` clears the queue. `seek`, `stop`, `pause` and `set_device` keep it (a seek or device change restarts its pre-decoding). `set_next` with `null` clears it. A failed `set_next` leaves the existing queue as it was.
  - If the queued track fails to decode while pre-decoding, it is dropped and the loaded track ends with `ended`.
- Output formats: the engine opens the device with the file's rate and channel count when it can. Otherwise it opens the closest format on offer (keeping the rate if possible, then stereo) and converts: mono is duplicated to both sides, surround is downmixed to stereo (LFE dropped, no clipping), and a different sample rate is resampled. `position_ms` and `duration_ms` always describe the file, not the device. `load` fails with `device_failed` only when the device offers no usable format.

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
| `devices` | `devices: [{id, name, is_default}]` | reply to `list_devices` |

## Error codes

`bad_request`, `protocol_mismatch`, `not_implemented`, `file_not_found`,
`unsupported_format`, `decode_failed`, `device_failed`.

## Compatibility

Additive changes (new optional field, new command, new event) keep the version.
The app must ignore unknown events. Anything else bumps `PROTOCOL_VERSION`.
