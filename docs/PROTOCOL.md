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
| `set_next` | `path` or `null` | `ack` | phase 2 |

Unimplemented commands reply `error` with code `not_implemented`.

Playback semantics:

- `load` stops whatever was playing and leaves the new track stopped at 0; send `play` to start it. A failed `load` leaves nothing loaded.
- `play`, `seek` with no track loaded: `error` `bad_request`.
- `stop` rewinds to the start and keeps the track loaded, so `play` starts it again. The same happens when a track reaches its end, after `ended`.
- `seek` past the end is clamped; if playing, the track ends.
- `set_device` while a track is loaded reopens the output and carries on from the same position. If the chosen device later disappears, the engine falls back to the system default (logged on stderr).
- Volume is applied by the engine as `volume^3`.
- Output formats: the engine opens the device with the file's rate and channel count when it can. Otherwise it opens the closest format on offer (keeping the rate if possible, then stereo) and converts: mono is duplicated to both sides, surround is downmixed to stereo (LFE dropped, no clipping), and a different sample rate is resampled. `position_ms` and `duration_ms` always describe the file, not the device. `load` fails with `device_failed` only when the device offers no usable format.

## Events

| `event` | Fields | When |
| --- | --- | --- |
| `ready` | `protocol_version`, `engine_version` | once, at startup |
| `pong` | | reply to `ping` |
| `ack` | `id` | command accepted |
| `error` | `id`, `code`, `message` | command failed, or a malformed line (`id` null) |
| `position` | `position_ms`, `duration_ms` (0 if unknown) | about every 100 ms while playing, and once after each `seek` |
| `track_changed` | `path` | a track was loaded (gapless hand-off will also send it, in phase 2) |
| `ended` | | the loaded track played to its end |
| `devices` | `devices: [{id, name, is_default}]` | reply to `list_devices` |

## Error codes

`bad_request`, `protocol_mismatch`, `not_implemented`, `file_not_found`,
`unsupported_format`, `decode_failed`, `device_failed`.

## Compatibility

Additive changes (new optional field, new command, new event) keep the version.
The app must ignore unknown events. Anything else bumps `PROTOCOL_VERSION`.
