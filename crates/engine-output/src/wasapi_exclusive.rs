//! WASAPI exclusive mode (Windows), event driven.
//!
//! cpal's WASAPI backend is shared mode only, so this opens the endpoint
//! itself. Exclusive mode takes the device away from the system mixer and lets
//! the engine pick the format: the file's own rate and bit depth, with nothing
//! resampled or mixed in between.
//!
//! One thread per stream does all the COM work (the `wasapi` types are not
//! `Send`): it probes the device, opens it, then loops on the device's event,
//! pulling `f32` from the ring buffer and packing it to integers. That loop is
//! the real-time side, so it allocates nothing and takes no locks. Everything
//! it needs is preallocated before the stream starts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wasapi::{
    initialize_mta, AudioClient, Direction, Handle, SampleType, StreamMode, WasapiError, WaveFormat,
};

use crate::negotiate::{choose_exclusive, ExclusiveFormat};
use crate::pack::{PackFormat, Packer};
use crate::{
    new_stream, DeviceCapabilities, OpenRequest, OutputCallback, OutputMode, OutputStream,
    SinkError, StreamDetail, StreamFormat,
};

/// Audio queued between the player thread and the device loop.
const RING_BUFFER: Duration = Duration::from_millis(500);

/// Rates worth asking a device about. Anything else a DAC supports is exotic.
const PROBE_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];
/// 200 ms waits with no device event before the stream is declared dead.
const STALL_WAITS: u32 = 15;
const PROBE_DEPTHS: [u16; 3] = [16, 24, 32];

// HRESULTs from audioclient.h that mean something to the user.
const E_DEVICE_IN_USE: u32 = 0x8889_000A;
const E_EXCLUSIVE_NOT_ALLOWED: u32 = 0x8889_000E;
const E_UNSUPPORTED_FORMAT: u32 = 0x8889_0008;
const E_BUFFER_NOT_ALIGNED: u32 = 0x8889_0019;

/// What a cpal id looks like on Windows: `wasapi:` and the endpoint id.
pub fn endpoint_of(device_id: &str) -> &str {
    device_id.strip_prefix("wasapi:").unwrap_or(device_id)
}

/// One format the device accepts, with the exact `WAVEFORMATEXTENSIBLE` that
/// it accepted (channel mask included) and how to pack samples for it.
struct Offer {
    format: ExclusiveFormat,
    wave: WaveFormat,
    pack: PackFormat,
}

fn windows_code(err: &WasapiError) -> Option<u32> {
    match err {
        WasapiError::Windows(e) => Some(e.code().0 as u32),
        _ => None,
    }
}

