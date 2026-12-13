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

Building needs a Rust toolchain, `cmake` and a C compiler (libopus is compiled
from source). On Linux, also `libasound2-dev`.

```bash
cargo build
printf '{"id":1,"cmd":"hello","protocol_version":1}\n{"cmd":"shutdown"}\n' | cargo run -q -p echovault-engine
```

```
{"event":"ready","protocol_version":1,"engine_version":"0.0.1"}
{"event":"ack","id":1}
{"event":"ack","id":null}
```

## Layout

| Path | Purpose |
| --- | --- |
| `crates/engine-protocol` | Wire types shared with the app |
| `crates/engine-core` | Command handling, player, decode, DSP |
| `crates/engine-cli` | The `echovault-engine` binary |
| `docs/PLAN.md` | Phased implementation plan |
| `docs/PROTOCOL.md` | The stdin/stdout protocol |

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
