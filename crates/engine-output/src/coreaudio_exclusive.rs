//! CoreAudio exclusive output (macOS): hog mode, the device's nominal sample
//! rate and its stream's physical format set to the file's own.
//!
//! Taking hog mode keeps every other program's audio off the device. Setting
//! the physical format makes the hardware run the file's rate and bit depth;
//! the IOProc still receives `f32` (the stream's virtual format), and the HAL
//! converts it to the integer format on the wire. For a source of at most
//! 24 bits that conversion is exact.
//!
//! The device is left as we found it: on stop the previous rate and physical
//! format come back and hog mode is released. The OS drops hog mode when the
//! process dies, but not the rate or format, so the previous settings are also
//! written to a small file while a stream is open and put back by
//! [`restore_after_crash`] on the next start.
//!
//! Not run on real hardware yet (CI has no sound device); see docs/HARDWARE.md.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, NonNull};
use std::time::{Duration, Instant};

use objc2_core_audio::{
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsAlive,
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyHogMode, kAudioDevicePropertyLatency,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreams,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
    kAudioStreamPropertyAvailablePhysicalFormats, kAudioStreamPropertyPhysicalFormat,
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectAddPropertyListener, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener, AudioObjectSetPropertyData, AudioStreamRangedDescription,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};
use objc2_core_foundation::{CFRetained, CFString};

use crate::negotiate::{choose_exclusive, ExclusiveFormat};
use crate::{
    new_stream, DeviceCapabilities, FailureFlag, OpenRequest, OutputCallback, OutputMode,
    OutputStream, SinkError, StreamDetail, StreamFormat,
};

const RING_BUFFER: Duration = Duration::from_millis(500);
const PROBE_RATES: [u32; 8] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];
/// How long a rate or format change may take to show up. The HAL applies them
/// asynchronously.
const SETTLE: Duration = Duration::from_secs(3);
const NO_HOG: i32 = -1;
const ID_PREFIX: &str = "coreaudio:";

type Status = i32;

fn addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn check(status: Status, what: &str) -> Result<(), SinkError> {
    if status == 0 {
        Ok(())
    } else {
        Err(SinkError::Backend(format!("{what} failed ({status})")))
    }
}

/// Read a fixed-size property.
fn get<T: Copy>(object: AudioObjectID, selector: u32, scope: u32) -> Result<T, SinkError> {
    let address = addr(selector, scope);
    // Plain-old-data property types only: all-zero is a valid value.
    let mut value: T = unsafe { std::mem::zeroed() };
    let mut size = size_of::<T>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    check(status, "reading a device property")?;
    Ok(value)
}

fn set<T: Copy>(object: AudioObjectID, selector: u32, scope: u32, value: T) -> Status {
    let address = addr(selector, scope);
    unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    }
}

/// Read a property that is an array of `T`.
fn get_vec<T: Copy>(object: AudioObjectID, selector: u32, scope: u32) -> Result<Vec<T>, SinkError> {
    let address = addr(selector, scope);
    let mut size = 0u32;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
        )
    };
    check(status, "sizing a device property")?;
    let count = size as usize / size_of::<T>();
    let mut out = vec![unsafe { std::mem::zeroed::<T>() }; count];
    if count == 0 {
        return Ok(out);
    }
    let mut size = (count * size_of::<T>()) as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::new(out.as_mut_ptr().cast::<c_void>()).expect("non-empty vec"),
        )
    };
    check(status, "reading a device property")?;
    out.truncate(size as usize / size_of::<T>());
    Ok(out)
}

fn get_string(object: AudioObjectID, selector: u32) -> Option<String> {
    let address = addr(selector, kAudioObjectPropertyScopeGlobal);
    let mut raw: *mut CFString = std::ptr::null_mut();
    let mut size = size_of::<*mut CFString>() as u32;
    // The property is returned under the create rule: we own one reference.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut raw).cast(),
        )
    };
    if status != 0 {
        return None;
    }
    let raw = NonNull::new(raw)?;
    Some(unsafe { CFRetained::from_raw(raw) }.to_string())
}

fn uid_of(device: AudioObjectID) -> Option<String> {
    get_string(device, kAudioDevicePropertyDeviceUID)
}

fn device_ids() -> Vec<AudioObjectID> {
    get_vec(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )
    .unwrap_or_default()
}

fn find_device(uid: &str) -> Option<AudioObjectID> {
    device_ids()
        .into_iter()
        .find(|&d| uid_of(d).as_deref() == Some(uid))
}

/// The id the engine uses for a device (cpal's: `coreaudio:<UID>`) to its UID.
fn uid_of_id(id: &str) -> Option<&str> {
    id.strip_prefix(ID_PREFIX)
}

