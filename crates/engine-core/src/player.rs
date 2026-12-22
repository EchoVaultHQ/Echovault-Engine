//! The player thread: owns the decoder and the output stream.
//!
//! Commands arrive over a channel; this thread answers each one with events on
//! the event channel. While playing it keeps the output ring buffer fed and
//! reports position from frames the device actually took, never from the
//! decoder's read position.
//!
//! Gapless: `set_next` queues a second track. Its decoder is opened at once and
//! about two seconds of it are decoded ahead of time. When the first track has
//! been written out, the same output stream carries on with the second one: no
//! flush, no reopen. The device clock (`frames_played`) says when the join is
//! reached, and only then is `track_changed` sent.

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use echovault_output::{AudioSink, OpenRequest, OutputMode, OutputStream, SinkError, StreamFormat};
use echovault_protocol::{
    CueRange, DeviceCapabilities, DeviceInfo, ErrorCode, Event, OutputInfo, OutputMode as WireMode,
    ReplayGainValues,
};

use crate::convert::Converter;
use crate::decoder::{DecodeError, Decoder, TrackInfo};
use crate::dsp::{self, Equalizer};
use crate::replaygain::{self, Mode as ReplayGainMode};
use crate::spectrum::{self, Tap};

pub type SinkFactory = Box<dyn FnOnce() -> Box<dyn AudioSink> + Send>;

/// A request already split from its `id`; replies carry the id back.
pub enum Msg {
    Load {
        id: Option<u64>,
        path: String,
        replay_gain: Option<ReplayGainValues>,
        cue: Option<CueRange>,
    },
    Play {
        id: Option<u64>,
    },
    Pause {
        id: Option<u64>,
    },
    Stop {
        id: Option<u64>,
    },
    Seek {
        id: Option<u64>,
        position_ms: u64,
    },
    SetNext {
        id: Option<u64>,
        path: Option<String>,
        replay_gain: Option<ReplayGainValues>,
        cue: Option<CueRange>,
    },
    SetVolume {
        id: Option<u64>,
        volume: f32,
    },
    SetEq {
        id: Option<u64>,
        gains: [f32; dsp::EQ_BAND_COUNT],
    },
    SetReplayGain {
        id: Option<u64>,
        mode: ReplayGainMode,
        preamp_db: f32,
    },
    SetSpectrum {
        id: Option<u64>,
        bands: u32,
    },
    ListDevices {
        id: Option<u64>,
    },
    SetDevice {
        id: Option<u64>,
        device: Option<String>,
    },
    SetOutput {
        id: Option<u64>,
        device: Option<String>,
        mode: OutputMode,
        bit_perfect: bool,
        dop: bool,
    },
    Shutdown {
        id: Option<u64>,
    },
}

/// How long an exclusive device may sit unused (paused or stopped) before the
/// engine lets go of it, so other programs can use the sound card. Playing
/// again reopens it.
pub const IDLE_RELEASE: Duration = Duration::from_secs(10);
const POSITION_EVERY: Duration = Duration::from_millis(100);
const SPECTRUM_EVERY: Duration = Duration::from_millis(33);
const TICK_WHILE_PLAYING: Duration = Duration::from_millis(5);
/// How much of a queued track is decoded before it is needed.
const PREBUFFER: Duration = Duration::from_secs(2);
/// Packets decoded per tick while prebuffering, so playback is never starved.
/// How long to wait after muting a stream before closing it: a little more
/// than the device-side gain ramp (about 10 ms).
const MUTE_BEFORE_CLOSE: Duration = Duration::from_millis(20);

const PREBUFFER_PACKETS_PER_TICK: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Stopped,
    Paused,
    Playing,
}

struct Loaded {
    path: String,
    decoder: Decoder,
    info: TrackInfo,
    /// File format to device format (channels, sample rate); a no-op when equal.
    converter: Converter,
    /// One decoded packet in the file's format, before conversion.
    raw: Vec<f32>,
    /// Converted samples (device format) not yet accepted by the ring, from `pending_off`.
    pending: Vec<f32>,
    pending_off: usize,
    /// How much of `pending` the equaliser has already been through (from the
    /// start). It runs when audio is handed to the ring, not when it is
    /// decoded, so a queued track decoded seconds early is still filtered
    /// with the gains of the moment it plays.
    dsp_off: usize,
    /// The ReplayGain this track's audio was last scaled by, so a change
    /// glides in (`None` at the start and after a seek: nothing to glide from).
    gain_applied: Option<f32>,
    /// The decoder has no more packets.
    eof: bool,
    /// File frame that plays when the device has played `start_at` frames (the last seek).
    base_frame: u64,
    /// Device frames written to the output, since its last flush, before this
    /// track's first frame. Zero for the track that was loaded; for a queued
    /// track it is where the previous one ends.
    start_at: u64,
    /// The same count once the whole track is in the ring; `None` while it still
    /// has audio to write.
    end_at: Option<u64>,
    /// Queued only: it cannot join the open stream (DoP on one side), so the
    /// device is reopened when the current track ends.
    reopen: bool,
}

impl Loaded {
    /// The decoder changed format: take its new description, keeping the
    /// loudness values already settled on.
    fn refresh_info(&mut self) {
        let replay_gain = self.info.replay_gain;
        self.info = TrackInfo {
            replay_gain,
            ..self.decoder.info().clone()
        };
    }

