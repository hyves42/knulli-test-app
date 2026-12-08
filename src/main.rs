use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use midir::MidiInput;
use midly::stream::MidiStream;
use midly::live::LiveEvent;
use midly::MidiMessage;
use sdl2::event::Event;
use sdl2::pixels::Color;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TONE_RATE: u32 = 44100;
const TONE_LEN: usize = TONE_RATE as usize;
const TONE_FADE: usize = 16;
const TONE_AMP: f32 = 0.5;

const fn sine(x: f32) -> f32 {
    let mut term = x;
    let mut sum = x;
    let x2 = x * x;
    let mut k = 1usize;
    while k <= 10 {
        let kf = k as f32;
        term *= -x2 / ((2.0 * kf) * (2.0 * kf + 1.0));
        sum += term;
        k += 1;
    }
    sum
}

const fn make_tone() -> [i16; TONE_LEN] {
    let mut out = [0i16; TONE_LEN];
    let mut phase = 0.0f32;
    let step = 2.0 * std::f32::consts::PI * 1000.0 / TONE_RATE as f32;
    let mut i = 0usize;
    while i < TONE_LEN {
        let mut p = phase;
        if p > std::f32::consts::PI {
            p -= 2.0 * std::f32::consts::PI;
        }
        let mut amp = 1.0f32;
        if i < TONE_FADE {
            amp = i as f32 / TONE_FADE as f32;
        }
        let rem = TONE_LEN - i;
        if rem < TONE_FADE {
            let a = rem as f32 / TONE_FADE as f32;
            if a < amp {
                amp = a;
            }
        }
        out[i] = (sine(p) * amp * TONE_AMP * 32767.0) as i16;
        phase += step;
        if phase >= 2.0 * std::f32::consts::PI {
            phase -= 2.0 * std::f32::consts::PI;
        }
        i += 1;
    }
    out
}

static TONE: [i16; TONE_LEN] = make_tone();

struct Voice {
    key: u8,
    amp: f32,
    start_g: u64,
    stop_g: Option<u64>,
}

struct NoteEvent {
    key: u8,
    vel: u8,
    is_on: bool,
    when: Instant,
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

struct Scheduler {
    voices: Vec<Voice>,
    pending: VecDeque<NoteEvent>,
    g: u64,
}

impl Scheduler {
    fn new() -> Self {
        Self {
            voices: Vec::new(),
            pending: VecDeque::new(),
            g: 0,
        }
    }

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
        queue: &Mutex<VecDeque<NoteEvent>>,
    ) {
        let mut q = queue.lock().unwrap();
        self.pending.append(&mut std::mem::take(&mut *q));
        drop(q);
        let mut i = 0;
        while i < self.pending.len() {
            match Self::offset_for(self.pending[i].when, now, l_ns, rate, n) {
                Some(o) => {
                    let ev = self.pending.remove(i).unwrap();
                    self.apply(ev, o);
                }
                None => i += 1,
            }
        }
    }

    fn apply(&mut self, ev: NoteEvent, offset: usize) {
        let f = self.g + offset as u64;
        if ev.is_on {
            self.voices.retain(|v| v.key != ev.key);
            self.pending.retain(|p| !(p.is_on && p.key == ev.key));
            self.voices.push(Voice {
                key: ev.key,
                amp: ev.vel as f32 / 127.0,
                start_g: f,
                stop_g: None,
            });
        } else {
            self.voices.retain(|v| !(v.key == ev.key && v.start_g > f));
            if let Some(v) = self
                .voices
                .iter_mut()
                .find(|v| v.key == ev.key && v.start_g <= f)
            {
                v.stop_g = Some(f);
            }
            self.pending.retain(|p| !(p.is_on && p.key == ev.key));
        }
    }

    fn frame(&self, i: usize) -> f32 {
        let f = self.g + i as u64;
        let mut sum = 0.0f32;
        for v in &self.voices {
            if f >= v.start_g && v.stop_g.map_or(true, |s| f < s) {
                let idx = (f - v.start_g) as usize;
                if idx < TONE.len() {
                    sum += TONE[idx] as f32 / 32768.0 * v.amp;
                }
            }
        }
        sum.clamp(-1.0, 1.0)
    }

    fn end_buffer(&mut self, n: usize) {
        let end = self.g + n as u64;
        self.voices.retain(|v| match v.stop_g {
            Some(s) => s > end,
            None => v.start_g + TONE.len() as u64 > end,
        });
        self.g = end;
    }
}

fn audio_step<S>(
    buf: &mut [S],
    info: &cpal::OutputCallbackInfo,
    sched: &mut Scheduler,
    rate: u32,
    queue: &Mutex<VecDeque<NoteEvent>>,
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
    sched.begin_buffer(n, now, l_ns, rate, queue);
    for (i, slot) in buf.iter_mut().enumerate() {
        *slot = S::from_sample(sched.frame(i));
    }
    sched.end_buffer(n);
}

