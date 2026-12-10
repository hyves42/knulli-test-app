mod synth;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use midir::MidiInput;
use midly::stream::MidiStream;
use midly::live::LiveEvent;
use midly::MidiMessage;
use sdl2::event::Event;
use sdl2::pixels::Color;
use std::collections::VecDeque;
use std::io::{Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u32 = 44100;

#[derive(Clone, Copy)]
enum MidiEvent {
    Note {
        key: u8,
        vel: u8,
        on: bool,
        when: Instant,
    },
    Program {
        program: u8,
        when: Instant,
    },
    Bend {
        value: u16,
        when: Instant,
    },
    Cc {
        number: u8,
        value: u8,
        when: Instant,
    },
}

impl MidiEvent {
    fn when(&self) -> Instant {
        match self {
            MidiEvent::Note { when, .. }
            | MidiEvent::Program { when, .. }
            | MidiEvent::Bend { when, .. }
            | MidiEvent::Cc { when, .. } => *when,
        }
    }
}

struct TsCalib {
    first: Option<(u64, Instant)>,
}

impl TsCalib {
    fn new() -> Self {
        Self { first: None }
    }

    // Converts a midir µs timestamp (origin fixed per connection, otherwise
    // unspecified) into an Instant by anchoring the origin on the first call.
    fn to_instant(&mut self, ts: u64, now: Instant) -> Instant {
        match self.first {
            Some((ts0, inst0)) => inst0 + Duration::from_micros(ts.saturating_sub(ts0)),
            None => {
                self.first = Some((ts, now));
                now
            }
        }
    }
}

struct Recorder {
    file: std::fs::File,
    frames: u64,
    rate: u32,
    channels: u16,
    path: String,
}

impl Recorder {
    // 44-byte WAV header, 32-bit IEEE float, placeholder sizes patched on drop.
    fn open(path: &str, rate: u32, channels: u16) -> std::io::Result<Self> {
        let mut file = std::fs::File::create(path)?;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVE");
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * channels as u32 * 4).to_le_bytes());
        h.extend_from_slice(&(channels * 4).to_le_bytes());
        h.extend_from_slice(&32u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes());
        file.write_all(&h)?;
        Ok(Self {
            file,
            frames: 0,
            rate,
            channels,
            path: path.to_string(),
        })
    }
}

struct AudioBridge {
    engine: synth::SynthEngine,
    pending: VecDeque<MidiEvent>,
    g: u64,
    scratch: Vec<f32>,
    rec: Option<Recorder>,
    rec_buf: Vec<u8>,
}

impl AudioBridge {
    fn new(rate: u32, channels: u16, record: Option<String>) -> Self {
        let mut rec = None;
        if let Some(path) = record {
            match Recorder::open(&path, rate, channels) {
                Ok(r) => {
                    println!("Audio: recording engine output to {}", path);
                    rec = Some(r);
                }
                Err(e) => eprintln!("Audio: cannot open recording file '{}': {}", path, e),
            }
        }
        Self {
            engine: synth::SynthEngine::new(rate as f32),
            pending: VecDeque::new(),
            g: 0,
            scratch: Vec::new(),
            rec,
            rec_buf: Vec::new(),
        }
    }

}

impl Drop for AudioBridge {
    fn drop(&mut self) {
        if let Some(rec) = self.rec.take() {
            let bytes = rec.frames * rec.channels as u64 * 4;
            let mut file = rec.file;
            let ok = file
                .seek(SeekFrom::Start(4))
                .and_then(|_| file.write_all(&((36 + bytes) as u32).to_le_bytes()))
                .and_then(|_| file.seek(SeekFrom::Start(40)))
                .and_then(|_| file.write_all(&(bytes as u32).to_le_bytes()))
                .and_then(|_| file.flush())
                .is_ok();
            if ok {
                println!(
                    "Audio: recorded {} frames ({} s) to {}",
                    rec.frames,
                    rec.frames as f64 / rec.rate as f64,
                    rec.path
                );
            } else {
                eprintln!(
                    "Audio: could not finalize WAV header for {} (data is recoverable as raw f32le)",
                    rec.path
                );
            }
        }
    }
}

