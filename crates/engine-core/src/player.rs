//! The player thread: owns the decoder and the output stream.
//!
//! Commands arrive over a channel; this thread answers each one with events on
//! the event channel. While playing it keeps the output ring buffer fed and
//! reports position from frames the device actually took, never from the
//! decoder's read position.

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use echovault_output::{AudioSink, OutputStream, SinkError, StreamFormat};
use echovault_protocol::{DeviceInfo, ErrorCode, Event};

use crate::convert::Converter;
use crate::decoder::{DecodeError, Decoder, TrackInfo};

pub type SinkFactory = Box<dyn FnOnce() -> Box<dyn AudioSink> + Send>;

/// A request already split from its `id`; replies carry the id back.
pub enum Msg {
    Load {
        id: Option<u64>,
        path: String,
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
    SetVolume {
        id: Option<u64>,
        volume: f32,
    },
    ListDevices {
        id: Option<u64>,
    },
    SetDevice {
        id: Option<u64>,
        device: Option<String>,
    },
    Shutdown {
        id: Option<u64>,
    },
}

const POSITION_EVERY: Duration = Duration::from_millis(100);
const TICK_WHILE_PLAYING: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Stopped,
    Paused,
    Playing,
}

struct Loaded {
    decoder: Decoder,
    info: TrackInfo,
    /// File format to device format (channels, sample rate); a no-op when equal.
    converter: Converter,
    /// One decoded packet in the file's format, before conversion.
    raw: Vec<f32>,
    /// Converted samples (device format) not yet accepted by the ring, from `pending_off`.
    pending: Vec<f32>,
    pending_off: usize,
    /// The decoder has no more packets.
    eof: bool,
    /// Frame index that corresponds to `frames_played() == 0` (the last seek).
    base_frame: u64,
    /// Frames (device rate) handed to the ring since the last flush.
    written_frames: u64,
}

struct Player {
    sink: Box<dyn AudioSink>,
    device: Option<String>,
    stream: Option<OutputStream>,
    /// The format the stream was opened for; the device may run another.
    stream_request: Option<StreamFormat>,
    track: Option<Loaded>,
    state: State,
    volume: f32,
    events: Sender<Event>,
    last_position_at: Instant,
    reported_underruns: u64,
}

/// v^3 approximates perceived loudness so the slider feels even.
fn volume_to_gain(volume: f32) -> f32 {
    volume * volume * volume
}