    fn new(
        path: String,
        decoder: Decoder,
        converter: Converter,
        replay_gain: Option<ReplayGainValues>,
    ) -> Loaded {
        let mut info = decoder.info().clone();
        // Values from the app (a loudness scan it stored) win over the file's tags.
        if let Some(values) = &replay_gain {
            info.replay_gain = info.replay_gain.with_overrides(values);
        }
        Loaded {
            path,
            decoder,
            info,
            converter,
            raw: Vec::new(),
            pending: Vec::new(),
            pending_off: 0,
            dsp_off: 0,
            gain_applied: None,
            eof: false,
            base_frame: 0,
            start_at: 0,
            end_at: None,
            reopen: false,
        }
    }

    /// Back to the first frame with nothing buffered. Used for a queued track
    /// whose pre-decoded audio is stale (after a seek or a device change).
    fn restart(&mut self) -> Result<(), DecodeError> {
        self.decoder.seek_frames(0)?;
        self.converter.reset();
        self.pending.clear();
        self.pending_off = 0;
        self.dsp_off = 0;
        self.gain_applied = None;
        self.eof = false;
        self.base_frame = 0;
        self.start_at = 0;
        self.end_at = None;
        Ok(())
    }

    /// Decode one packet and append it, converted, to `pending`.
    fn decode_more(&mut self) -> Result<(), DecodeError> {
        let convert_failed = |e: String| DecodeError::Failed(format!("format conversion: {e}"));
        self.raw.clear();
        if self.decoder.read(&mut self.raw)?.is_some() {
            self.converter
                .process(&self.raw, &mut self.pending)
                .map_err(convert_failed)
        } else {
            self.eof = true;
            self.converter
                .finish(&mut self.pending)
                .map_err(convert_failed)
        }
    }
}

enum Feed {
    /// The ring is full; try again next tick.
    RingFull,
    /// Everything the track has is in the ring.
    Drained,
}

/// Move a track's audio into the ring until the ring is full or the track has
/// no more. `written_total` counts device frames since the ring was last flushed.
fn feed(
    track: &mut Loaded,
    stream: &mut OutputStream,
    eq: &mut Equalizer,
    replaygain: (ReplayGainMode, f32),
    bit_perfect: bool,
    written_total: &mut u64,
    tap: &mut Tap,
) -> Result<Feed, DecodeError> {
    // Frames are counted in the device's format, which is what the ring holds.
    let channels = usize::from(stream.format().channels);
    loop {
        if bit_perfect {
            // The decoded samples go to the device untouched.
            track.dsp_off = track.pending.len();
        }
        if track.dsp_off < track.pending.len() {
            // ReplayGain first, then the equaliser (the order the app's graph
            // has), both at the moment the audio goes to the ring.
            let gain = track
                .info
                .replay_gain
                .linear_gain(replaygain.0, replaygain.1);
            if track.gain_applied.is_none() && gain != 1.0 {
                eprintln!(
                    "engine :: replaygain {:+.2} dB on {}",
                    20.0 * gain.log10(),
                    track.path
                );
            }
            let chunk = &mut track.pending[track.dsp_off..];
            replaygain::apply_gain(chunk, channels, track.gain_applied, gain);
            track.gain_applied = Some(gain);
            eq.process(chunk);
            // A boost (gain above 1, or the EQ lifting a band) can push peaks
            // past full scale. Clipping is better than wrapping or a device
            // doing something undefined; flat audio is never touched.
            if gain > 1.0 || !eq.is_flat() {
                for s in chunk.iter_mut() {
                    *s = s.clamp(-1.0, 1.0);
                }
            }
            track.dsp_off = track.pending.len();
        }
        if track.pending_off < track.pending.len() {
            let taken = stream.write(&track.pending[track.pending_off..]);
            let written = &track.pending[track.pending_off..track.pending_off + taken];
            tap.push(*written_total, written, channels);
            track.pending_off += taken;
            *written_total += (taken / channels) as u64;
            if track.pending_off < track.pending.len() {
                return Ok(Feed::RingFull);
            }
        }
        track.pending.clear();
        track.pending_off = 0;
        track.dsp_off = 0;

        if track.eof {
            track.end_at = Some(*written_total);
            return Ok(Feed::Drained);
        }
        track.decode_more()?;
    }
}

fn format_of(info: &TrackInfo) -> StreamFormat {
    StreamFormat {
        sample_rate: info.sample_rate,
        channels: info.channels,
    }
}

/// Open a file, or the CUE range of it.
fn open_track(path: &str, cue: Option<CueRange>) -> Result<Decoder, DecodeError> {
    let mut decoder = Decoder::open(Path::new(path))?;
    if let Some(range) = cue {
        decoder.set_range(range)?;
    }
    Ok(decoder)
}