// Append the final engine output (post soft-clip) as interleaved f32.
fn record_into(rec: &mut Option<Recorder>, buf: &mut Vec<u8>, samples: &[f32]) {
    if rec.is_none() {
        return;
    }
    let n = samples.len();
    let ch = rec.as_ref().unwrap().channels as usize;
    buf.clear();
    buf.reserve(n * ch * 4);
    for &s in samples {
        for _ in 0..ch {
            buf.extend_from_slice(&s.to_le_bytes());
        }
    }
    match rec.as_mut().unwrap().file.write_all(buf) {
        Ok(()) => rec.as_mut().unwrap().frames += n as u64,
        Err(e) => {
            eprintln!("Audio: recording write failed: {}; stopping recording", e);
            *rec = None;
        }
    }
}

impl AudioBridge {
    // Sample offset of `when` inside the buffer that starts playing at `now + l_ns`,
    // or None if the event belongs to a later buffer.
    fn offset_for(when: Instant, now: Instant, l_ns: i128, rate: u32, n: usize) -> Option<usize> {
        let dt_ns = when.saturating_duration_since(now).as_nanos() as i128 - l_ns;
        if dt_ns < 0 {
            return Some(0);
        }
        let o = (dt_ns * rate as i128 / 1_000_000_000) as usize;
        if o < n {
            Some(o)
        } else {
            None
        }
    }

    fn begin_buffer(
        &mut self,
        n: usize,
        now: Instant,
        l_ns: i128,
        rate: u32,
        queue: &Mutex<VecDeque<MidiEvent>>,
    ) {
        let mut q = queue.lock().unwrap();
        self.pending.append(&mut std::mem::take(&mut *q));
        drop(q);
        let mut i = 0;
        while i < self.pending.len() {
            match Self::offset_for(self.pending[i].when(), now, l_ns, rate, n) {
                Some(o) => {
                    let ev = self.pending.remove(i).unwrap();
                    self.apply(ev, o);
                }
                None => i += 1,
            }
        }
    }

    fn apply(&mut self, ev: MidiEvent, offset: usize) {
        let f = self.g + offset as u64;
        match ev {
            MidiEvent::Note { key, vel, on, .. } => {
                // A note event supersedes any earlier pending note-on for the
                // same key (both an on replacing it and an off cancelling it).
                self.pending
                    .retain(|p| !matches!(p, MidiEvent::Note { key: k, on: true, .. } if *k == key));
                if on {
                    self.engine.note_on(key, vel, f);
                } else {
                    self.engine.note_off(key, f);
                }
            }
            MidiEvent::Program { program, .. } => self.engine.set_waveform(program.into()),
            MidiEvent::Bend { value, .. } => self.engine.set_bend(value, f),
            MidiEvent::Cc { number, value, .. } => self.apply_cc(number, value),
        }
    }

    /// Map an ADSR control change (CC 100-103) to the engine. Times scale
    /// 0..127 -> 0..2 s; sustain scales 0..127 -> 0..1.
    fn apply_cc(&mut self, number: u8, value: u8) {
        let v = value as f32 / 127.0;
        match number {
            100 => self.engine.set_attack(v * 2.0),
            101 => self.engine.set_decay(v * 2.0),
            102 => self.engine.set_sustain(v),
            103 => self.engine.set_release(v * 2.0),
            _ => {}
        }
    }

    fn end_buffer(&mut self, n: usize) {
        self.g += n as u64;
    }
}