pub fn run(factory: SinkFactory, rx: Receiver<Msg>, events: Sender<Event>) {
    let mut player = Player {
        sink: factory(),
        device: None,
        stream: None,
        stream_request: None,
        track: None,
        state: State::Stopped,
        volume: 0.5,
        events,
        last_position_at: Instant::now(),
        reported_underruns: 0,
    };

    loop {
        let msg = if player.state == State::Playing {
            match rx.recv_timeout(TICK_WHILE_PLAYING) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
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
            Msg::Load { id, path } => self.load(id, &path),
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
            Msg::SetVolume { id, volume } => {
                self.volume = volume.clamp(0.0, 1.0);
                if let Some(stream) = &self.stream {
                    stream.set_gain(volume_to_gain(self.volume));
                }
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
                        })
                        .collect(),
                }),
                Err(e) => self.fail(id, ErrorCode::DeviceFailed, e.to_string()),
            },
            Msg::SetDevice { id, device } => self.set_device(id, device),
            Msg::Shutdown { id } => {
                self.stream = None;
                self.ack(id);
                return true;
            }
        }
        false
    }

    fn set_state(&mut self, state: State) {
        self.state = state;
        if let Some(stream) = &self.stream {
            stream.set_playing(state == State::Playing);
        }
        if state == State::Playing {
            self.last_position_at = Instant::now();
        }
    }

    fn open_stream(&mut self, format: StreamFormat) -> Result<(), SinkError> {
        let stream = match self.sink.open(format, self.device.as_deref()) {
            Ok(s) => s,
            // The chosen device vanished (unplugged): carry on with the default.
            Err(SinkError::DeviceNotFound(id)) if self.device.is_some() => {
                eprintln!("engine :: output device {id} is gone, using the default");
                self.device = None;
                self.sink.open(format, None)?
            }
            Err(e) => return Err(e),
        };
        stream.set_gain(volume_to_gain(self.volume));
        if stream.format() != format {
            eprintln!(
                "engine :: device runs {} Hz x{}, file is {} Hz x{}: converting",
                stream.format().sample_rate,
                stream.format().channels,
                format.sample_rate,
                format.channels
            );
        }
        self.stream = Some(stream);
        self.stream_request = Some(format);
        self.reported_underruns = 0;
        Ok(())
    }

    /// A converter from the file's format to whatever the open stream runs.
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

    fn load(&mut self, id: Option<u64>, path: &str) {
        self.set_state(State::Stopped);
        self.track = None;

        let decoder = match Decoder::open(Path::new(path)) {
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
        let info = decoder.info().clone();
        let format = StreamFormat {
            sample_rate: info.sample_rate,
            channels: info.channels,
        };

        let reusable = self.stream.is_some() && self.stream_request == Some(format);
        if reusable {
            if let Some(stream) = &self.stream {
                stream.flush();
            }
        } else {
            self.stream = None;
            if let Err(e) = self.open_stream(format) {
                self.fail(id, ErrorCode::DeviceFailed, e.to_string());
                return;
            }
        }

        let converter = match self.make_converter(&info) {
            Ok(c) => c,
            Err(e) => {
                self.fail(id, ErrorCode::DeviceFailed, e);
                return;
            }
        };

        self.track = Some(Loaded {
            decoder,
            info,
            converter,
            raw: Vec::new(),
            pending: Vec::new(),
            pending_off: 0,
            eof: false,
            base_frame: 0,
            written_frames: 0,
        });
        self.ack(id);
        self.emit(Event::TrackChanged {
            path: path.to_string(),
        });
    }

    fn play(&mut self, id: Option<u64>) {
        if self.track.is_none() {
            self.fail(id, ErrorCode::BadRequest, "no track loaded");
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
        track.eof = false;
        track.base_frame = track.decoder.position_frames();
        track.written_frames = 0;
        if let Some(stream) = &self.stream {
            stream.flush();
        }
        Ok(())
    }

    fn seek(&mut self, id: Option<u64>, position_ms: u64) {
        let Some(track) = self.track.as_ref() else {
            self.fail(id, ErrorCode::BadRequest, "no track loaded");
            return;
        };
        let frame = position_ms * u64::from(track.info.sample_rate) / 1000;
        match self.reposition(frame) {
            Ok(()) => {
                self.ack(id);
                self.emit_position();
            }
            Err(e) => self.fail(id, ErrorCode::DecodeFailed, e.to_string()),
        }
    }

    fn set_device(&mut self, id: Option<u64>, device: Option<String>) {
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

        // Reopen on the new device and carry on from where we were.
        if let Some(track) = self.track.as_ref() {
            let track_info = track.info.clone();
            let format = StreamFormat {
                sample_rate: track_info.sample_rate,
                channels: track_info.channels,
            };
            let resume_at = self.current_frame();
            self.stream = None;
            if let Err(e) = self.open_stream(format) {
                self.set_state(State::Stopped);
                self.fail(id, ErrorCode::DeviceFailed, e.to_string());
                return;
            }
            // The new device may run a different format: convert for it.
            let converter = self.make_converter(&track_info);
            match (converter, self.track.as_mut()) {
                (Ok(c), Some(t)) => t.converter = c,
                (Err(e), _) => {
                    self.set_state(State::Stopped);
                    self.fail(id, ErrorCode::DeviceFailed, e);
                    return;
                }
                _ => {}
            }
            if let Err(e) = self.reposition(resume_at) {
                self.fail(id, ErrorCode::DecodeFailed, e.to_string());
                return;
            }
            if let Some(stream) = &self.stream {
                stream.set_playing(self.state == State::Playing);
            }
        }
        self.ack(id);
    }

    /// Position in frames: where the last seek landed plus what the device played.
    fn current_frame(&self) -> u64 {
        match (&self.track, &self.stream) {
            (Some(t), Some(s)) => {
                // frames_played counts device frames; positions are in file frames.
                let played = u128::from(s.frames_played()) * u128::from(t.info.sample_rate)
                    / u128::from(s.format().sample_rate);
                let pos = t.base_frame + played as u64;
                t.info.total_frames.map_or(pos, |total| pos.min(total))
            }
            (Some(t), None) => t.base_frame,
            _ => 0,
        }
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

        if self.reached_end() {
            self.stop_and_rewind();
            self.emit(Event::Ended);
            return;
        }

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

    /// Decode into the ring until it is full or the file ends.
    fn fill(&mut self) -> Result<(), DecodeError> {
        let (Some(track), Some(stream)) = (self.track.as_mut(), self.stream.as_mut()) else {
            return Ok(());
        };
        // A flush is asked for here and carried out by the output side on its
        // next pull. Anything written before that would be thrown away with
        // the old audio while still being counted as written.
        if !stream.flush_done() {
            return Ok(());
        }
        // Frames are counted in the device's format, which is what the ring holds.
        let channels = usize::from(stream.format().channels);
        loop {
            if track.pending_off < track.pending.len() {
                let taken = stream.write(&track.pending[track.pending_off..]);
                track.pending_off += taken;
                track.written_frames += (taken / channels) as u64;
                if track.pending_off < track.pending.len() {
                    return Ok(()); // ring is full; try again next tick
                }
            }
            track.pending.clear();
            track.pending_off = 0;

            if track.eof {
                stream.finish();
                return Ok(());
            }
            track.raw.clear();
            let convert_failed = |e: String| DecodeError::Failed(format!("format conversion: {e}"));
            if track.decoder.read(&mut track.raw)?.is_some() {
                track
                    .converter
                    .process(&track.raw, &mut track.pending)
                    .map_err(convert_failed)?;
            } else {
                track.eof = true;
                track
                    .converter
                    .finish(&mut track.pending)
                    .map_err(convert_failed)?;
            }
        }
    }

    /// True once the device has played everything the file contained.
    fn reached_end(&self) -> bool {
        match (&self.track, &self.stream) {
            (Some(t), Some(s)) => {
                t.eof
                    && t.pending_off >= t.pending.len()
                    && s.flush_done()
                    && s.frames_played() >= t.written_frames
            }
            _ => false,
        }
    }
}