struct Player {
    sink: Box<dyn AudioSink>,
    device: Option<String>,
    /// How the device is opened; set by `set_output`.
    mode: OutputMode,
    /// Bit-perfect was asked for; see `bit_perfect_stream` for whether it holds.
    bit_perfect: bool,
    /// The open stream really is bit-perfect (exclusive, the file's own rate
    /// and channels, deep enough). Tracks that still need converting (a
    /// gapless join to another format) are not bypassed.
    bit_perfect_stream: bool,
    /// DoP was asked for; the stream itself says whether it is in use.
    dop: bool,
    /// Bands per `spectrum` event; 0 sends none.
    spectrum_bands: usize,
    /// What was last written to the device, for the spectrum.
    tap: Tap,
    last_spectrum_at: Instant,
    stream: Option<OutputStream>,
    /// The format the stream was opened for; the device may run another.
    stream_request: Option<StreamFormat>,
    /// What the device is playing (or was last asked to play).
    track: Option<Loaded>,
    /// The queued track: pre-decoded now, played when `track` has been played out.
    next: Option<Loaded>,
    /// Device frames written since the last flush, across both tracks.
    written_total: u64,
    /// The graphic equaliser, for the stream's format. Its gains outlive streams.
    eq: Equalizer,
    /// ReplayGain mode and preamp (dB), from `set_replaygain`.
    replaygain: (ReplayGainMode, f32),
    state: State,
    volume: f32,
    events: Sender<Event>,
    last_position_at: Instant,
    reported_underruns: u64,
    /// When the output was last recovered after a device loss.
    last_recovery: Option<Instant>,
    /// Since when nothing has been playing.
    idle_since: Option<Instant>,
    idle_release: Duration,
}

/// v^3 approximates perceived loudness so the slider feels even.
fn volume_to_gain(volume: f32) -> f32 {
    volume * volume * volume
}

