"""Regenerate the test fixtures in crates/engine-core/tests/fixtures.

The fixtures are committed; CI never runs this. It exists so they can be
reproduced or extended. Needs:  pip install numpy soundfile av

Every file is a 0.5 s sine (440 Hz, amplitude 0.5). The stereo file carries
440 Hz on the left and 880 Hz on the right so channel order can be checked.
"""
import pathlib
import struct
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


def write_alac(name, rate, bits):
    """Apple Lossless in an M4A. 24-bit goes in as left-justified 32-bit."""
    import av

    data = sine(rate, [440])
    if bits == 16:
        pcm = (data * 32767).astype(np.int16).reshape(1, -1)
        fmt = "s16p"
    else:
        pcm = (data * 8388607).astype(np.int32).reshape(1, -1) << 8
        fmt = "s32p"
    with av.open(str(OUT / name), "w", format="ipod") as container:
        stream = container.add_stream("alac", rate=rate)
        stream.cctx.layout = "mono"
        stream.cctx.format = fmt
        if bits == 24:
            stream.cctx.bits_per_raw_sample = 24
        frame = av.AudioFrame.from_ndarray(pcm, format=fmt, layout="mono")
        frame.sample_rate = rate
        for packet in stream.encode(frame):
            container.mux(packet)
        for packet in stream.encode(None):
            container.mux(packet)


def tag_replaygain(src, dst, track_gain, track_peak, album_gain=None, album_peak=None):
    """Copy `src` to `dst` with ReplayGain tags written the way each format's
    taggers write them (needs `mutagen`). Opus takes R128_*_GAIN instead: an
    integer in Q7.8 dB relative to -23 LUFS, as RFC 7845 says."""
    import shutil

    import mutagen
    from mutagen.id3 import ID3, TXXX
    from mutagen.mp4 import MP4, MP4FreeForm

    shutil.copyfile(OUT / src, OUT / dst)
    path = str(OUT / dst)
    kind = pathlib.Path(dst).suffix
    fields = {"REPLAYGAIN_TRACK_GAIN": f"{track_gain:+.2f} dB", "REPLAYGAIN_TRACK_PEAK": f"{track_peak:.6f}"}
    if album_gain is not None:
        fields["REPLAYGAIN_ALBUM_GAIN"] = f"{album_gain:+.2f} dB"
        fields["REPLAYGAIN_ALBUM_PEAK"] = f"{album_peak:.6f}"
    if kind == ".mp3":
        tags = ID3()
        for k, v in fields.items():
            tags.add(TXXX(encoding=3, desc=k, text=[v]))
        tags.save(path)
    elif kind == ".m4a":
        f = MP4(path)
        for k, v in fields.items():
            f["----:com.apple.iTunes:" + k] = [MP4FreeForm(v.encode("utf-8"))]
        f.save()
    elif kind == ".opus":
        f = mutagen.File(path)
        f["R128_TRACK_GAIN"] = [str(round(track_gain * 256))]
        if album_gain is not None:
            f["R128_ALBUM_GAIN"] = [str(round(album_gain * 256))]
        f.save()
    elif kind == ".wv":
        from mutagen.wavpack import WavPack

        f = WavPack(path)
        f.add_tags()
        for k, v in fields.items():
            f[k] = v
        f.save()
    else:  # FLAC and Ogg Vorbis: Vorbis comments
        f = mutagen.File(path)
        for k, v in fields.items():
            f[k] = [v]
        f.save()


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


def _box(buf, off):
    size = struct.unpack(">I", buf[off:off + 4])[0]
    return size, buf[off + 4:off + 8]


def _find_child(buf, start, end, typ):
    off = start
    while off + 8 <= end:
        size, t = _box(buf, off)
        if t == typ:
            return off, size
        off += size
    raise KeyError(typ)


def patch_edit_list(src, dst, segment, media_time):
    """Copy `src` with its (single, version 0) edit list rewritten, the way
    ffmpeg writes it: skip `media_time` frames of priming, play `segment`."""
    data = bytearray(open(src, "rb").read())
    i = data.find(b"elst")
    assert i > 0 and data[i + 4] == 0, "expected a version 0 edit list"
    assert struct.unpack(">I", data[i + 8:i + 12])[0] == 1, "expected one edit"
    struct.pack_into(">Ii", data, i + 12, segment, media_time)
    open(dst, "wb").write(data)