fn audio_step<S>(
    buf: &mut [S],
    info: &cpal::OutputCallbackInfo,
    bridge: &mut AudioBridge,
    rate: u32,
    queue: &Mutex<VecDeque<MidiEvent>>,
) where
    S: cpal::SizedSample + cpal::FromSample<f32>,
{
    let now = Instant::now();
    let ts = info.timestamp();
    // Lead time: how far ahead of this callback the buffer plays. Measured
    // between the two StreamInstants (same clock); mixing Instant with the
    // ALSA clock was off by the stream-build duration on slow devices.
    let l_ns = ts.playback.saturating_duration_since(ts.callback).as_nanos() as i128;
    let n = buf.len();
    bridge.begin_buffer(n, now, l_ns, rate, queue);
    if bridge.scratch.len() < n {
        bridge.scratch.resize(n, 0.0);
    }
    bridge.engine.render(&mut bridge.scratch[..n]);
    record_into(&mut bridge.rec, &mut bridge.rec_buf, &bridge.scratch[..n]);
    for (slot, s) in buf.iter_mut().zip(&bridge.scratch[..n]) {
        *slot = S::from_sample(*s);
    }
    bridge.end_buffer(n);
}

// Rate-limits the stream error log: repeats of the same message within one
// second are suppressed (ALSA xrun recovery can report the same error every
// poll cycle otherwise).
fn deduped_error_printer() -> impl FnMut(cpal::Error) + Send + 'static {
    let mut last_msg = String::new();
    let mut last_time = Instant::now();
    move |e: cpal::Error| {
        let msg = e.to_string();
        let now = Instant::now();
        if msg == last_msg && now.duration_since(last_time) < Duration::from_secs(1) {
            return;
        }
        last_msg = msg;
        last_time = now;
        eprintln!("Audio: stream error: {}", e);
    }
}

fn init_audio(queue: Arc<Mutex<VecDeque<MidiEvent>>>, record: Option<String>) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = match host.default_output_device() {
        Some(device) => device,
        None => {
            eprintln!("Audio: no default output device found");
            return None;
        }
    };
    let config = match device.default_output_config() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Audio: failed to read output config: {}", e);
            return None;
        }
    };
    let rate = RATE;
    let mut cfg = config.config();
    cfg.sample_rate = rate;
    cfg.buffer_size = cpal::BufferSize::Default;

    println!(
        "Audio: default output device '{}' ({} channels, {} Hz); IFFT additive synth (default square, program change 0/1/2 = sine/square/triangle)",
        device,
        config.channels(),
        rate
    );

    // Startup chime routed through the same event path as MIDI: sine (program
    // 0) C4 for one second.
    let t0 = Instant::now();
    {
        let mut q = queue.lock().unwrap();
        q.push_back(MidiEvent::Program {
            program: 0,
            when: t0,
        });
        q.push_back(MidiEvent::Note {
            key: 60,
            vel: 100,
            on: true,
            when: t0,
        });
        q.push_back(MidiEvent::Note {
            key: 60,
            vel: 0,
            on: false,
            when: t0 + Duration::from_secs(1),
        });
    }

    let stream = match config.sample_format() {
        SampleFormat::F32 => {
            eprintln!("Audio: stream format F32");
            let mut bridge = AudioBridge::new(rate, config.channels(), record.clone());
            device.build_output_stream(
                cfg,
                move |buf: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    audio_step(buf, info, &mut bridge, rate, &queue)
                },
                deduped_error_printer(),
                None,
            )
        }
        SampleFormat::I16 => {
            eprintln!("Audio: stream format I16");
            let mut bridge = AudioBridge::new(rate, config.channels(), record);
            device.build_output_stream(
                cfg,
                move |buf: &mut [i16], info: &cpal::OutputCallbackInfo| {
                    audio_step(buf, info, &mut bridge, rate, &queue)
                },
                deduped_error_printer(),
                None,
            )
        }
        format => {
            eprintln!("Audio: unsupported sample format {}", format);
            return None;
        }
    };
    match stream {
        Ok(stream) => {
            if let Err(e) = stream.play() {
                eprintln!("Audio: failed to start stream: {}", e);
                return None;
            }
            Some(stream)
        }
        Err(e) => {
            eprintln!("Audio: failed to build output stream: {}", e);
            None
        }
    }
}