fn init_audio(queue: Arc<Mutex<VecDeque<NoteEvent>>>) -> Option<cpal::Stream> {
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
    let rate = TONE_RATE;
    let mut cfg = config.config();
    cfg.sample_rate = rate;
    cfg.buffer_size = cpal::BufferSize::Fixed(256);

    println!(
        "Audio: default output device '{}' ({} channels, {} Hz); note-on plays 1 kHz beep",
        device,
        config.channels(),
        rate
    );

    // Startup beep routed through the scheduler, same as MIDI note-ons.
    let t0 = Instant::now();
    queue.lock().unwrap().push_back(NoteEvent {
        key: 60,
        vel: 100,
        is_on: true,
        when: t0,
    });

    let stream = match config.sample_format() {
        SampleFormat::F32 => {
            eprintln!("Audio: stream format F32");
            let mut sched = Scheduler::new();
            device.build_output_stream(
                cfg,
                move |buf: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    audio_step(buf, info, &mut sched, rate, &queue)
                },
                |e| eprintln!("Audio: stream error: {}", e),
                None,
            )
        }
        SampleFormat::I16 => {
            eprintln!("Audio: stream format I16");
            let mut sched = Scheduler::new();
            device.build_output_stream(
                cfg,
                move |buf: &mut [i16], info: &cpal::OutputCallbackInfo| {
                    audio_step(buf, info, &mut sched, rate, &queue)
                },
                |e| eprintln!("Audio: stream error: {}", e),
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

fn init_midi(queue: Arc<Mutex<VecDeque<NoteEvent>>>) -> Option<Vec<midir::MidiInputConnection<MidiStream>>> {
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
                                q.lock().unwrap().push_back(NoteEvent {
                                    key,
                                    vel,
                                    is_on: vel > 0,
                                    when,
                                });
                            }
                            MidiMessage::NoteOff { key, .. } => {
                                q.lock().unwrap().push_back(NoteEvent {
                                    key: u8::from(*key),
                                    vel: 0,
                                    is_on: false,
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
    // Note events flow from the MIDI thread into the audio callback via this queue.
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    // Kept alive until exit so the beep stream keeps running.
    let _beep = init_audio(queue.clone());
    // Kept alive until exit so the MIDI input connection keeps receiving.
    let _midi = init_midi(queue);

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
    use std::time::Duration;

    const RATE: u32 = TONE_RATE;
    const N: usize = 256;

    fn queue_with(events: Vec<NoteEvent>) -> Arc<Mutex<VecDeque<NoteEvent>>> {
        let q = Arc::new(Mutex::new(VecDeque::new()));
        q.lock().unwrap().extend(events);
        q
    }

    fn on(key: u8, vel: u8, when: Instant) -> NoteEvent {
        NoteEvent {
            key,
            vel,
            is_on: true,
            when,
        }
    }

    fn off(key: u8, when: Instant) -> NoteEvent {
        NoteEvent {
            key,
            vel: 0,
            is_on: false,
            when,
        }
    }

    #[test]
    fn note_on_starts_at_exact_offset() {
        let now = Instant::now();
        // 2_666_667 ns * 44100 / 1e9 = 117 samples into the buffer
        let q = queue_with(vec![on(60, 127, now + Duration::from_nanos(2_666_667))]);
        let mut s = Scheduler::new();
        s.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(s.voices.len(), 1);
        assert_eq!(s.voices[0].start_g, 117);
        for i in 0..117 {
            assert_eq!(s.frame(i), 0.0);
        }
        let expect = TONE[16] as f32 / 32768.0;
        assert!((s.frame(117 + 16) - expect).abs() < 1e-4);
    }

    #[test]
    fn future_event_is_held_until_it_fits() {
        let now = Instant::now();
        // 10 ms ahead = 441 samples: does not fit in a 256-sample buffer
        let q = queue_with(vec![on(60, 127, now + Duration::from_nanos(10_000_000))]);
        let mut s = Scheduler::new();
        s.begin_buffer(N, now, 0, RATE, &q);
        assert!(s.voices.is_empty());
        assert_eq!(s.pending.len(), 1);
        s.end_buffer(N);
        // Next buffer, 5_804_989 ns later: 4_195_011 ns * 44100 / 1e9 = 184
        let now2 = now + Duration::from_nanos(5_804_989);
        s.begin_buffer(N, now2, 0, RATE, &q);
        assert_eq!(s.voices.len(), 1);
        assert_eq!(s.voices[0].start_g, (N + 184) as u64);
        assert!(s.pending.is_empty());
    }

    #[test]
    fn note_off_truncates_voice() {
        let now = Instant::now();
        // Off 2 ms in: 2_000_000 ns * 44100 / 1e9 = 88
        let q = queue_with(vec![on(60, 127, now), off(60, now + Duration::from_nanos(2_000_000))]);
        let mut s = Scheduler::new();
        s.begin_buffer(N, now, 0, RATE, &q);
        assert_eq!(s.voices.len(), 1);
        assert_eq!(s.voices[0].stop_g, Some(88));
        let expect = TONE[87] as f32 / 32768.0;
        assert!((s.frame(87) - expect).abs() < 1e-4);
        assert_eq!(s.frame(88), 0.0);
    }

    #[test]
    fn note_off_cancels_pending_note_on() {
        let now = Instant::now();
        let q = queue_with(vec![
            on(60, 127, now + Duration::from_nanos(10_000_000)),
            off(60, now),
        ]);
        let mut s = Scheduler::new();
        s.begin_buffer(N, now, 0, RATE, &q);
        assert!(s.voices.is_empty());
        assert!(s.pending.is_empty());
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
}