fn output_stream(device: AudioObjectID) -> Option<AudioObjectID> {
    get_vec::<AudioObjectID>(
        device,
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeOutput,
    )
    .ok()?
    .into_iter()
    .next()
}

#[derive(Clone, Copy)]
struct Offer {
    format: ExclusiveFormat,
    asbd: AudioStreamBasicDescription,
}

/// The integer PCM formats the stream's hardware can run, at the rates in
/// `rates` and the channel counts in `channels`.
fn probe(stream: AudioObjectID, rates: &[u32], channels: &[u16]) -> Vec<Offer> {
    let Ok(available) = get_vec::<AudioStreamRangedDescription>(
        stream,
        kAudioStreamPropertyAvailablePhysicalFormats,
        kAudioObjectPropertyScopeGlobal,
    ) else {
        return Vec::new();
    };
    let mut offers: Vec<Offer> = Vec::new();
    for ranged in &available {
        let f = ranged.mFormat;
        let integer = f.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0;
        let bits = f.mBitsPerChannel as u16;
        if f.mFormatID != kAudioFormatLinearPCM || !integer || ![16, 24, 32].contains(&bits) {
            continue;
        }
        let ch = f.mChannelsPerFrame as u16;
        if !channels.contains(&ch) {
            continue;
        }
        for &rate in rates {
            let r = f64::from(rate);
            if r < ranged.mSampleRateRange.mMinimum || r > ranged.mSampleRateRange.mMaximum {
                continue;
            }
            let format = ExclusiveFormat {
                sample_rate: rate,
                channels: ch,
                bits,
            };
            if offers.iter().any(|o| o.format == format) {
                continue;
            }
            let mut asbd = f;
            asbd.mSampleRate = r;
            offers.push(Offer { format, asbd });
        }
    }
    offers
}

/// What the devices in `device_ids` accept, keyed by those ids.
pub fn capabilities(device_ids: Vec<String>) -> Vec<(String, DeviceCapabilities)> {
    let mut out = Vec::new();
    for id in device_ids {
        let Some(device) = uid_of_id(&id).and_then(find_device) else {
            continue;
        };
        let Some(stream) = output_stream(device) else {
            continue;
        };
        let offers = probe(stream, &PROBE_RATES, &[2]);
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

fn pid() -> i32 {
    std::process::id() as i32
}

/// Wait until `done` is true or [`SETTLE`] has passed.
fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() >= SETTLE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// --- crash recovery ---------------------------------------------------------

fn restore_path() -> PathBuf {
    std::env::temp_dir().join("echovault-engine-coreaudio-restore.txt")
}

/// What to put back: the device (by UID), its previous nominal rate and the
/// stream's previous physical format.
struct Saved {
    uid: String,
    rate: f64,
    asbd: AudioStreamBasicDescription,
}

impl Saved {
    fn write(&self) {
        let a = &self.asbd;
        let text = format!(
            "{}\n{} {} {} {} {} {} {} {} {}\n",
            self.uid,
            self.rate,
            a.mSampleRate,
            a.mFormatID,
            a.mFormatFlags,
            a.mBytesPerPacket,
            a.mFramesPerPacket,
            a.mBytesPerFrame,
            a.mChannelsPerFrame,
            a.mBitsPerChannel,
        );
        let _ = std::fs::write(restore_path(), text);
    }

    fn read() -> Option<Saved> {
        let text = std::fs::read_to_string(restore_path()).ok()?;
        let mut lines = text.lines();
        let uid = lines.next()?.to_string();
        let n: Vec<&str> = lines.next()?.split_whitespace().collect();
        if n.len() != 9 {
            return None;
        }
        Some(Saved {
            uid,
            rate: n[0].parse().ok()?,
            asbd: AudioStreamBasicDescription {
                mSampleRate: n[1].parse().ok()?,
                mFormatID: n[2].parse().ok()?,
                mFormatFlags: n[3].parse().ok()?,
                mBytesPerPacket: n[4].parse().ok()?,
                mFramesPerPacket: n[5].parse().ok()?,
                mBytesPerFrame: n[6].parse().ok()?,
                mChannelsPerFrame: n[7].parse().ok()?,
                mBitsPerChannel: n[8].parse().ok()?,
                mReserved: 0,
            },
        })
    }

    fn apply(&self, device: AudioObjectID, stream: AudioObjectID) {
        set(
            device,
            kAudioDevicePropertyNominalSampleRate,
            kAudioObjectPropertyScopeGlobal,
            self.rate,
        );
        set(
            stream,
            kAudioStreamPropertyPhysicalFormat,
            kAudioObjectPropertyScopeGlobal,
            self.asbd,
        );
    }
}

/// Put back the rate and format an earlier run changed and never restored
/// (it crashed or was killed). Call once at start-up.
pub fn restore_after_crash() {
    let Some(saved) = Saved::read() else { return };
    if let Some(device) = find_device(&saved.uid) {
        if let Some(stream) = output_stream(device) {
            eprintln!("engine :: restoring {} after an unclean exit", saved.uid);
            saved.apply(device, stream);
        }
    }
    let _ = std::fs::remove_file(restore_path());
}

// --- the stream -------------------------------------------------------------

/// What the IOProc reads and writes. Boxed so its address is stable.
struct IoState {
    callback: OutputCallback,
    channels: usize,
}

unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    _input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> Status {
    let state = &mut *client.cast::<IoState>();
    let list = output.as_ptr();
    if (*list).mNumberBuffers == 0 {
        return 0;
    }
    let buffer = &(*list).mBuffers[0];
    if buffer.mData.is_null() {
        return 0;
    }
    let samples = std::slice::from_raw_parts_mut(
        buffer.mData.cast::<f32>(),
        buffer.mDataByteSize as usize / size_of::<f32>(),
    );
    if buffer.mNumberChannels as usize == state.channels {
        let _ = state.callback.fill(samples);
    } else {
        samples.fill(0.0);
    }
    0
}

unsafe extern "C-unwind" fn alive_listener(
    device: AudioObjectID,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    client: *mut c_void,
) -> Status {
    let flag = &*client.cast::<FailureFlag>();
    let alive: Result<u32, SinkError> = get(
        device,
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
    );
    if alive.map_or(true, |a| a == 0) {
        flag.set();
    }
    0
}

/// Owns everything to undo. Dropping it stops the device and puts it back.
struct Guard {
    device: AudioObjectID,
    stream: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    started: bool,
    listening: bool,
    previous: Saved,
    // Raw pointers freed in `drop`, after the device has stopped calling them.
    state: *mut IoState,
    flag: *mut FailureFlag,
}

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe {
            if self.listening {
                let a = addr(
                    kAudioDevicePropertyDeviceIsAlive,
                    kAudioObjectPropertyScopeGlobal,
                );
                AudioObjectRemovePropertyListener(
                    self.device,
                    NonNull::from(&a),
                    Some(alive_listener),
                    self.flag.cast(),
                );
            }
            if self.started {
                AudioDeviceStop(self.device, self.proc_id);
            }
            AudioDeviceDestroyIOProcID(self.device, self.proc_id);
            drop(Box::from_raw(self.state));
            drop(Box::from_raw(self.flag));
        }
        self.previous.apply(self.device, self.stream);
        set(
            self.device,
            kAudioDevicePropertyHogMode,
            kAudioObjectPropertyScopeGlobal,
            NO_HOG,
        );
        let _ = std::fs::remove_file(restore_path());
    }
}

