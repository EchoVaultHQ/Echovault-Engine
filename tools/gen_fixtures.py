"""Regenerate the test fixtures in crates/engine-core/tests/fixtures.

The fixtures are committed; CI never runs this. It exists so they can be
reproduced or extended. Needs:  pip install numpy soundfile av

Every file is a 0.5 s sine (440 Hz, amplitude 0.5). The stereo file carries
440 Hz on the left and 880 Hz on the right so channel order can be checked.
"""
import pathlib
import sys

import numpy as np
import soundfile as sf

OUT = pathlib.Path(__file__).resolve().parent.parent / "crates/engine-core/tests/fixtures"
SECONDS = 0.5


def sine(rate, freqs):
    t = np.arange(int(rate * SECONDS)) / rate
    cols = [0.5 * np.sin(2 * np.pi * f * t) for f in freqs]
    return np.stack(cols, axis=1) if len(cols) > 1 else np.array(cols[0])


def write_sf(name, rate, freqs, fmt, subtype):
    sf.write(OUT / name, sine(rate, freqs), rate, format=fmt, subtype=subtype)


def write_aac(name, rate, freqs):
    import av

    data = sine(rate, freqs)
    pcm = (data * 32767).astype(np.int16).reshape(1, -1)
    with av.open(str(OUT / name), "w", format="ipod") as container:
        stream = container.add_stream("aac", rate=rate)
        stream.layout = "mono"
        frame = av.AudioFrame.from_ndarray(pcm, format="s16", layout="mono")
        frame.sample_rate = rate
        for packet in stream.encode(frame):
            container.mux(packet)
        for packet in stream.encode(None):
            container.mux(packet)


def write_opus(name, freqs):
    import av

    rate = 48000
    data = sine(rate, freqs)
    layout = "stereo" if len(freqs) > 1 else "mono"
    arr = data.T if len(freqs) > 1 else data.reshape(1, -1)
    # packed s16 wants interleaved samples in one row
    pcm = (arr * 32767).astype(np.int16)
    if len(freqs) > 1:
        pcm = pcm.T.reshape(1, -1)
    with av.open(str(OUT / name), "w", format="ogg") as container:
        stream = container.add_stream("libopus", rate=rate)
        stream.layout = layout
        frame = av.AudioFrame.from_ndarray(pcm, format="s16", layout=layout)
        frame.sample_rate = rate
        for packet in stream.encode(frame):
            container.mux(packet)
        for packet in stream.encode(None):
            container.mux(packet)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    write_sf("sine_16_44100.flac", 44100, [440], "FLAC", "PCM_16")
    write_sf("sine_24_48000.flac", 48000, [440], "FLAC", "PCM_24")
    write_sf("sine_24_96000.flac", 96000, [440], "FLAC", "PCM_24")
    write_sf("stereo_16_44100.flac", 44100, [440, 880], "FLAC", "PCM_16")
    write_sf("sine_16_44100.wav", 44100, [440], "WAV", "PCM_16")
    write_sf("sine_24_48000.wav", 48000, [440], "WAV", "PCM_24")
    write_sf("sine_44100.ogg", 44100, [440], "OGG", "VORBIS")
    write_sf("sine_44100.mp3", 44100, [440], "MP3", "MPEG_LAYER_III")
    write_aac("sine_44100.m4a", 44100, [440])
    write_opus("sine_48000.opus", [440])
    write_opus("stereo_48000.opus", [440, 880])


if __name__ == "__main__":
    sys.exit(main())