/// Ask the device which of `rates` x `channels` x depths it takes exclusively.
fn probe(client: &AudioClient, rates: &[u32], channels: &[u16]) -> Vec<Offer> {
    let mut offers = Vec::new();
    for &rate in rates {
        for &ch in channels {
            for &bits in &PROBE_DEPTHS {
                // 24-bit is tried in a 3-byte container first (what the bits
                // are), then left-justified in 4 bytes (what many drivers want).
                let layouts: &[(usize, usize, PackFormat)] = match bits {
                    16 => &[(16, 16, PackFormat::I16)],
                    24 => &[
                        (24, 24, PackFormat::I24Packed),
                        (32, 24, PackFormat::I24In32),
                    ],
                    _ => &[(32, 32, PackFormat::I32)],
                };
                for &(store, valid, pack) in layouts {
                    let want = WaveFormat::new(
                        store,
                        valid,
                        SampleType::Int,
                        rate as usize,
                        ch as usize,
                        None,
                    );
                    if let Ok(wave) = client.is_supported_exclusive_with_quirks(&want) {
                        offers.push(Offer {
                            format: ExclusiveFormat {
                                sample_rate: rate,
                                channels: ch,
                                bits,
                            },
                            wave,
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

fn device_for(endpoint: Option<&str>) -> Result<wasapi::Device, SinkError> {
    let enumerator =
        wasapi::DeviceEnumerator::new().map_err(|e| SinkError::Backend(e.to_string()))?;
    match endpoint {
        Some(id) => enumerator
            .get_device(id)
            .map_err(|_| SinkError::DeviceNotFound(id.to_string())),
        None => enumerator
            .get_default_device(Direction::Render)
            .map_err(|e| SinkError::Backend(format!("no default output device: {e}"))),
    }
}

/// What the render devices accept exclusively, keyed by the id cpal uses
/// (`wasapi:` + endpoint id). Runs on its own short-lived thread so the COM
/// apartment it sets up cannot clash with the caller's.
pub fn capabilities(endpoints: Vec<String>) -> Vec<(String, DeviceCapabilities)> {
    let work = move || {
        let _ = initialize_mta();
        let mut out = Vec::new();
        for endpoint in endpoints {
            let Ok(device) = device_for(Some(&endpoint)) else {
                continue;
            };
            let Ok(client) = device.get_iaudioclient() else {
                continue;
            };
            let offers = probe(&client, &PROBE_RATES, &[2]);
            let mut caps = DeviceCapabilities {
                exclusive: !offers.is_empty(),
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
            caps.max_channels = if offers.is_empty() { 0 } else { 2 };
            out.push((endpoint, caps));
        }
        out
    };
    thread::Builder::new()
        .name("wasapi-probe".into())
        .spawn(work)
        .ok()
        .and_then(|t| t.join().ok())
        .unwrap_or_default()
}

/// What the device thread reports once the device is open.
struct Opened {
    format: StreamFormat,
    bits: u16,
    float: bool,
    device_id: String,
    device_name: String,
    /// The device buffer, as time.
    buffer: Duration,
}

/// Stops the device thread when the stream is dropped, and waits for it so
/// the device is released before the next open.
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

/// Open `request.device` exclusively. Errors that mean "exclusive is not
/// possible here" are [`SinkError::ExclusiveUnavailable`] so the player can
/// fall back to shared mode.
pub fn open(request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
    let endpoint = request.device.map(|d| endpoint_of(d).to_string());
    let wanted = request.format;
    let wanted_bits = request.bit_depth;

    let (ready_tx, ready_rx) = mpsc::channel::<Result<Opened, SinkError>>();
    let (callback_tx, callback_rx) = mpsc::channel::<(OutputCallback, bool)>();
    let stop = Arc::new(AtomicBool::new(false));

    let thread = {
        let stop = stop.clone();
        thread::Builder::new()
            .name("wasapi-exclusive".into())
            .spawn(move || {
                let _ = initialize_mta();
                match start(endpoint.as_deref(), wanted, wanted_bits) {
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                    Ok((opened, running)) => {
                        let _ = ready_tx.send(Ok(opened));
                        // The ring buffer is built by the caller once it knows
                        // the format; wait for its pull side.
                        if let Ok((callback, dither)) = callback_rx.recv() {
                            running.run(callback, dither, &stop);
                        }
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
    // Dither only when the device has fewer bits than the file (24 assumed
    // when unknown, as a lossy file decodes to more than 16).
    let dither = opened.bits < wanted_bits.unwrap_or(24);
    callback_tx
        .send((callback, dither))
        .map_err(|_| SinkError::Backend("the output thread died".into()))?;
    stream.set_device_latency(opened.buffer);
    stream.set_detail(StreamDetail {
        device: Some(format!("wasapi:{}", opened.device_id)),
        device_name: opened.device_name,
        mode: OutputMode::Exclusive,
        bit_depth: opened.bits,
        float: opened.float,
        fallback_reason: None,
    });
    stream.keep_alive(Box::new(guard));
    Ok(stream)
}

/// An initialised, not yet started, exclusive client.
struct Running {
    client: AudioClient,
    render: wasapi::AudioRenderClient,
    event: Handle,
    pack: PackFormat,
    channels: usize,
    buffer_frames: usize,
}

fn start(
    endpoint: Option<&str>,
    wanted: StreamFormat,
    wanted_bits: Option<u16>,
) -> Result<(Opened, Running), SinkError> {
    let device = device_for(endpoint)?;
    let device_id = device.get_id().unwrap_or_default();
    let device_name = device.get_friendlyname().unwrap_or_default();
    let probe_client = device
        .get_iaudioclient()
        .map_err(|e| SinkError::Backend(e.to_string()))?;

    // The file's rate and every standard one; the file's channels and stereo.
    let mut rates = PROBE_RATES.to_vec();
    if !rates.contains(&wanted.sample_rate) {
        rates.push(wanted.sample_rate);
    }
    let mut channels = vec![wanted.channels];
    if wanted.channels != 2 {
        channels.push(2);
    }
    let offers = probe(&probe_client, &rates, &channels);
    drop(probe_client);

    let table: Vec<ExclusiveFormat> = offers.iter().map(|o| o.format).collect();
    let chosen = choose_exclusive(wanted, wanted_bits, &table).ok_or_else(|| {
        SinkError::ExclusiveUnavailable("the device accepts none of the formats tried".into())
    })?;
    let offer = offers
        .into_iter()
        .find(|o| o.format == chosen)
        .ok_or_else(|| SinkError::Backend("chosen format vanished".into()))?;

    // A fresh client for the real stream; the probe one has seen formats refused.
    let mut client = init_client(&device, &offer.wave)?;
    let event = client
        .set_get_eventhandle()
        .map_err(|e| SinkError::Backend(e.to_string()))?;
    let render = client
        .get_audiorenderclient()
        .map_err(|e| SinkError::Backend(e.to_string()))?;
    let buffer_frames = client
        .get_buffer_size()
        .map_err(|e| SinkError::Backend(e.to_string()))? as usize;

    let format = StreamFormat {
        sample_rate: chosen.sample_rate,
        channels: chosen.channels,
    };
    let opened = Opened {
        format,
        bits: chosen.bits,
        float: false,
        device_id,
        device_name,
        buffer: Duration::from_secs_f64(buffer_frames as f64 / f64::from(chosen.sample_rate)),
    };
    // `client` must stay alive as long as the stream runs.
    let _ = &mut client;
    Ok((
        opened,
        Running {
            client,
            render,
            event,
            pack: offer.pack,
            channels: chosen.channels as usize,
            buffer_frames,
        },
    ))
}

/// Initialise an exclusive, event-driven client, following the documented
/// recovery for an unaligned buffer. Maps what can go wrong to errors the
/// player can act on.
fn init_client(device: &wasapi::Device, wave: &WaveFormat) -> Result<AudioClient, SinkError> {
    let backend = |e: WasapiError| SinkError::Backend(e.to_string());
    let mut client = device.get_iaudioclient().map_err(backend)?;
    let (_default, min_period) = client.get_device_period().map_err(backend)?;
    // 1.5x the minimum, in whole 128-byte steps (Intel HDA's requirement).
    let period = client
        .calculate_aligned_period_near(3 * min_period / 2, Some(128), wave)
        .map_err(backend)?;
    let mode = StreamMode::EventsExclusive { period_hns: period };

    let mut result = client.initialize_client(wave, Direction::Render, mode, None);
    if let Err(e) = &result {
        if windows_code(e) == Some(E_BUFFER_NOT_ALIGNED) {
            // Ask the driver for the nearest aligned size and try once more.
            let frames = client.get_buffer_size().map_err(backend)?;
            let aligned = wasapi::calculate_period_100ns(
                i64::from(frames),
                i64::from(wave.get_samplespersec()),
            );
            client = device.get_iaudioclient().map_err(backend)?;
            result = client.initialize_client(
                wave,
                Direction::Render,
                StreamMode::EventsExclusive {
                    period_hns: aligned,
                },
                None,
            );
        }
    }
    match result {
        Ok(()) => Ok(client),
        Err(e) => Err(match windows_code(&e) {
            Some(E_DEVICE_IN_USE) => {
                SinkError::ExclusiveUnavailable("the device is in use by another program".into())
            }
            Some(E_EXCLUSIVE_NOT_ALLOWED) => SinkError::ExclusiveUnavailable(
                "exclusive mode is switched off for this device in Windows sound settings".into(),
            ),
            Some(E_UNSUPPORTED_FORMAT) => {
                SinkError::ExclusiveUnavailable("the device refused the format".into())
            }
            _ => SinkError::ExclusiveUnavailable(format!("could not open the device: {e}")),
        }),
    }
}

/// Ask the Multimedia Class Scheduler for "Pro Audio" scheduling on this
/// thread, so the device loop is not starved by ordinary work. Reverts when
/// dropped (also when the thread ends).
struct Mmcss(windows::Win32::Foundation::HANDLE);

impl Mmcss {
    fn pro_audio() -> Option<Mmcss> {
        use windows::core::w;
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        let mut task_index = 0u32;
        // SAFETY: `task_index` is a valid out pointer for the call, and the
        // task name is a static, NUL-terminated wide string.
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }
            .ok()
            .map(Mmcss)
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        use windows::Win32::System::Threading::AvRevertMmThreadCharacteristics;
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this
        // thread and is reverted once.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

impl Running {
    /// The device loop. Blocks until `stop` is set or the device fails.
    fn run(self, mut callback: OutputCallback, dither: bool, stop: &AtomicBool) {
        let Running {
            client,
            render,
            event,
            pack,
            channels,
            buffer_frames,
        } = self;
        let failed = callback.failure_flag();
        let _mmcss = Mmcss::pro_audio();
        if _mmcss.is_none() {
            eprintln!("engine :: could not get Pro Audio scheduling for the output thread");
        }
        let mut packer = Packer::new(pack, dither);
        // Everything the loop touches is allocated here, once.
        let mut samples = vec![0.0f32; buffer_frames * channels];
        let mut bytes = vec![0u8; buffer_frames * channels * pack.container_bytes()];

        // Start with a buffer of silence, as WASAPI requires a filled buffer.
        if let Err(e) = render.write_to_device(&bytes, None) {
            eprintln!("engine :: exclusive output: first write failed: {e}");
            failed.set();
            return;
        }
        if let Err(e) = client.start_stream() {
            eprintln!("engine :: exclusive output: start failed: {e}");
            failed.set();
            return;
        }

        // The device wakes us once per period, even while we write silence. A
        // few seconds without a wake-up means it is gone or hung.
        let mut silent_waits = 0u32;
        while !stop.load(Ordering::Relaxed) {
            if event.wait_for_event(200).is_err() {
                silent_waits += 1;
                if silent_waits >= STALL_WAITS {
                    eprintln!("engine :: exclusive output: the device stopped responding");
                    failed.set();
                    break;
                }
                continue;
            }
            silent_waits = 0;
            let frames = match client.get_available_space_in_frames() {
                Ok(f) => (f as usize).min(buffer_frames),
                Err(e) => {
                    eprintln!("engine :: exclusive output stopped: {e}");
                    failed.set();
                    break;
                }
            };
            if frames == 0 {
                continue;
            }
            let n = frames * channels;
            let _ = callback.fill(&mut samples[..n]);
            packer.pack(&samples[..n], &mut bytes[..n * pack.container_bytes()]);
            if let Err(e) = render.write_to_device(&bytes[..n * pack.container_bytes()], None) {
                eprintln!("engine :: exclusive output stopped: {e}");
                failed.set();
                break;
            }
        }
        let _ = client.stop_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_ids_lose_the_cpal_prefix() {
        assert_eq!(
            endpoint_of("wasapi:{0.0.0.00000000}.{abc}"),
            "{0.0.0.00000000}.{abc}"
        );
        assert_eq!(
            endpoint_of("{0.0.0.00000000}.{abc}"),
            "{0.0.0.00000000}.{abc}"
        );
    }
}