// The raw pointers belong to this guard alone.
unsafe impl Send for Guard {}

pub fn open(request: &OpenRequest<'_>) -> Result<OutputStream, SinkError> {
    let Some(id) = request.device else {
        return Err(SinkError::ExclusiveUnavailable(
            "exclusive mode on macOS needs a device chosen explicitly".into(),
        ));
    };
    let uid = uid_of_id(id).ok_or_else(|| {
        SinkError::ExclusiveUnavailable("this device id is not a CoreAudio device".into())
    })?;
    let device = find_device(uid).ok_or_else(|| SinkError::DeviceNotFound(id.to_string()))?;
    let stream = output_stream(device)
        .ok_or_else(|| SinkError::ExclusiveUnavailable("the device has no output".into()))?;
    let wanted = request.format;

    // Choose the format before touching the device.
    let mut rates = PROBE_RATES.to_vec();
    if !rates.contains(&wanted.sample_rate) {
        rates.push(wanted.sample_rate);
    }
    let mut channels = vec![wanted.channels];
    if wanted.channels != 2 {
        channels.push(2);
    }
    let offers = probe(stream, &rates, &channels);
    let table: Vec<ExclusiveFormat> = offers.iter().map(|o| o.format).collect();
    let chosen = choose_exclusive(wanted, request.bit_depth, &table).ok_or_else(|| {
        SinkError::ExclusiveUnavailable("the device accepts none of the formats tried".into())
    })?;
    let offer = offers
        .into_iter()
        .find(|o| o.format == chosen)
        .ok_or_else(|| SinkError::Backend("chosen format vanished".into()))?;

    // Hog mode: refuse if another process has the device.
    let hog: i32 = get(
        device,
        kAudioDevicePropertyHogMode,
        kAudioObjectPropertyScopeGlobal,
    )?;
    if hog != NO_HOG && hog != pid() {
        return Err(SinkError::ExclusiveUnavailable(
            "the device is in use by another program".into(),
        ));
    }

    // Remember what to put back, on disk first so a crash can undo it.
    let previous = Saved {
        uid: uid.to_string(),
        rate: get(
            device,
            kAudioDevicePropertyNominalSampleRate,
            kAudioObjectPropertyScopeGlobal,
        )?,
        asbd: get(
            stream,
            kAudioStreamPropertyPhysicalFormat,
            kAudioObjectPropertyScopeGlobal,
        )?,
    };
    previous.write();

    let status = set(
        device,
        kAudioDevicePropertyHogMode,
        kAudioObjectPropertyScopeGlobal,
        pid(),
    );
    let took_it = status == 0
        && get::<i32>(
            device,
            kAudioDevicePropertyHogMode,
            kAudioObjectPropertyScopeGlobal,
        )
        .is_ok_and(|h| h == pid());
    let undo = |reason: String| {
        previous.apply(device, stream);
        if took_it {
            set(
                device,
                kAudioDevicePropertyHogMode,
                kAudioObjectPropertyScopeGlobal,
                NO_HOG,
            );
        }
        let _ = std::fs::remove_file(restore_path());
        SinkError::ExclusiveUnavailable(reason)
    };
    if !took_it {
        return Err(undo("the device would not give up exclusive access".into()));
    }

    // Rate, then physical format.
    let rate = f64::from(chosen.sample_rate);
    set(
        device,
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        rate,
    );
    let rate_ok = wait_for(|| {
        get::<f64>(
            device,
            kAudioDevicePropertyNominalSampleRate,
            kAudioObjectPropertyScopeGlobal,
        )
        .is_ok_and(|r| r == rate)
    });
    if !rate_ok {
        return Err(undo("the device would not run the file's own rate".into()));
    }
    set(
        stream,
        kAudioStreamPropertyPhysicalFormat,
        kAudioObjectPropertyScopeGlobal,
        offer.asbd,
    );
    let format_ok = wait_for(|| {
        get::<AudioStreamBasicDescription>(
            stream,
            kAudioStreamPropertyPhysicalFormat,
            kAudioObjectPropertyScopeGlobal,
        )
        .is_ok_and(|f| {
            f.mSampleRate == rate
                && f.mBitsPerChannel == u32::from(chosen.bits)
                && f.mChannelsPerFrame == u32::from(chosen.channels)
        })
    });
    if !format_ok {
        return Err(undo(
            "the device would not take the file's bit depth".into(),
        ));
    }

    let format = StreamFormat {
        sample_rate: chosen.sample_rate,
        channels: chosen.channels,
    };
    let (mut out, callback) = new_stream(format, RING_BUFFER);
    let flag = callback.failure_flag();

    let state = Box::into_raw(Box::new(IoState {
        callback,
        channels: chosen.channels as usize,
    }));
    let flag_ptr = Box::into_raw(Box::new(flag));
    let mut guard = Guard {
        device,
        stream,
        proc_id: None,
        started: false,
        listening: false,
        previous,
        state,
        flag: flag_ptr,
    };

    let mut proc_id: AudioDeviceIOProcID = None;
    let status = unsafe {
        AudioDeviceCreateIOProcID(
            device,
            Some(io_proc),
            state.cast(),
            NonNull::from(&mut proc_id),
        )
    };
    if status != 0 {
        return Err(SinkError::Backend(format!(
            "creating the IO proc failed ({status})"
        )));
    }
    guard.proc_id = proc_id;

    let alive = addr(
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
    );
    let status = unsafe {
        AudioObjectAddPropertyListener(
            device,
            NonNull::from(&alive),
            Some(alive_listener),
            flag_ptr.cast(),
        )
    };
    guard.listening = status == 0;

    let status = unsafe { AudioDeviceStart(device, guard.proc_id) };
    if status != 0 {
        return Err(SinkError::Backend(format!(
            "starting the device failed ({status})"
        )));
    }
    guard.started = true;

    let frames: u32 = get(
        device,
        kAudioDevicePropertyBufferFrameSize,
        kAudioObjectPropertyScopeGlobal,
    )
    .unwrap_or(0);
    let latency: u32 = get(
        device,
        kAudioDevicePropertyLatency,
        kAudioObjectPropertyScopeOutput,
    )
    .unwrap_or(0);
    out.set_device_latency(Duration::from_secs_f64(f64::from(frames + latency) / rate));
    out.set_detail(StreamDetail {
        device: Some(id.to_string()),
        device_name: get_string(device, kAudioObjectPropertyName).unwrap_or_else(|| uid.into()),
        mode: OutputMode::Exclusive,
        bit_depth: chosen.bits,
        float: false,
        fallback_reason: None,
    });
    out.keep_alive(Box::new(guard));
    Ok(out)
}