pub fn run(factory: SinkFactory, rx: Receiver<Msg>, events: Sender<Event>, idle_release: Duration) {
    let mut player = Player {
        sink: factory(),
        device: None,
        mode: OutputMode::Shared,
        bit_perfect: false,
        bit_perfect_stream: false,
        dop: false,
        spectrum_bands: 0,
        tap: Tap::default(),
        last_spectrum_at: Instant::now(),
        stream: None,
        stream_request: None,
        track: None,
        next: None,
        written_total: 0,
        eq: Equalizer::new(44_100, 2),
        replaygain: (ReplayGainMode::Off, 0.0),
        state: State::Stopped,
        volume: 0.5,
        events,
        last_position_at: Instant::now(),
        reported_underruns: 0,
        last_recovery: None,
        idle_since: Some(Instant::now()),
        idle_release,
    };

    loop {
        let msg = if player.state == State::Playing {
            match rx.recv_timeout(TICK_WHILE_PLAYING) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else if player.holds_idle_exclusive_stream() {
            // Wake up now and then to let go of a device nobody is playing to.
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => {
                    player.release_if_idle();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };

        if let Some(msg) = msg {
            if player.handle(msg) {
                return;
            }
        }
        player.check_output();
        if player.state == State::Playing {
            player.tick();
        }
    }
}

impl Player {
    fn emit(&self, event: Event) {
        // The receiver only goes away when the process is exiting.
        let _ = self.events.send(event);
    }

    fn ack(&self, id: Option<u64>) {
        self.emit(Event::Ack { id });
    }

    fn fail(&self, id: Option<u64>, code: ErrorCode, message: impl Into<String>) {
        self.emit(Event::Error {
            id,
            code,
            message: message.into(),
        });
    }

    /// Returns true when the thread should exit.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Load {
                id,
                path,
                replay_gain,
                cue,
            } => self.load(id, &path, replay_gain, cue),
            Msg::Play { id } => self.play(id),
            Msg::Pause { id } => {
                if self.state == State::Playing {
                    self.set_state(State::Paused);
                }
                self.ack(id);
            }
            Msg::Stop { id } => {
                self.stop_and_rewind();
                self.ack(id);
            }
            Msg::Seek { id, position_ms } => self.seek(id, position_ms),
            Msg::SetNext {
                id,
                path,
                replay_gain,
                cue,
            } => self.set_next(id, path, replay_gain, cue),
            Msg::SetSpectrum { id, bands } => {
                self.spectrum_bands = (bands as usize).min(spectrum::MAX_BANDS);
                self.ack(id);
            }
            Msg::SetVolume { id, volume } => {
                self.volume = volume.clamp(0.0, 1.0);
                if let Some(stream) = &self.stream {
                    stream.set_gain(self.stream_gain());
                }
                self.ack(id);
            }
            Msg::SetEq { id, gains } => {
                self.eq.set_gains_db(&gains);
                self.ack(id);
            }
            Msg::SetReplayGain {
                id,
                mode,
                preamp_db,
            } => {
                self.replaygain = (
                    mode,
                    preamp_db.clamp(-replaygain::MAX_PREAMP_DB, replaygain::MAX_PREAMP_DB),
                );
                self.ack(id);
            }
            Msg::ListDevices { id } => match self.sink.devices() {
                Ok(devices) => self.emit(Event::Devices {
                    devices: devices
                        .into_iter()
                        .map(|d| DeviceInfo {
                            id: d.id,
                            name: d.name,
                            is_default: d.is_default,
                            capabilities: d.capabilities.map(|c| DeviceCapabilities {
                                exclusive: c.exclusive,
                                sample_rates: c.sample_rates,
                                bit_depths: c.bit_depths,
                                max_channels: c.max_channels,
                            }),
                        })
                        .collect(),
                }),
                Err(e) => self.fail(id, ErrorCode::DeviceFailed, e.to_string()),
            },
            Msg::SetDevice { id, device } => {
                let (mode, bit_perfect, dop) = (self.mode, self.bit_perfect, self.dop);
                self.set_output(id, device, mode, bit_perfect, dop)
            }
            Msg::SetOutput {
                id,
                device,
                mode,
                bit_perfect,
                dop,
            } => self.set_output(id, device, mode, bit_perfect, dop),
            Msg::Shutdown { id } => {
                self.stream = None;
                self.ack(id);
                return true;
            }
        }
        false
    }

    /// The gain the output stage applies: the volume taper, or unity while
    /// the stream is bit-perfect.
    fn stream_gain(&self) -> f32 {
        if self.bit_perfect_stream {
            1.0
        } else {
            volume_to_gain(self.volume)
        }
    }

    fn set_state(&mut self, state: State) {
        self.state = state;
        if state == State::Playing {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
        if let Some(stream) = &self.stream {
            stream.set_playing(state == State::Playing);
        }
        if state == State::Playing {
            self.last_position_at = Instant::now();
        }
    }

    fn open_stream(
        &mut self,
        format: StreamFormat,
        bit_depth: Option<u32>,
        converted: bool,
        dop: bool,
    ) -> Result<(), SinkError> {
        fn request(
            format: StreamFormat,
            bit_depth: Option<u32>,
            device: Option<&str>,
            mode: OutputMode,
        ) -> OpenRequest<'_> {
            OpenRequest {
                format,
                bit_depth: bit_depth.map(|b| b.min(32) as u16),
                device,
                mode,
            }
        }
        let mut fallback_reason = None;
        let mut result = self.sink.open_output(&request(
            format,
            bit_depth,
            self.device.as_deref(),
            self.mode,
        ));
        // Exclusive was refused (held by another program, no format fits, no
        // such mode): play in shared mode rather than not at all, and say why.
        if let Err(SinkError::ExclusiveUnavailable(why)) = &result {
            eprintln!("engine :: exclusive output unavailable ({why}), using shared mode");
            fallback_reason = Some(why.clone());
            result = self.sink.open_output(&request(
                format,
                bit_depth,
                self.device.as_deref(),
                OutputMode::Shared,
            ));
        }
        let mut stream = match result {
            Ok(s) => s,
            // The chosen device vanished (unplugged): carry on with the default.
            Err(SinkError::DeviceNotFound(id)) if self.device.is_some() => {
                eprintln!("engine :: output device {id} is gone, using the default");
                self.device = None;
                match self
                    .sink
                    .open_output(&request(format, bit_depth, None, self.mode))
                {
                    Err(SinkError::ExclusiveUnavailable(why)) => {
                        fallback_reason = Some(why);
                        self.sink.open_output(&request(
                            format,
                            bit_depth,
                            None,
                            OutputMode::Shared,
                        ))?
                    }
                    other => other?,
                }
            }
            Err(e) => return Err(e),
        };
        if let Some(why) = fallback_reason {
            let mut detail = stream.detail().clone();
            detail.fallback_reason = Some(why);
            stream.set_detail(detail);
        }
        let device_format = stream.format();
        // Two seconds is far more than any output buffers ahead.
        self.tap.reset(device_format.sample_rate as usize * 2);
        // DoP needs the words to arrive bit for bit, so there is no converting
        // and no shared mode: the caller falls back to PCM.
        if dop {
            let detail = stream.detail();
            if detail.mode != OutputMode::Exclusive
                || device_format != format
                || detail.float
                || detail.bit_depth < 24
            {
                return Err(SinkError::UnsupportedFormat(
                    "the device cannot carry DoP".into(),
                ));
            }
            stream.set_dop(true);
        }
        // Bit-perfect holds only if nothing between the decoder and the device
        // changes the samples: exclusive, no conversion, and the device is at
        // least as deep as the file (24 assumed when the file does not say). A
        // converted source (DSD) never qualifies.
        let detail = stream.detail().clone();
        self.bit_perfect_stream = dop
            || self.bit_perfect
                && detail.mode == OutputMode::Exclusive
                && !converted
                && device_format == format
                && u32::from(detail.bit_depth) >= bit_depth.unwrap_or(24);
        stream.set_gain(self.stream_gain());
        self.eq = self
            .eq
            .for_format(device_format.sample_rate, device_format.channels);
        if stream.format() != format {
            eprintln!(
                "engine :: device runs {} Hz x{}, file is {} Hz x{}: converting",
                stream.format().sample_rate,
                stream.format().channels,
                format.sample_rate,
                format.channels
            );
        }
        self.emit(Event::OutputInfo(OutputInfo {
            device: detail.device,
            device_name: detail.device_name,
            mode: match detail.mode {
                OutputMode::Shared => WireMode::Shared,
                OutputMode::Exclusive => WireMode::Exclusive,
            },
            sample_rate: device_format.sample_rate,
            bit_depth: detail.bit_depth,
            float: detail.float,
            channels: device_format.channels,
            converting: device_format != format,
            bit_perfect: self.bit_perfect_stream,
            dop,
            fallback_reason: detail.fallback_reason,
        }));
        self.stream = Some(stream);
        self.stream_request = Some(format);
        self.reported_underruns = 0;
        Ok(())
    }

    /// A converter from the file's format to whatever the open stream runs.
    /// Put a DSD decoder into DoP if that was asked for and could work, and
    /// say whether it is.
    fn wants_dop(&self, decoder: &mut Decoder) -> bool {
        let on = self.dop && self.mode == OutputMode::Exclusive;
        decoder.set_dop(on) && on
    }

    /// Open the output for `decoder`: as DoP when wanted and the device can
    /// carry it, otherwise as PCM.
    fn open_for(&mut self, decoder: &mut Decoder) -> Result<(), SinkError> {
        if self.wants_dop(decoder) {
            let info = decoder.info().clone();
            match self.open_stream(format_of(&info), info.bit_depth, false, true) {
                Ok(()) => return Ok(()),
                Err(e) => eprintln!("engine :: DoP is not possible ({e}), converting to PCM"),
            }
            decoder.set_dop(false);
        }
        let info = decoder.info().clone();
        self.open_stream(format_of(&info), info.bit_depth, info.converted, false)
    }

    fn make_converter(&self, info: &TrackInfo) -> Result<Converter, String> {
        let device = self
            .stream
            .as_ref()
            .map(|s| s.format())
            .ok_or("no output stream")?;
        Converter::new(
            StreamFormat {
                sample_rate: info.sample_rate,
                channels: info.channels,
            },
            device,
        )
    }

    fn load(
        &mut self,
        id: Option<u64>,
        path: &str,
        replay_gain: Option<ReplayGainValues>,
        cue: Option<CueRange>,
    ) {
        let mut decoder = match open_track(path, cue) {
            Ok(d) => d,
            Err(e) => {
                self.set_state(State::Stopped);
                self.track = None;
                self.next = None;
                let code = match e {
                    DecodeError::NotFound(_) => ErrorCode::FileNotFound,
                    DecodeError::Unsupported(_) => ErrorCode::UnsupportedFormat,
                    DecodeError::Failed(_) => ErrorCode::DecodeFailed,
                };
                self.fail(id, code, e.to_string());
                return;
            }
        };
        let dop = self.wants_dop(&mut decoder);
        let info = decoder.info().clone();
        let format = format_of(&info);

        let reusable = self.stream_request == Some(format)
            && self.stream.as_ref().is_some_and(|s| s.is_dop() == dop);
        if !reusable {
            // The device is about to be closed and reopened at another format:
            // silence it first so the cut is not heard as a pop.
            self.mute_before_close();
        }
        self.set_state(State::Stopped);
        self.track = None;
        self.next = None;
        self.written_total = 0;
        if reusable {
            self.eq.reset();
            if let Some(stream) = &self.stream {
                stream.flush();
            }
        } else {
            self.stream = None;
            if let Err(e) = self.open_for(&mut decoder) {
                self.fail(id, ErrorCode::DeviceFailed, e.to_string());
                return;
            }
        }
        let info = decoder.info().clone();

        let converter = match self.make_converter(&info) {
            Ok(c) => c,
            Err(e) => {
                self.fail(id, ErrorCode::DeviceFailed, e);
                return;
            }
        };

        self.track = Some(Loaded::new(
            path.to_string(),
            decoder,
            converter,
            replay_gain,
        ));
        self.ack(id);
        self.emit(Event::TrackChanged {
            path: path.to_string(),
        });
    }

    /// Fade a stream that is playing to silence and give the fade time to run,
    /// ahead of closing it. Gain is applied on the device side and ramps over a
    /// few milliseconds, so this is heard at once, however much is buffered.
    /// Nothing to do if it is paused, absent or already dead.
    fn mute_before_close(&self) {
        if self.state != State::Playing {
            return;
        }
        if let Some(stream) = self.stream.as_ref().filter(|s| !s.has_failed()) {
            if stream.is_dop() {
                // No gain on DoP words: DSD silence instead.
                stream.set_playing(false);
            } else {
                stream.set_gain(0.0);
            }
            std::thread::sleep(MUTE_BEFORE_CLOSE);
        }
    }

    /// True while an exclusive device is open and nothing is playing to it.
    fn holds_idle_exclusive_stream(&self) -> bool {
        self.state != State::Playing
            && self
                .stream
                .as_ref()
                .is_some_and(|s| s.detail().mode == OutputMode::Exclusive)
    }

    /// Let go of an exclusive device that has been idle long enough. The track
    /// stays loaded at its position; [`ensure_stream`](Self::ensure_stream)
    /// reopens the device when it is needed again.
    fn release_if_idle(&mut self) {
        if !self.holds_idle_exclusive_stream()
            || self
                .idle_since
                .is_none_or(|t| t.elapsed() < self.idle_release)
        {
            return;
        }
        if self.track.is_some() {
            // Park the decoder where the listener is, so a reopen resumes there.
            let at = self.current_frame();
            if self.reposition(at).is_err() {
                return;
            }
        }
        eprintln!("engine :: releasing the idle exclusive output device");
        self.stream = None;
        self.stream_request = None;
    }

    /// Reopen the output if it was released while idle. False (with the error
    /// sent) if the device cannot be had again.
    fn ensure_stream(&mut self, id: Option<u64>) -> bool {
        if self.stream.is_some() || self.track.is_none() {
            return true;
        }
        if !self.reopen_current(id) {
            return false;
        }
        if self.state != State::Playing {
            self.idle_since = Some(Instant::now());
        }
        true
    }

    fn play(&mut self, id: Option<u64>) {
        if self.track.is_none() {
            self.fail(id, ErrorCode::BadRequest, "no track loaded");
            return;
        }
        if !self.ensure_stream(id) {
            return;
        }
        self.set_state(State::Playing);
        self.ack(id);
    }

    /// Stop playing and go back to the start of the loaded track.
    fn stop_and_rewind(&mut self) {
        self.set_state(State::Stopped);
        if self.track.is_some() {
            // Cannot fail at frame 0 of a file that just played.
            let _ = self.reposition(0);
        }
    }

    /// Move the decoder and the output to `frame`, dropping buffered audio.
    fn reposition(&mut self, frame: u64) -> Result<(), DecodeError> {
        let Some(track) = self.track.as_mut() else {
            return Ok(());
        };
        track.decoder.seek_frames(frame)?;
        track.converter.reset();
        track.pending.clear();
        track.pending_off = 0;
        track.dsp_off = 0;
        track.gain_applied = None;
        track.eof = false;
        track.base_frame = track.decoder.position_frames();
        track.start_at = 0;
        track.end_at = None;
        self.written_total = 0;
        // What the filters remember belongs to audio that no longer plays.
        self.eq.reset();
        if let Some(stream) = &self.stream {
            stream.flush();
        }
        // The queued track's pre-decoded audio was for after the old position.
        if let Some(next) = self.next.as_mut() {
            if next.restart().is_err() {
                eprintln!("engine :: could not rewind the queued track, dropping it");
                self.next = None;
            }
        }
        Ok(())
    }

    fn seek(&mut self, id: Option<u64>, position_ms: u64) {
        let Some(track) = self.track.as_ref() else {
            self.fail(id, ErrorCode::BadRequest, "no track loaded");
            return;
        };
        let frame = position_ms * u64::from(track.info.sample_rate) / 1000;
        if !self.ensure_stream(id) {
            return;
        }
        match self.reposition(frame) {
            Ok(()) => {
                self.ack(id);
                self.emit_position();
            }
            Err(e) => self.fail(id, ErrorCode::DecodeFailed, e.to_string()),
        }
    }

    fn set_output(
        &mut self,
        id: Option<u64>,
        device: Option<String>,
        mode: OutputMode,
        bit_perfect: bool,
        dop: bool,
    ) {
        if let Some(wanted) = &device {
            let known = self
                .sink
                .devices()
                .map(|list| list.iter().any(|d| &d.id == wanted))
                .unwrap_or(false);
            if !known {
                self.fail(
                    id,
                    ErrorCode::DeviceFailed,
                    format!("output device not found: {wanted}"),
                );
                return;
            }
        }
        self.device = device;
        self.mode = mode;
        self.bit_perfect = bit_perfect;
        self.dop = dop;
        if self.track.is_none() {
            // Nothing to carry on with. Drop any idle stream so the next load
            // opens the device the new way instead of reusing the old one.
            self.stream = None;
        }

        if !self.reopen_current(id) {
            return;
        }
        self.ack(id);
    }

    /// Reopen the output for the loaded track and carry on from where it was
    /// (a new device or mode, or a device that was lost). Errors are reported
    /// against `id`; returns false if the output could not be restored.
    fn reopen_current(&mut self, id: Option<u64>) -> bool {
        if self.track.is_some() {
            let resume_at = self.current_frame();
            self.mute_before_close();
            self.stream = None;
            let Some(mut track) = self.track.take() else {
                return true;
            };
            let old_rate = u64::from(track.info.sample_rate);
            let opened = self.open_for(&mut track.decoder);
            // Entering or leaving DoP changes what a frame is.
            track.refresh_info();
            let resume_at = resume_at * u64::from(track.info.sample_rate) / old_rate;
            let track_info = track.info.clone();
            self.track = Some(track);
            if let Err(e) = opened {
                self.set_state(State::Stopped);
                self.fail(id, ErrorCode::DeviceFailed, e.to_string());
                return false;
            }
            // The new device may run a different format: convert for it.
            let converter = self.make_converter(&track_info);
            match (converter, self.track.as_mut()) {
                (Ok(c), Some(t)) => t.converter = c,
                (Err(e), _) => {
                    self.set_state(State::Stopped);
                    self.fail(id, ErrorCode::DeviceFailed, e);
                    return false;
                }
                _ => {}
            }
            // The queued track converts to the device format too.
            if let Some(mut next) = self.next.take() {
                next.reopen = !self.fits_stream(&mut next.decoder);
                next.refresh_info();
                if let Ok(c) = self.make_converter(&next.info) {
                    next.converter = c;
                    self.next = Some(next);
                }
            }
            if let Err(e) = self.reposition(resume_at) {
                self.fail(id, ErrorCode::DecodeFailed, e.to_string());
                return false;
            }
            if let Some(stream) = &self.stream {
                stream.set_playing(self.state == State::Playing);
            }
        }
        true
    }

    /// If the backend says the device is lost (unplugged, driver reset),
    /// reopen on the same device, or on the default if it is gone.
    fn check_output(&mut self) {
        if !self.stream.as_ref().is_some_and(|s| s.has_failed()) {
            return;
        }
        eprintln!("engine :: output device lost, reopening");
        if self.track.is_none() {
            self.stream = None;
            return;
        }
        // A device that fails again at once is not coming back.
        let too_soon = self
            .last_recovery
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
        self.last_recovery = Some(Instant::now());
        if too_soon {
            self.stream = None;
            self.set_state(State::Stopped);
            self.fail(
                None,
                ErrorCode::DeviceFailed,
                "the output device keeps failing",
            );
            return;
        }
        // Exclusive mode may be refused now (another program took the device);
        // open_stream then plays in shared mode and output_info says so.
        self.reopen_current(None);
    }

    /// Position in frames: where the last seek landed plus what the device played.
    fn current_frame(&self) -> u64 {
        match (&self.track, &self.stream) {
            (Some(t), Some(s)) => {
                // frames_played counts device frames since the last flush, across
                // both tracks; positions are in this track's file frames.
                let into_track = s.frames_played().saturating_sub(t.start_at);
                let played = u128::from(into_track) * u128::from(t.info.sample_rate)
                    / u128::from(s.format().sample_rate);
                let pos = t.base_frame + played as u64;
                t.info.total_frames.map_or(pos, |total| pos.min(total))
            }
            (Some(t), None) => t.base_frame,
            _ => 0,
        }
    }

    /// The spectrum of what the device is playing now, if asked for and due.
    /// The level is that of the file after ReplayGain and the equaliser; the
    /// volume, applied at the device, is left out.
    fn emit_spectrum(&mut self) {
        if self.spectrum_bands == 0 || self.last_spectrum_at.elapsed() < SPECTRUM_EVERY {
            return;
        }
        let Some(stream) = self.stream.as_ref().filter(|s| !s.is_dop()) else {
            return;
        };
        if !stream.flush_done() {
            return;
        }
        let Some(window) = self.tap.window(stream.frames_played()) else {
            return;
        };
        self.last_spectrum_at = Instant::now();
        let bands = spectrum::bands(&window, stream.format().sample_rate, self.spectrum_bands);
        self.emit(Event::Spectrum { bands });
    }

    fn emit_position(&self) {
        let Some(track) = &self.track else { return };
        let rate = u64::from(track.info.sample_rate);
        self.emit(Event::Position {
            position_ms: self.current_frame() * 1000 / rate,
            duration_ms: track.info.duration_ms().unwrap_or(0),
        });
    }

    /// One pass of work while playing: top up the ring, detect the end,
    /// report position.
    fn tick(&mut self) {
        if let Err(e) = self.fill() {
            self.set_state(State::Stopped);
            self.fail(None, ErrorCode::DecodeFailed, e.to_string());
            return;
        }
        self.prebuffer_next();
        self.promote_next();
        self.reopen_for_next();

        if self.reached_end() {
            self.stop_and_rewind();
            self.emit(Event::Ended);
            return;
        }

        self.emit_spectrum();

        if self.last_position_at.elapsed() >= POSITION_EVERY {
            self.last_position_at = Instant::now();
            self.emit_position();
            if let Some(stream) = &self.stream {
                let underruns = stream.underruns();
                if underruns > self.reported_underruns {
                    eprintln!(
                        "engine :: output underrun ({} total, buffered latency {:?})",
                        underruns,
                        stream.latency()
                    );
                    self.reported_underruns = underruns;
                }
            }
        }
    }

    /// Keep the ring fed: the current track first, then the queued one, so the
    /// join needs no pause.
    fn fill(&mut self) -> Result<(), DecodeError> {
        let Player {
            track,
            next,
            stream,
            written_total,
            eq,
            replaygain,
            bit_perfect_stream,
            tap,
            ..
        } = self;
        let (Some(current), Some(stream)) = (track.as_mut(), stream.as_mut()) else {
            return Ok(());
        };
        // A flush is asked for here and carried out by the output side on its
        // next pull. Anything written before that would be thrown away with
        // the old audio while still being counted as written.
        if !stream.flush_done() {
            return Ok(());
        }
        if current.end_at.is_none() {
            let bypass = *bit_perfect_stream
                && current.converter.is_passthrough()
                && !current.info.converted;
            if let Feed::RingFull =
                feed(current, stream, eq, *replaygain, bypass, written_total, tap)?
            {
                return Ok(());
            }
        }
        let join = current.end_at.unwrap_or(*written_total);
        match next.as_mut() {
            Some(queued) if queued.end_at.is_none() && !queued.reopen => {
                queued.start_at = join;
                let bypass = *bit_perfect_stream
                    && queued.converter.is_passthrough()
                    && !queued.info.converted;
                if let Feed::RingFull =
                    feed(queued, stream, eq, *replaygain, bypass, written_total, tap)?
                {
                    return Ok(());
                }
                stream.finish();
            }
            Some(_) => stream.finish(),
            None => stream.finish(),
        }
        Ok(())
    }

    /// Decode the queued track ahead of time, a little per tick, while the
    /// current one is still being written.
    fn prebuffer_next(&mut self) {
        let (Some(current), Some(queued), Some(stream)) = (
            self.track.as_ref(),
            self.next.as_mut(),
            self.stream.as_ref(),
        ) else {
            return;
        };
        if current.end_at.is_some() || queued.eof {
            return;
        }
        // A track waiting for its own stream is decoded once that is open.
        if queued.reopen {
            return;
        }
        let format = stream.format();
        let target = (PREBUFFER.as_secs_f64() * f64::from(format.sample_rate)) as usize
            * usize::from(format.channels);
        for _ in 0..PREBUFFER_PACKETS_PER_TICK {
            if queued.pending.len() - queued.pending_off >= target || queued.eof {
                return;
            }
            if let Err(e) = queued.decode_more() {
                // The current track still plays; the queued one is dropped and the
                // app sees `ended` instead of a hand-off.
                eprintln!("engine :: queued track failed to decode, dropping it: {e}");
                self.next = None;
                return;
            }
        }
    }

    /// When the device has played the last frame of the current track and a
    /// queued one follows, the queued one becomes the current track.
    fn promote_next(&mut self) {
        let (Some(current), Some(stream)) = (self.track.as_ref(), self.stream.as_ref()) else {
            return;
        };
        let Some(end) = current.end_at else { return };
        if self.next.as_ref().is_none_or(|n| n.reopen)
            || !stream.flush_done()
            || stream.frames_played() < end
        {
            return;
        }
        self.track = self.next.take();
        if let Some(track) = &self.track {
            self.emit(Event::TrackChanged {
                path: track.path.clone(),
            });
        }
        self.last_position_at = Instant::now();
        self.emit_position();
    }

    fn set_next(
        &mut self,
        id: Option<u64>,
        path: Option<String>,
        replay_gain: Option<ReplayGainValues>,
        cue: Option<CueRange>,
    ) {
        let Some(path) = path else {
            self.next = None;
            self.ack(id);
            return;
        };
        if self.track.is_some() && !self.ensure_stream(id) {
            return;
        }
        if self.track.is_none() || self.stream.is_none() {
            self.fail(id, ErrorCode::BadRequest, "no track loaded");
            return;
        }
        let mut decoder = match open_track(&path, cue) {
            Ok(d) => d,
            Err(e) => {
                let code = match e {
                    DecodeError::NotFound(_) => ErrorCode::FileNotFound,
                    DecodeError::Unsupported(_) => ErrorCode::UnsupportedFormat,
                    DecodeError::Failed(_) => ErrorCode::DecodeFailed,
                };
                self.fail(id, code, e.to_string());
                return;
            }
        };
        // Whatever the file's format, the stream stays as it is and the queued
        // track is converted to it: a format change needs no reopen. DoP is
        // the exception, as nothing can be converted into or out of it.
        let reopen = !self.fits_stream(&mut decoder);
        let converter = match self.make_converter(decoder.info()) {
            Ok(c) => c,
            Err(e) => {
                self.fail(id, ErrorCode::DeviceFailed, e);
                return;
            }
        };
        let mut queued = Loaded::new(path, decoder, converter, replay_gain);
        queued.reopen = reopen;
        self.next = Some(queued);
        self.ack(id);
    }

    /// Whether a queued decoder can join the open stream, putting it into DoP
    /// if the stream is. When it cannot, it is left as it would be opened.
    fn fits_stream(&self, decoder: &mut Decoder) -> bool {
        let dop_stream = self.stream.as_ref().is_some_and(|s| s.is_dop());
        if dop_stream {
            let same = |d: &Decoder| Some(format_of(d.info())) == self.stream_request;
            return decoder.set_dop(true) && same(decoder);
        }
        decoder.set_dop(false);
        true
    }

    /// Hand over to a queued track that needs the device opened afresh, once
    /// the current one has played out.
    fn reopen_for_next(&mut self) {
        let done = match (&self.track, &self.next, &self.stream) {
            (Some(t), Some(n), Some(s)) => {
                n.reopen && s.flush_done() && t.end_at.is_some_and(|end| s.frames_played() >= end)
            }
            _ => false,
        };
        if !done {
            return;
        }
        let Some(mut next) = self.next.take() else {
            return;
        };
        self.mute_before_close();
        self.stream = None;
        self.written_total = 0;
        let opened = self.open_for(&mut next.decoder);
        next.refresh_info();
        next.reopen = false;
        let converter = opened
            .map_err(|e| e.to_string())
            .and_then(|()| self.make_converter(&next.info));
        match converter {
            Ok(c) => next.converter = c,
            Err(e) => {
                self.track = None;
                self.set_state(State::Stopped);
                self.fail(None, ErrorCode::DeviceFailed, e);
                return;
            }
        }
        let path = next.path.clone();
        self.track = Some(next);
        if let Some(stream) = &self.stream {
            stream.set_playing(true);
        }
        self.emit(Event::TrackChanged { path });
        self.last_position_at = Instant::now();
        self.emit_position();
    }

    /// True once the device has played everything, with nothing queued after it.
    fn reached_end(&self) -> bool {
        match (&self.track, &self.stream) {
            (Some(t), Some(s)) => {
                self.next.is_none()
                    && s.flush_done()
                    && t.end_at.is_some_and(|end| s.frames_played() >= end)
            }
            _ => false,
        }
    }
}