def add_itunsmpb(src, dst, delay, padding, total):
    """Copy `src` with an iTunSMPB tag appended to moov/udta/meta/ilst. Needs
    moov last in the file and each of those boxes last in its parent, which is
    how PyAV's ipod muxer writes them, so no chunk offset moves."""
    data = bytearray(open(src, "rb").read())
    text = (
        f" 00000000 {delay:08X} {padding:08X} {total:016X}"
        " 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000"
    ).encode()

    def mk(typ, body):
        return struct.pack(">I", len(body) + 8) + typ + body

    item = mk(
        b"----",
        mk(b"mean", b"\0\0\0\0com.apple.iTunes")
        + mk(b"name", b"\0\0\0\0iTunSMPB")
        + mk(b"data", b"\0\0\0\x01\0\0\0\0" + text),
    )

    chain = []
    start, end = 0, len(data)
    for typ, skip in ((b"moov", 8), (b"udta", 8), (b"meta", 12), (b"ilst", 8)):
        off, size = _find_child(data, start, end, typ)
        assert off + size == end, f"{typ!r} must be the last box in its parent"
        chain.append((off, size))
        start, end = off + skip, off + size
    assert chain[0][0] + chain[0][1] == len(data), "moov must be last in the file"
    for off, size in chain:
        struct.pack_into(">I", data, off, size + len(item))
    data += item
    open(dst, "wb").write(data)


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
    # The AAC file above carries 1024 frames of priming and 478 of padding
    # around 22050 frames of tone. These two say so the two ways real files do.
    base = OUT / "sine_44100.m4a"
    patch_edit_list(base, OUT / "sine_44100_elst.m4a", 22050, 1024)
    add_itunsmpb(base, OUT / "sine_44100_smpb.m4a", 1024, 478, 22050)
    write_alac("sine_16_44100_alac.m4a", 44100, 16)
    write_alac("sine_24_48000_alac.m4a", 48000, 24)
    write_sf("sine_16_44100.aiff", 44100, [440], "AIFF", "PCM_16")
    write_sf("sine_24_48000.aiff", 48000, [440], "AIFF", "PCM_24")
    # ALAC has no encoder delay, so this only says "skip 1000 frames at the
    # start and play 20000": lossless, so the trimmed output must equal the
    # untrimmed one, sliced, bit for bit.
    add_itunsmpb(OUT / "sine_16_44100_alac.m4a", OUT / "sine_16_44100_alac_smpb.m4a", 1000, 2050, 20000)
    # ReplayGain tags. The 440 Hz fixtures peak at 0.5. "loud" asks for +12 dB
    # with a stated peak of 0.5, which would clip: the engine must stop at +6.02.
    tag_replaygain("sine_16_44100.flac", "sine_16_44100_rg.flac", -6.5, 0.5, -3.0, 0.8)
    tag_replaygain("sine_16_44100.flac", "sine_16_44100_rg_loud.flac", 12.0, 0.5)
    tag_replaygain("sine_44100.mp3", "sine_44100_rg.mp3", -6.5, 0.5, -3.0, 0.8)
    tag_replaygain("sine_44100.ogg", "sine_44100_rg.ogg", -6.5, 0.5, -3.0, 0.8)
    tag_replaygain("sine_44100.m4a", "sine_44100_rg.m4a", -6.5, 0.5, -3.0, 0.8)
    tag_replaygain("sine_48000.opus", "sine_48000_rg.opus", -6.0, 0.5, -3.0, 0.8)
    # WavPack files come from `cargo run -p echovault-core --example gen_wavpack`
    # (the writer there cannot tag); this adds the APEv2 ReplayGain tags.
    tag_replaygain("sine_16_44100.wv", "sine_16_44100_rg.wv", -6.5, 0.5, -3.0, 0.8)
    write_opus("sine_48000.opus", [440])
    write_opus("stereo_48000.opus", [440, 880])


if __name__ == "__main__":
    sys.exit(main())
