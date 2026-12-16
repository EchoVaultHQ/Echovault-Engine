//! Shared-mode output through cpal (WASAPI, CoreAudio, ALSA/Pulse).
//!
//! The device callback only calls [`OutputCallback::fill`] and converts the
//! result into the device's sample format with a pre-allocated scratch buffer.

use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, StreamConfig};

use crate::negotiate::{choose, FormatRange};
use crate::{
    new_stream, AudioSink, DeviceDesc, OutputCallback, OutputStream, SinkError, StreamDetail,
    StreamFormat,
};

/// Samples converted per pass in the callback. Larger device buffers are
/// handled in several passes, so the callback never allocates.
const SCRATCH_SAMPLES: usize = 8192;
/// Audio queued between the player thread and the device.
const RING_BUFFER: Duration = Duration::from_millis(500);

pub struct CpalSink {
    host: cpal::Host,
}

impl CpalSink {
    pub fn new() -> Self {
        CpalSink {
            host: cpal::default_host(),
        }
    }

    fn find_device(&self, id: Option<&str>) -> Result<Device, SinkError> {
        match id {
            None => self
                .host
                .default_output_device()
                .ok_or_else(|| SinkError::Backend("no default output device".into())),
            Some(id) => {
                let parsed: cpal::DeviceId = id
                    .parse()
                    .map_err(|_| SinkError::DeviceNotFound(id.to_string()))?;
                self.host
                    .device_by_id(&parsed)
                    .ok_or_else(|| SinkError::DeviceNotFound(id.to_string()))
            }
        }
    }
}

impl Default for CpalSink {
    fn default() -> Self {
        Self::new()
    }
}

fn backend(err: cpal::Error) -> SinkError {
    SinkError::Backend(err.to_string())
}

/// Preference order when a device offers several sample formats for the
/// same rate and channel count. Float needs no conversion.
fn format_rank(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::I32 => Some(1),
        SampleFormat::I16 => Some(2),
        _ => None,
    }
}

/// Open the device with the closest format it offers to `wanted`: the file's
/// rate and channels if possible, otherwise whatever [`choose`] picks, and
/// the caller converts (see [`AudioSink::open`]).
fn pick_config(
    device: &Device,
    wanted: StreamFormat,
) -> Result<(StreamConfig, SampleFormat, StreamFormat), SinkError> {
    let mut offered: Vec<_> = device
        .supported_output_configs()
        .map_err(backend)?
        .filter_map(|r| format_rank(r.sample_format()).map(|rank| (rank, r)))
        .collect();
    // Best sample format first: `choose` takes the earliest of equal fits.
    offered.sort_by_key(|(rank, _)| *rank);

    let ranges: Vec<FormatRange> = offered
        .iter()
        .map(|(_, r)| FormatRange {
            channels: r.channels(),
            min_rate: r.min_sample_rate(),
            max_rate: r.max_sample_rate(),
        })
        .collect();
    let native = device.default_output_config().ok().map(|c| StreamFormat {
        sample_rate: c.sample_rate(),
        channels: c.channels(),
    });

    let (index, actual) = choose(wanted, native, &ranges).ok_or_else(|| {
        SinkError::UnsupportedFormat("device offers no float or 16/32-bit output".into())
    })?;
    let config = offered[index].1.with_sample_rate(actual.sample_rate);
    Ok((config.config(), config.sample_format(), actual))
}

fn build_stream<T>(
    device: &Device,
    config: StreamConfig,
    mut callback: OutputCallback,
) -> Result<cpal::Stream, SinkError>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let failed = callback.failure_flag();
    let mut scratch = vec![0.0f32; SCRATCH_SAMPLES - SCRATCH_SAMPLES % channels];
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                for chunk in data.chunks_mut(scratch.len()) {
                    let buf = &mut scratch[..chunk.len()];
                    let _ = callback.fill(buf);
                    for (dst, src) in chunk.iter_mut().zip(buf.iter()) {
                        *dst = T::from_sample(*src);
                    }
                }
            },
            move |err| {
                eprintln!("engine :: output stream error: {err}");
                // The device was unplugged or switched off: the stream is dead.
                if err.kind() == cpal::ErrorKind::DeviceNotAvailable {
                    failed.set();
                }
            },
            None,
        )
        .map_err(backend)
}

impl AudioSink for CpalSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        let default_id = self
            .host
            .default_output_device()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());
        let mut out = Vec::new();
        for device in self.host.output_devices().map_err(backend)? {
            let Ok(id) = device.id() else { continue };
            let id = id.to_string();
            let name = device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_else(|_| id.clone());
            out.push(DeviceDesc {
                is_default: default_id.as_deref() == Some(id.as_str()),
                id,
                name,
                capabilities: None,
            });
        }
        Ok(out)
    }

    fn open(
        &mut self,
        format: StreamFormat,
        device: Option<&str>,
    ) -> Result<OutputStream, SinkError> {
        let device = self.find_device(device)?;
        let (config, sample_format, format) = pick_config(&device, format)?;
        let (mut stream, callback) = new_stream(format, RING_BUFFER);

        let cpal_stream = match sample_format {
            SampleFormat::F32 => build_stream::<f32>(&device, config, callback)?,
            SampleFormat::I32 => build_stream::<i32>(&device, config, callback)?,
            SampleFormat::I16 => build_stream::<i16>(&device, config, callback)?,
            other => {
                return Err(SinkError::UnsupportedFormat(format!(
                    "sample format {other}"
                )))
            }
        };
        // Since cpal 0.18 some backends no longer start on build.
        cpal_stream.play().map_err(backend)?;

        if let Ok(frames) = cpal_stream.buffer_size() {
            stream.set_device_latency(Duration::from_secs_f64(
                frames as f64 / format.sample_rate as f64,
            ));
        }
        stream.keep_alive(Box::new(cpal_stream));
        let (bit_depth, float) = match sample_format {
            SampleFormat::F32 => (32, true),
            SampleFormat::I32 => (32, false),
            _ => (16, false),
        };
        stream.set_detail(StreamDetail {
            device: device.id().ok().map(|id| id.to_string()),
            device_name: device
                .description()
                .map(|d| d.name().to_string())
                .unwrap_or_default(),
            bit_depth,
            float,
            ..StreamDetail::default()
        });
        Ok(stream)
    }
}
