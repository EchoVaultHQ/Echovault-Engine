//! ALSA `hw:` direct output (Linux): the card to the engine alone, at the
//! file's own rate and sample format, with no plugin in between.
//!
//! Only `hw:` PCMs qualify (see [`alsa_hw_name`]). PipeWire, PulseAudio and
//! `default` stay shared mode through cpal. A `hw:` device that a sound server
//! already holds reports busy, which the player turns into a shared-mode
//! fallback with the reason.
//!
//! One thread per stream: it opens the PCM, negotiates, and then loops on a
//! blocking `writei`, which paces it to the hardware. The loop allocates
//! nothing; its buffers are made before it starts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};

use crate::negotiate::{alsa_hw_name, choose_exclusive, ExclusiveFormat};
use crate::pack::{PackFormat, Packer};
use crate::{
    new_stream, DeviceCapabilities, OpenRequest, OutputCallback, OutputMode, OutputStream,
    SinkError, StreamDetail, StreamFormat,
};

const RING_BUFFER: Duration = Duration::from_millis(500);
const PROBE_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];
/// One period is about this long; the device buffer is four of them.
const PERIOD_US: u32 = 10_000;
const PERIODS: u32 = 4;

/// How each depth can be carried, in order of preference. Hardware varies:
/// many USB DACs take S24_3LE, HDA codecs often only S32_LE or S24_LE.
fn layouts(bits: u16) -> &'static [(Format, PackFormat)] {
    match bits {
        16 => &[(Format::S16LE, PackFormat::I16)],
        24 => &[
            (Format::S243LE, PackFormat::I24Packed),
            (Format::S24LE, PackFormat::I24Low32),
            (Format::S32LE, PackFormat::I24In32),
        ],
        _ => &[(Format::S32LE, PackFormat::I32)],
    }
}

struct Offer {
    format: ExclusiveFormat,
    alsa: Format,
    pack: PackFormat,
}

/// Whether `pcm` takes exactly this rate, channel count and sample format.
fn accepts(pcm: &PCM, rate: u32, channels: u16, format: Format) -> bool {
    let Ok(hw) = HwParams::any(pcm) else {
        return false;
    };
    let _ = hw.set_rate_resample(false);
    hw.set_access(Access::RWInterleaved).is_ok()
        && hw.set_rate(rate, ValueOr::Nearest).is_ok()
        && hw.get_rate().is_ok_and(|r| r == rate)
        && hw.set_channels(u32::from(channels)).is_ok()
        && hw.set_format(format).is_ok()
}

fn probe(pcm: &PCM, rates: &[u32], channels: &[u16]) -> Vec<Offer> {
    let mut offers = Vec::new();
    for &rate in rates {
        for &ch in channels {
            for bits in [16u16, 24, 32] {
                for &(alsa, pack) in layouts(bits) {
                    if accepts(pcm, rate, ch, alsa) {
                        offers.push(Offer {
                            format: ExclusiveFormat {
                                sample_rate: rate,
                                channels: ch,
                                bits,
                            },
                            alsa,
                            pack,
                        });
                        break;
                    }
                }
            }
        }
    }
    offers
}

fn open_pcm(name: &str) -> Result<PCM, SinkError> {
    PCM::new(name, Direction::Playback, false).map_err(|e| match e.errno() {
        libc_errno::EBUSY => {
            SinkError::ExclusiveUnavailable("the device is in use by another program".into())
        }
        libc_errno::ENOENT | libc_errno::ENODEV => SinkError::DeviceNotFound(name.to_string()),
        _ => SinkError::ExclusiveUnavailable(format!("could not open {name}: {e}")),
    })
}

/// errno values (Linux), named so the match above reads.
mod libc_errno {
    pub const ENOENT: i32 = 2;
    pub const EBUSY: i32 = 16;
    pub const ENODEV: i32 = 19;
    pub const EPIPE: i32 = 32;
    pub const ESTRPIPE: i32 = 86;
}