fn describe_message(msg: &MidiMessage) -> String {
    match msg {
        MidiMessage::NoteOff { key, vel } => format!("note_off key={} vel={}", key, vel),
        MidiMessage::NoteOn { key, vel } => format!("note_on key={} vel={}", key, vel),
        MidiMessage::Aftertouch { key, vel } => format!("aftertouch key={} vel={}", key, vel),
        MidiMessage::Controller {
            controller,
            value,
        } => format!("controller c={} v={}", controller, value),
        MidiMessage::ProgramChange { program } => format!("program_change p={}", program),
        MidiMessage::ChannelAftertouch { vel } => format!("channel_aftertouch vel={}", vel),
        MidiMessage::PitchBend { bend } => format!("pitch_bend={:?}", bend),
    }
}

fn init_midi(queue: Arc<Mutex<VecDeque<MidiEvent>>>) -> Option<Vec<midir::MidiInputConnection<MidiStream>>> {
    let input = match MidiInput::new("knulli-test-app") {
        Ok(input) => input,
        Err(e) => {
            eprintln!("MIDI: init failed: {}", e);
            return None;
        }
    };

    let ports = input.ports();
    for port in &ports {
        let name = input
            .port_name(port)
            .unwrap_or_else(|_| "<unknown>".to_string());
        println!("MIDI: input port: {} ({})", name, port.id());
    }
    if ports.is_empty() {
        eprintln!("MIDI: no input ports found");
        return None;
    }

    // connect() consumes the MidiInput and moves its seq client into the
    // handler thread, so each source port needs its own MidiInput.
    let mut connections = Vec::new();
    for port in &ports {
        let name = input
            .port_name(port)
            .unwrap_or_else(|_| "<unknown>".to_string());
        let input = match MidiInput::new("knulli-test-app") {
            Ok(input) => input,
            Err(e) => {
                eprintln!("MIDI: init failed for {}: {}", name, e);
                continue;
            }
        };
        let mut calib = TsCalib::new();
        let q = queue.clone();
        match input.connect(
            port,
            &name,
            move |ts, bytes, stream| {
                stream.feed(bytes, |event| match event {
                    LiveEvent::Midi {
                        channel,
                        message,
                    } => {
                        println!("MIDI: ch{} {}", channel, describe_message(&message));
                        let when = calib.to_instant(ts, Instant::now());
                        match &message {
                            MidiMessage::NoteOn { key, vel } => {
                                let (key, vel) = (u8::from(*key), u8::from(*vel));
                                q.lock().unwrap().push_back(MidiEvent::Note {
                                    key:50+key,
                                    vel,
                                    on: true,
                                    when,
                                });
                            }
                            MidiMessage::NoteOff { key, .. } => {
                                q.lock().unwrap().push_back(MidiEvent::Note {
                                    key: 50+u8::from(*key),
                                    vel: 0,
                                    on: false,
                                    when,
                                });
                            }
                            MidiMessage::ProgramChange { program } => {
                                q.lock().unwrap().push_back(MidiEvent::Program {
                                    program: u8::from(*program),
                                    when,
                                });
                            }
                            MidiMessage::PitchBend { bend } => {
                                q.lock().unwrap().push_back(MidiEvent::Bend {
                                    value: u16::from(bend.0),
                                    when,
                                });
                            }
                            MidiMessage::Controller {
                                controller,
                                value,
                            } => {
                                q.lock().unwrap().push_back(MidiEvent::Cc {
                                    number: u8::from(*controller),
                                    value: u8::from(*value),
                                    when,
                                });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                });
            },
            MidiStream::new(),
        ) {
            Ok(connection) => connections.push(connection),
            Err(e) => eprintln!("MIDI: connect to {} failed: {}", name, e),
        }
    }

    if connections.is_empty() {
        eprintln!("MIDI: no connections established");
        None
    } else {
        Some(connections)
    }
}

fn main() -> Result<(), String> {
    // Optional positional argument: a WAV file to record the engine output to.
    let record = std::env::args().nth(1);

    // MIDI events flow from the MIDI thread into the audio callback via this queue.
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    // Kept alive until exit so the MIDI input connection keeps receiving.
    // Started before the audio stream so the heavy init below (SDL window,
    // canvas, joysticks) doesn't starve the audio callback thread at startup.
    let _midi = init_midi(queue.clone());

    let sdl = sdl2::init()?;
    let video = sdl.video()?;

    let window = video
        .window("SDL2 Test", 640, 480)
        .position_centered()
        .build()
        .map_err(|e| e.to_string())?;

    let mut canvas = window
        .into_canvas()
        .build()
        .map_err(|e| e.to_string())?;

    // Joysticks only deliver events once opened; keep them alive for the whole run.
    let joystick_subsystem = sdl.joystick()?;
    let count = joystick_subsystem.num_joysticks()?;
    let _joysticks: Vec<_> = (0..count)
        .filter_map(|i| joystick_subsystem.open(i).ok())
        .collect();

    // Start the audio stream last, after all heavy init (SDL window/canvas,
    // joysticks, MIDI) so it doesn't compete with them for the CPU at startup.
    // Kept alive until exit so the stream keeps running.
    let _audio = init_audio(queue, record);

    let mut events = sdl.event_pump()?;

    'running: loop {
        for event in events.poll_iter() {
            match event {
                Event::Quit { .. }
                | Event::KeyDown { .. }
                | Event::JoyAxisMotion { .. }
                | Event::JoyBallMotion { .. }
                | Event::JoyHatMotion { .. }
                | Event::JoyButtonDown { .. }
                | Event::JoyButtonUp { .. } => break 'running,
                _ => {}
            }
        }

        canvas.set_draw_color(Color::RGB(255, 0, 0));
        canvas.clear();
        canvas.present();

        std::thread::sleep(std::time::Duration::from_millis(16));
    }

    Ok(())
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;

    const N: usize = 256;

    fn queue_with(events: Vec<MidiEvent>) -> Arc<Mutex<VecDeque<MidiEvent>>> {
        let q = Arc::new(Mutex::new(VecDeque::new()));
        q.lock().unwrap().extend(events);
        q
    }

    fn on(key: u8, vel: u8, when: Instant) -> MidiEvent {
        MidiEvent::Note {
            key,
            vel,
            on: true,
            when,
        }
    }

    fn off(key: u8, when: Instant) -> MidiEvent {
        MidiEvent::Note {
            key,
            vel: 0,
            on: false,
            when,
        }
    }

    #[test]
    fn note_on_starts_at_exact_offset() {
        let now = Instant::now();
        // 2_666_667 ns * 44100 / 1e9 = 117 samples into the buffer
        let q = queue_with(vec![on(60, 127, now + Duration::from_nanos(2_666_667))]);
        let mut b = AudioBridge::new(RATE, 2, None);
        b.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(b.engine.test_voice_start(60), Some(117));
        assert_eq!(b.engine.test_voice_count(), 1);
        let mut out = vec![0.0f32; N];
        b.engine.render(&mut out);
        // Before the offset the frame window is near its zero edge: near-silence.
        for i in 0..117 {
            assert!(out[i].abs() < 0.02, "sample {i} = {}", out[i]);
        }
        // Well inside the tone: clearly audible.
        assert!(out[117 + 16].abs() > 1e-3, "sample 133 = {}", out[133]);
    }

    #[test]
    fn future_event_is_held_until_it_fits() {
        let now = Instant::now();
        // 10 ms ahead = 441 samples: does not fit in a 256-sample buffer
        let q = queue_with(vec![on(60, 127, now + Duration::from_nanos(10_000_000))]);
        let mut b = AudioBridge::new(RATE, 2, None);
        b.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(b.engine.test_voice_count(), 0);
        assert_eq!(b.pending.len(), 1);
        b.end_buffer(N);
        // Next buffer, 5_804_989 ns later: 4_195_011 ns * 44100 / 1e9 = 184
        let now2 = now + Duration::from_nanos(5_804_989);
        b.begin_buffer(N, now2, 0, RATE, &q);
        assert_eq!(b.engine.test_voice_count(), 1);
        assert_eq!(b.engine.test_voice_start(60), Some((N + 184) as u64));
        assert!(b.pending.is_empty());
    }

    #[test]
    fn note_off_truncates_voice() {
        let now = Instant::now();
        // Off 2 ms in: 2_000_000 ns * 44100 / 1e9 = 88
        let q = queue_with(vec![
            on(60, 127, now),
            off(60, now + Duration::from_nanos(2_000_000)),
        ]);
        let mut b = AudioBridge::new(RATE, 2, None);
        b.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(b.engine.test_voice_count(), 1);
        assert_eq!(b.engine.test_voice_release(60), Some(88));
    }

    #[test]
    fn note_off_cancels_pending_note_on() {
        let now = Instant::now();
        let q = queue_with(vec![
            on(60, 127, now + Duration::from_nanos(10_000_000)),
            off(60, now),
        ]);
        let mut b = AudioBridge::new(RATE, 2, None);
        b.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(b.engine.test_voice_count(), 0);
        assert!(b.pending.is_empty());
    }

    #[test]
    fn ts_calib_first_call_anchors() {
        let t0 = Instant::now();
        let mut c = TsCalib::new();
        assert_eq!(c.to_instant(1_000, t0), t0);
    }

    #[test]
    fn ts_calib_offsets_are_relative_to_anchor() {
        let t0 = Instant::now();
        let mut c = TsCalib::new();
        c.to_instant(1_000, t0);
        // +250_000 µs on the ts side => exactly +250 ms on the Instant side,
        // regardless of the `now` passed on the second call.
        let later = t0 + Duration::from_secs(5);
        let got = c.to_instant(1_000 + 250_000, later);
        assert_eq!(got, t0 + Duration::from_millis(250));
    }

    #[test]
    fn ts_calib_decreasing_ts_clamps() {
        let t0 = Instant::now();
        let mut c = TsCalib::new();
        c.to_instant(1_000, t0);
        assert_eq!(c.to_instant(500, t0), t0);
    }

    #[test]
    fn wav_recorder_writes_valid_header() {
        let path = std::env::temp_dir().join("knulli_wav_test.wav");
        let _ = std::fs::remove_file(&path);
        let path_s = path.to_str().unwrap().to_string();
        let mut b = AudioBridge::new(44100, 2, Some(path_s));
        assert!(b.rec.is_some());
        // Three frames, interleaved to 2 channels of 4-byte f32 = 24 data bytes.
        record_into(&mut b.rec, &mut b.rec_buf, &[0.25f32, -0.5, 1.0]);
        assert_eq!(b.rec.as_ref().unwrap().frames, 3);
        drop(b); // Drop finalizes the WAV header sizes.
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        // 44-byte header + 24 bytes of data.
        assert_eq!(bytes.len(), 44 + 24);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            36 + 24
        );
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(
            u16::from_le_bytes(bytes[20..22].try_into().unwrap()),
            3,
            "audio format should be IEEE float"
        );
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 44100);
        assert_eq!(
            u16::from_le_bytes(bytes[34..36].try_into().unwrap()),
            32,
            "bit depth should be 32"
        );
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 24);
        // First sample interleaved into both channels.
        assert_eq!(f32::from_le_bytes(bytes[44..48].try_into().unwrap()), 0.25);
        assert_eq!(f32::from_le_bytes(bytes[48..52].try_into().unwrap()), 0.25);
    }
}
