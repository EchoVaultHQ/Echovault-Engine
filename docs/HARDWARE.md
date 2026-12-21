# Hardware test matrix

What has been run on real hardware, and what has not. CI has no sound devices,
so every row here is a manual test. Fill a row in only from a real run: a
listening test with the engine in `exclusive` mode and `bit_perfect` on, then
check `output_info` (mode, rate, depth, `converting`, `bit_perfect`).

How to run: `python tools/manual_check.py --part d` (output checks), then play
a 96 kHz / 24-bit FLAC from the app or the engine and listen for pops, gaps and
wrong pitch. For rate switching, queue tracks at 44.1, 96 and 48 kHz.

Status: `pass`, `pass with notes`, `fail`, or `not run`.

## Windows (WASAPI exclusive)

| Device | Connection | Rates / depths tried | Exclusive | Bit-perfect | Rate switch | Status | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| HDMI outputs on the dev PC | HDMI | 48 kHz / 24-bit | yes | yes | not run | pass | `manual_check.py --part d`: 81 pass. Played to `ended`. |
| Realtek (default output) | Built-in | | no | no | | pass | Reports no exclusive support; falls back to shared with a `fallback_reason`. |
| USB DAC | USB | | | | | not run | |
| Bluetooth | Bluetooth | | shared only | no | | not run | |

## macOS (CoreAudio hog mode)

| Device | Connection | Rates / depths tried | Exclusive | Bit-perfect | Rate switch | Status | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| USB DAC | USB | | | | | not run | |
| Built-in output | Built-in | | | | | not run | |
| Bluetooth | Bluetooth | | shared only | no | | not run | |

## Linux (ALSA `hw:`)

PipeWire and PulseAudio stay in shared mode through cpal. Bit-perfect needs an
`hw:` device id.

| Device | Connection | Rates / depths tried | Exclusive | Bit-perfect | Rate switch | Status | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| USB DAC (`hw:`) | USB | | | | | not run | |
| Built-in output | Built-in | | | | | not run | |

## Known limits

- A DAC can still click when its stream starts at a new rate: only the old
  stream is faded out.
- Anything not in a row above has not been run.