/// What the `hw:` devices in `device_ids` accept, keyed by those ids. A device
/// that is busy or cannot be opened is simply left out.
pub fn capabilities(device_ids: Vec<String>) -> Vec<(String, DeviceCapabilities)> {
    let mut out = Vec::new();
    for id in device_ids {
        let Some(name) = alsa_hw_name(&id) else {
            continue;
        };
        // Non-blocking, so a busy card answers at once.
        let Ok(pcm) = PCM::new(name, Direction::Playback, true) else {
            continue;
        };
        let offers = probe(&pcm, &PROBE_RATES, &[2]);
        let mut caps = DeviceCapabilities {
            exclusive: !offers.is_empty(),
            max_channels: if offers.is_empty() { 0 } else { 2 },
            ..DeviceCapabilities::default()
        };
        for o in &offers {
            caps.sample_rates.push(o.format.sample_rate);
            caps.bit_depths.push(o.format.bits);
        }
        caps.sample_rates.sort_unstable();
        caps.sample_rates.dedup();
        caps.bit_depths.sort_unstable();
        caps.bit_depths.dedup();
        out.push((id, caps));
    }
    out
}

struct Opened {
    format: StreamFormat,
    bits: u16,
    device_name: String,
    buffer: Duration,
}

struct Guard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Running {
    pcm: PCM,
    pack: PackFormat,
    channels: usize,
    period_frames: usize,
    periods: usize,
}

pub fn open(request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
    let Some(device) = request.device else {
        return Err(SinkError::ExclusiveUnavailable(
            "exclusive mode on Linux needs a hw: device chosen explicitly".into(),
        ));
    };
    let Some(name) = alsa_hw_name(device).map(str::to_string) else {
        return Err(SinkError::ExclusiveUnavailable(
            "only hw: devices can be opened exclusively; this one goes through a sound server or plugin".into(),
        ));
    };
    let wanted = request.format;
    let wanted_bits = request.bit_depth;

    let (ready_tx, ready_rx) = mpsc::channel::<Result<Opened, SinkError>>();
    let (callback_tx, callback_rx) = mpsc::channel::<(OutputCallback, bool)>();
    let stop = Arc::new(AtomicBool::new(false));

    let thread = {
        let stop = stop.clone();
        thread::Builder::new()
            .name("alsa-exclusive".into())
            .spawn(move || match start(&name, wanted, wanted_bits) {
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
                Ok((opened, running)) => {
                    let _ = ready_tx.send(Ok(opened));
                    if let Ok((callback, dither)) = callback_rx.recv() {
                        running.run(callback, dither, &stop);
                    }
                }
            })
            .map_err(|e| SinkError::Backend(e.to_string()))?
    };
    let guard = Guard {
        stop,
        thread: Some(thread),
    };

    let opened = match ready_rx.recv() {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(SinkError::Backend("the output thread died".into())),
    };
    let (mut stream, callback) = new_stream(opened.format, RING_BUFFER);
    let dither = opened.bits < wanted_bits.unwrap_or(24);
    callback_tx
        .send((callback, dither))
        .map_err(|_| SinkError::Backend("the output thread died".into()))?;
    stream.set_device_latency(opened.buffer);
    stream.set_detail(StreamDetail {
        device: Some(device.to_string()),
        device_name: opened.device_name,
        mode: OutputMode::Exclusive,
        bit_depth: opened.bits,
        float: false,
        fallback_reason: None,
    });
    stream.keep_alive(Box::new(guard));
    Ok(stream)
}

