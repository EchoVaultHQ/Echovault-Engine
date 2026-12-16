//! The sink the engine binary uses: cpal for shared mode everywhere, plus the
//! platform's own exclusive-mode backend where there is one (WASAPI on
//! Windows). Elsewhere `exclusive` is refused and the player falls back to
//! shared mode.

use crate::cpal_sink::CpalSink;
use crate::{
    AudioSink, DeviceDesc, OpenRequest, OutputMode, OutputStream, SinkError, StreamFormat,
};

#[derive(Default)]
pub struct PlatformSink {
    shared: CpalSink,
}

impl PlatformSink {
    pub fn new() -> Self {
        // A previous run may have died with a device's rate or format changed.
        #[cfg(target_os = "macos")]
        crate::coreaudio_exclusive::restore_after_crash();
        Self::default()
    }
}

impl AudioSink for PlatformSink {
    fn devices(&self) -> Result<Vec<DeviceDesc>, SinkError> {
        #[allow(unused_mut)]
        let mut devices = self.shared.devices()?;
        #[cfg(windows)]
        {
            let endpoints = devices
                .iter()
                .map(|d| crate::wasapi_exclusive::endpoint_of(&d.id).to_string())
                .collect();
            let caps = crate::wasapi_exclusive::capabilities(endpoints);
            for device in &mut devices {
                let endpoint = crate::wasapi_exclusive::endpoint_of(&device.id);
                device.capabilities = caps
                    .iter()
                    .find(|(id, _)| id == endpoint)
                    .map(|(_, c)| c.clone());
            }
        }
        #[cfg(target_os = "linux")]
        {
            let ids = devices.iter().map(|d| d.id.clone()).collect();
            let caps = crate::alsa_exclusive::capabilities(ids);
            for device in &mut devices {
                device.capabilities = caps
                    .iter()
                    .find(|(id, _)| *id == device.id)
                    .map(|(_, c)| c.clone());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let ids = devices.iter().map(|d| d.id.clone()).collect();
            let caps = crate::coreaudio_exclusive::capabilities(ids);
            for device in &mut devices {
                device.capabilities = caps
                    .iter()
                    .find(|(id, _)| *id == device.id)
                    .map(|(_, c)| c.clone());
            }
        }
        Ok(devices)
    }

    fn open(
        &mut self,
        format: StreamFormat,
        device: Option<&str>,
    ) -> Result<OutputStream, SinkError> {
        self.shared.open(format, device)
    }

    fn open_output(&mut self, request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
        match request.mode {
            OutputMode::Shared => self.shared.open(request.format, request.device),
            #[cfg(windows)]
            OutputMode::Exclusive => crate::wasapi_exclusive::open(request),
            #[cfg(target_os = "linux")]
            OutputMode::Exclusive => crate::alsa_exclusive::open(request),
            #[cfg(target_os = "macos")]
            OutputMode::Exclusive => crate::coreaudio_exclusive::open(request),
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            OutputMode::Exclusive => Err(SinkError::ExclusiveUnavailable(
                "exclusive output is not built for this platform yet".into(),
            )),
        }
    }
}
