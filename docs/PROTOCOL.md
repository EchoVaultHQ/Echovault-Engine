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
| `list_devices` | | `devices` | stub (empty list) |
| `load` | `path` | `ack`, then `track_changed` | phase 1 |
| `play` / `pause` / `stop` | | `ack` | phase 1 |
| `seek` | `position_ms` | `ack` | phase 1 |
| `set_volume` | `volume` (0.0 to 1.0, linear; engine applies the taper) | `ack` | phase 1 |
| `set_next` | `path` or `null` | `ack` | phase 2 |

Unimplemented commands reply `error` with code `not_implemented`.

## Events

| `event` | Fields | When |
| --- | --- | --- |
| `ready` | `protocol_version`, `engine_version` | once, at startup |
| `pong` | | reply to `ping` |
| `ack` | `id` | command accepted |
| `error` | `id`, `code`, `message` | command failed, or a malformed line (`id` null) |
| `position` | `position_ms`, `duration_ms` | about every 100 ms while playing |
| `track_changed` | `path` | a new track started being heard (gapless hand-off included) |
| `ended` | | the queue ran out |
| `devices` | `devices: [{id, name, is_default}]` | reply to `list_devices` |

## Error codes

`bad_request`, `protocol_mismatch`, `not_implemented`, `file_not_found`,
`unsupported_format`, `decode_failed`, `device_failed`.

## Compatibility

Additive changes (new optional field, new command, new event) keep the version.
The app must ignore unknown events. Anything else bumps `PROTOCOL_VERSION`.