fn start(
    name: &str,
    wanted: StreamFormat,
    wanted_bits: Option<u16>,
) -> Result<(Opened, Running), SinkError> {
    let backend = |e: alsa::Error| SinkError::Backend(e.to_string());
    let pcm = open_pcm(name)?;

    let mut rates = PROBE_RATES.to_vec();
    if !rates.contains(&wanted.sample_rate) {
        rates.push(wanted.sample_rate);
    }
    let mut channels = vec![wanted.channels];
    if wanted.channels != 2 {
        channels.push(2);
    }
    let offers = probe(&pcm, &rates, &channels);
    let table: Vec<ExclusiveFormat> = offers.iter().map(|o| o.format).collect();
    let chosen = choose_exclusive(wanted, wanted_bits, &table).ok_or_else(|| {
        SinkError::ExclusiveUnavailable("the device accepts none of the formats tried".into())
    })?;
    let offer = offers
        .into_iter()
        .find(|o| o.format == chosen)
        .ok_or_else(|| SinkError::Backend("chosen format vanished".into()))?;

    // The real configuration, on the same open PCM.
    let (period_frames, periods) = {
        let hw = HwParams::any(&pcm).map_err(backend)?;
        let _ = hw.set_rate_resample(false);
        hw.set_access(Access::RWInterleaved).map_err(backend)?;
        hw.set_format(offer.alsa).map_err(backend)?;
        hw.set_channels(u32::from(chosen.channels))
            .map_err(backend)?;
        hw.set_rate(chosen.sample_rate, ValueOr::Nearest)
            .map_err(backend)?;
        if hw.get_rate().map_err(backend)? != chosen.sample_rate {
            return Err(SinkError::ExclusiveUnavailable(
                "the device would not run the file's own rate".into(),
            ));
        }
        hw.set_period_time_near(PERIOD_US, ValueOr::Nearest)
            .map_err(backend)?;
        hw.set_periods_near(PERIODS, ValueOr::Nearest)
            .map_err(backend)?;
        pcm.hw_params(&hw).map_err(backend)?;
        (
            hw.get_period_size().map_err(backend)? as usize,
            hw.get_periods().map_err(backend)? as usize,
        )
    };

    let device_name = pcm
        .info()
        .ok()
        .and_then(|i| i.get_name().ok().map(str::to_string))
        .unwrap_or_else(|| name.to_string());
    let format = StreamFormat {
        sample_rate: chosen.sample_rate,
        channels: chosen.channels,
    };
    let opened = Opened {
        format,
        bits: chosen.bits,
        device_name,
        buffer: Duration::from_secs_f64(
            (period_frames * periods) as f64 / f64::from(chosen.sample_rate),
        ),
    };
    Ok((
        opened,
        Running {
            pcm,
            pack: offer.pack,
            channels: chosen.channels as usize,
            period_frames,
            periods,
        },
    ))
}

impl Running {
    fn run(self, mut callback: OutputCallback, dither: bool, stop: &AtomicBool) {
        let failed = callback.failure_flag();
        let io = self.pcm.io_bytes();
        let mut packer = Packer::new(self.pack, dither);
        let samples_per_period = self.period_frames * self.channels;
        let mut samples = vec![0.0f32; samples_per_period];
        let mut bytes = vec![0u8; samples_per_period * self.pack.container_bytes()];

        // Prime all but one period with silence so the device does not run dry
        // between the first write and the loop catching up.
        let silence = vec![0u8; bytes.len()];
        for _ in 0..self.periods.saturating_sub(1) {
            if write_all(&self.pcm, &io, &silence, self.channels, self.pack).is_err() {
                eprintln!("engine :: ALSA output: first write failed");
                failed.set();
                return;
            }
        }

        while !stop.load(Ordering::Relaxed) {
            let _ = callback.fill(&mut samples);
            packer.pack(&samples, &mut bytes);
            if let Err(e) = write_all(&self.pcm, &io, &bytes, self.channels, self.pack) {
                eprintln!("engine :: ALSA output stopped: {e}");
                failed.set();
                break;
            }
        }
        let _ = self.pcm.drop();
    }
}

/// Write one period, recovering from an underrun or a suspend. Any other
/// error (the card is gone) is returned.
fn write_all(
    pcm: &PCM,
    io: &alsa::pcm::IO<'_, u8>,
    bytes: &[u8],
    channels: usize,
    pack: PackFormat,
) -> Result<(), alsa::Error> {
    let frame_bytes = channels * pack.container_bytes();
    let mut done = 0;
    while done < bytes.len() {
        match io.writei(&bytes[done..]) {
            Ok(frames) => done += frames * frame_bytes,
            Err(e) => match e.errno() {
                libc_errno::EPIPE | libc_errno::ESTRPIPE => pcm.try_recover(e, true)?,
                _ => return Err(e),
            },
        }
    }
    Ok(())
}
