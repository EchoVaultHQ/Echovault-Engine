# Third-party licences

Record every runtime dependency added to the engine here, with its licence,
**before** merging the change that adds it. GPL/LGPL code needs a decision
first (see `docs/PLAN.md`, "Licence rules").

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| serde, serde_json | 1.x | MIT OR Apache-2.0 | Protocol (de)serialisation |
| rtrb | 0.4 | MIT OR Apache-2.0 | Lock-free ring buffer between player and output |
| symphonia | 0.6 | MPL-2.0 | Demux + decode: FLAC, WAV, AIFF, MP3, AAC and ALAC (M4A), Ogg Vorbis. Unmodified, used as a library |
| rubato, audioadapter, audioadapter-buffers | 1.0 / 2.0 | MIT | Sample rate conversion (FFT resampler) |
| symphonia-adapter-libopus | 0.3 | MIT OR Apache-2.0 | Opus decoding inside symphonia (symphonia has none of its own) |
| wavpack, wavpack-sys (bundled libwavpack 5.6) | 0.4 | BSD-3-Clause | WavPack decoding (`.wv`). The C library is compiled from source with `cmake`; bindings are generated with `bindgen`, which needs libclang at build time |
| ebur128 | 0.1 | MIT | EBU R128 / ITU-R BS.1770 loudness measurement (a Rust port of libebur128) |
| opusic-sys (bundled libopus 1.x) | 0.7 | BSD-3-Clause | The libopus decoder, compiled from source into the binary with `cmake`. Not linked from the system |
| cpal | 0.18 | Apache-2.0 | Shared-mode device output (and its platform bindings: `windows`, `coreaudio-rs`, `alsa`) |
| alsa | 0.11 | MIT OR Apache-2.0 | ALSA `hw:` exclusive output on Linux (already pulled in by cpal; now also used directly) |
| objc2-core-audio, objc2-core-audio-types, objc2-core-foundation | 0.3 | MIT OR Apache-2.0 OR Zlib | CoreAudio hog mode and physical formats for exclusive output on macOS (already pulled in by cpal; now also used directly) |
| wasapi | 0.28 | MIT | WASAPI exclusive-mode output on Windows (Windows builds only; its `windows` bindings are MIT OR Apache-2.0) |
| md-5 | 0.10 | MIT OR Apache-2.0 | The FLAC integrity check (`analyze`) |
| walkdir | 2 | Unlicense OR MIT | Folder walking for `library_scan` |
| sha2 | 0.11 | MIT OR Apache-2.0 | Content hashes for `library_scan` |
