//! Polyphonic real-time IFFT additive synthesizer.
//!
//! Implements the model from `polyphonic_ifft_additive_synthesizer_specification.md`:
//! all voices accumulate harmonics into one shared complex spectrum per hop, a
//! single IFFT per hop, Hann spectral kernel for sub-bin tuning, trapezoidal
//! phase integration, and overlap-add reconstruction into a ring buffer.
//!
//! The IFFT is an N-point complex inverse via rustfft (NEON code paths are
//! auto-selected at runtime on AArch64). The real signal is recovered by
//! mirroring the packed spectrum and negating odd bins (the spec's causal
//! re-centering). rustfft does not normalize the inverse transform, so bin
//! magnitudes use `0.5` in place of the spec's `N/2` (NumPy convention), and
//! `ola_norm = N/(2H)` is pre-folded into the magnitudes as `2H/N`.
//!
//! The spectral kernel is the spec's real 3-bin Hann interpolant
//! (0.5*D0 + 0.25*D0(+-1)). Combined with the causal re-centering (a true
//! N/2 time shift of the window) it forms a COLA window at 75% overlap, so
//! off-bin harmonics are interpolated without a hop-rate comb.

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use std::sync::Arc;

/// IFFT block size (power of 2). Bin spacing is fs/N.
const N: usize = 2048;
/// Hop size: N/4 (75% overlap, ola_norm = 2.0).
const H: usize = N / 4;
/// Spectral kernel radius M: 2M+1 = 9 bins per harmonic.
const RADIUS: usize = 4;
/// LUT oversampling factor (entries per bin).
const LUT_OS: usize = 1024;
/// Maximum simultaneous voices.
pub const MAX_VOICES: usize = 16;
/// Phase-array capacity per voice; covers MIDI note 0 at 44.1 kHz.
const MAX_HARMONICS: usize = 3072;

/// Default ADSR (used as the starting values; tweakable at runtime via MIDI CC).
const ADSR_A: f32 = 0.2;
const ADSR_D: f32 = 1.0;
const ADSR_S: f32 = 0.85;
const ADSR_R: f32 = 1.4;
/// Floor for attack/decay/release: keeps the envelope's divisions away from
/// zero (a 0-time stage would divide by zero) and gives a click-free "instant".
const MIN_ADSR_TIME: f32 = 1e-4;

/// Output soft-clipper knee (linear below this, smooth approach to ±1 above).
/// Set above the single-note sustain peaks (sine/triangle 0.8, square ~0.94)
/// so a lone note stays linear; only 2+ note sums and attack peaks engage it.
const SOFT_CLIP_KNEE: f32 = 0.95;

/// Default output trim: -3 dB below the 0 dBFS rail (linear 10^-0.15), so the
/// synth's level sits off the rail by default, leaving headroom in the master
/// chain. Applied to the final samples after the soft-clipper so the whole
/// level — including peaks — drops uniformly by that amount.
const OUTPUT_GAIN: f32 = 0.7079458;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Waveform {
    Sine,
    Square,
    Triangle,
}

impl Waveform {
    /// Fourier coefficient A_n for harmonic n (0 for inactive harmonics).
    fn base_amp(self, n: usize) -> f32 {
        match self {
            Waveform::Sine => {
                if n == 1 {
                    1.0
                } else {
                    0.0
                }
            }
            Waveform::Square => {
                if n % 2 == 1 {
                    4.0 / (std::f32::consts::PI * n as f32)
                } else {
                    0.0
                }
            }
            Waveform::Triangle => {
                if n % 2 == 1 {
                    let sign = if (n - 1) / 2 % 2 == 1 { -1.0 } else { 1.0 };
                    sign * (8.0 / (std::f32::consts::PI * std::f32::consts::PI * n as f32 * n as f32))
                } else {
                    0.0
                }
            }
        }
    }
}

impl From<u8> for Waveform {
    fn from(program: u8) -> Self {
        match program {
            0 => Waveform::Sine,
            1 => Waveform::Square,
            _ => Waveform::Triangle,
        }
    }
}

/// Zero-phase Dirichlet kernel D_0(Delta), normalized by N (D_0(0) = 1).
fn dirichlet(d: f64, n: f64) -> f64 {
    if d.abs() <= 1e-12 {
        1.0
    } else {
        (std::f64::consts::PI * d).sin() / (n * (std::f64::consts::PI * d / n).sin())
    }
}

/// Zero-phase Hann spectral kernel, normalized by N: 0.5*D0(d) +
/// 0.25*D0(d-1) + 0.25*D0(d+1). Real and even, so the LUT covers Delta >= 0.
fn kernel(d: f64, n: f64) -> f64 {
    0.5 * dirichlet(d, n) + 0.25 * dirichlet(d - 1.0, n) + 0.25 * dirichlet(d + 1.0, n)
}

/// LUT of the Hann kernel value for |Delta| in [0, M].
struct HannLut {
    lut: Vec<f32>,
    oversample: f32,
    size: usize,
}

impl HannLut {
    fn new(n: usize) -> Self {
        let size = RADIUS * LUT_OS + 1;
        let nf = n as f64;
        let mut lut = vec![0.0f32; size];
        for i in 0..size {
            let d = RADIUS as f64 * (i as f64 / (size - 1) as f64);
            lut[i] = kernel(d, nf) as f32;
        }
        Self {
            lut,
            oversample: LUT_OS as f32,
            size,
        }
    }

    /// Returns the kernel value for a signed fractional-bin offset Delta.
    /// Real and even, so the sign of Delta is irrelevant.
    fn lookup(&self, delta: f32) -> f32 {
        let pos = delta.abs() * self.oversample;
        let idx = pos as usize;
        if idx >= self.size {
            return self.lut[self.size - 1];
        }
        let frac = (pos - idx as f32) as f64;
        (self.lut[idx] as f64 * (1.0 - frac) + self.lut[(idx + 1).min(self.size - 1)] as f64 * frac) as f32
    }
}

/// ADSR parameters: attack/decay/release in seconds, sustain a level 0..=1.
/// Held as mutable engine state so it can be tweaked at runtime (e.g. via MIDI
/// CC); read live, so changing a value affects notes already sounding.
#[derive(Clone, Copy)]
struct Adsr {
    attack: f32,
    decay: f32,
    sustain: f32,
    release: f32,
}

impl Default for Adsr {
    fn default() -> Self {
        Self {
            attack: ADSR_A,
            decay: ADSR_D,
            sustain: ADSR_S,
            release: ADSR_R,
        }
    }
}

impl Adsr {
    /// Envelope level. `t_on`: seconds since note-on; `t_rel`: seconds since
    /// note-off (None while held). Returns 0.0 once the release stage
    /// completes.
    fn level(&self, t_on: f32, t_rel: Option<f32>) -> f32 {
        if t_on < 0.0 {
            return 0.0;
        }
        let a = self.attack;
        let d = self.decay;
        let s = self.sustain;
        let r = self.release;
        let env = if t_on < a {
            t_on / a
        } else if t_on < a + d {
            1.0 - (1.0 - s) * (t_on - a) / d
        } else {
            s
        };
        match t_rel {
            Some(t) if t >= 0.0 => {
                if t >= r {
                    0.0
                } else {
                    env * (1.0 - t / r)
                }
            }
            _ => env,
        }
    }
}

/// Output soft-clipper: linear below `SOFT_CLIP_KNEE`, then a smooth,
/// C1-continuous bend that asymptotes to ±1 without ever hard-clipping.
/// Odd (DC-preserving) and strictly increasing. Written branchless (per-sample
/// elementwise ops only) so the audio-rate loop auto-vectorizes — e.g. to a
/// NEON `f32x4` loop on AArch64 — instead of taking a data-dependent branch.
fn soft_clip(x: f32) -> f32 {
    const K: f32 = SOFT_CLIP_KNEE;
    // With t = max(0, a-K), the bend K + (1-K)u/(1+u) (u=(a-K)/(1-K))
    // simplifies to K + (1-K)t/(a + 1 - 2K); slope at the knee is 1, and for
    // a < K we have t = 0 so min(y, a) selects `a` — the exact identity.
    const C: f32 = 1.0 - 2.0 * K;
    const TINY: f32 = 1e-30; // keeps the denominator away from a = 2K-1
    // Largest f32 strictly below 1.0: the bend's asymptote (1.0) is not
    // representable "just under" in f32, so cap it for huge inputs.
    const LIMIT: f32 = f32::from_bits(0x3F7FFFFF);
    let a = x.abs();
    let t = (a - K).max(0.0);
    let y = K + t * (1.0 - K) / (a + C).max(TINY);
    y.min(a).min(LIMIT).copysign(x)
}

struct Voice {
    key: u8,
    base_f0: f32,
    prev_f0: f32,
    vel: f32,
    waveform: Waveform,
    start_sample: u64,
    release_sample: Option<u64>,
    /// Center phase theta_n per harmonic n (index 0 unused).
    phases: Vec<f32>,
}

/// Global pitch bend in semitones, applied from a given absolute sample.
struct Bend {
    semis: f32,
    pending: Option<(f32, u64)>,
}

impl Default for Bend {
    fn default() -> Self {
        Self {
            semis: 0.0,
            pending: None,
        }
    }
}

impl Bend {
    fn set(&mut self, semis: f32, at: u64) {
        self.pending = Some((semis, at));
    }

    fn at(&self, sample: u64) -> f32 {
        match self.pending {
            Some((s, a)) if sample >= a => s,
            _ => self.semis,
        }
    }

    fn commit(&mut self, sample: u64) {
        if let Some((s, a)) = self.pending.take() {
            if sample >= a {
                self.semis = s;
            } else {
                self.pending = Some((s, a));
            }
        }
    }
}

pub struct SynthEngine {
    fs: f32,
    fft: Arc<dyn Fft<f32>>,
    spec: Vec<Complex<f32>>,
    lut: HannLut,
    ring: Vec<f32>,
    hops_done: u64,
    r_abs: u64,
    /// Absolute end of the last rendered frame (0 before the first hop).
    w_abs: u64,
    voices: Vec<Voice>,
    waveform: Waveform,
    bend: Bend,
    adsr: Adsr,
}

impl SynthEngine {
    pub fn new(fs: f32) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_inverse(N);
        Self {
            fs,
            fft,
            spec: vec![Complex::new(0.0, 0.0); N],
            lut: HannLut::new(N),
            ring: vec![0.0; 4 * N],
            hops_done: 0,
            r_abs: 0,
            w_abs: 0,
            voices: Vec::new(),
            waveform: Waveform::Square,
            bend: Bend::default(),
            adsr: Adsr::default(),
        }
    }

    pub fn note_on(&mut self, key: u8, vel: u8, at_sample: u64) {
        self.voices.retain(|v| v.key != key);
        if self.voices.len() >= MAX_VOICES {
            self.voices.remove(0);
        }
        let f0 = 440.0 * 2f32.powf((key as f32 - 69.0) / 12.0);
        let bend_mult = 2f32.powf(self.bend.at(at_sample) / 12.0);
        self.voices.push(Voice {
            key,
            base_f0: f0,
            prev_f0: f0 * bend_mult,
            vel: vel as f32 / 127.0,
            waveform: self.waveform,
            start_sample: at_sample,
            release_sample: None,
            phases: vec![0.0; MAX_HARMONICS + 1],
        });
    }

    pub fn note_off(&mut self, key: u8, at_sample: u64) {
        if let Some(v) = self
            .voices
            .iter_mut()
            .find(|v| v.key == key && v.release_sample.is_none())
        {
            v.release_sample = Some(at_sample);
        }
    }

    /// Waveform used by voices created after this call.
    pub fn set_waveform(&mut self, waveform: Waveform) {
        self.waveform = waveform;
    }

    /// Standard 14-bit pitch bend (0..=32767, center 8192), effective from
    /// `at_sample`.
    pub fn set_bend(&mut self, value: u16, at_sample: u64) {
        let semis = ((value as f32) / 8192.0 - 1.0) * 2.0;
        self.bend.set(semis, at_sample);
    }

    /// Set the attack time (seconds); floored at `MIN_ADSR_TIME`.
    pub fn set_attack(&mut self, secs: f32) {
        self.adsr.attack = secs.max(MIN_ADSR_TIME);
    }

    /// Set the decay time (seconds); floored at `MIN_ADSR_TIME`.
    pub fn set_decay(&mut self, secs: f32) {
        self.adsr.decay = secs.max(MIN_ADSR_TIME);
    }

    /// Set the sustain level (0..=1).
    pub fn set_sustain(&mut self, level: f32) {
        self.adsr.sustain = level.clamp(0.0, 1.0);
    }

    /// Set the release time (seconds); floored at `MIN_ADSR_TIME`.
    pub fn set_release(&mut self, secs: f32) {
        self.adsr.release = secs.max(MIN_ADSR_TIME);
    }

    /// Absolute sample position of the earliest not-yet-consumed output sample.
    #[allow(dead_code)]
    pub fn position(&self) -> u64 {
        self.r_abs
    }

    /// Fill `out` with the next `out.len()` samples, synthesizing as many hops
    /// as needed. A sample is only released once every OLA frame covering it
    /// has been rendered (the OLA sum is complete at that point).
    pub fn render(&mut self, out: &mut [f32]) {
        let needed = out.len() as u64;
        while self.available() < needed {
            self.render_hop();
        }
        let rlen = self.ring.len() as u64;
        let start = (self.r_abs % rlen) as usize;
        let first = (rlen - self.r_abs % rlen).min(needed) as usize;
        out[..first].copy_from_slice(&self.ring[start..start + first]);
        if first < out.len() {
            let rest = out.len() - first;
            out[first..].copy_from_slice(&self.ring[..rest]);
        }
        self.r_abs += needed;
        for s in out.iter_mut() {
            *s = soft_clip(*s) * OUTPUT_GAIN;
        }
    }

    /// Last sample index (exclusive) whose overlap-add sum is complete.
    ///
    /// A sample `t` is complete once every frame overlapping it has rendered.
    /// The newest such frame is `floor(t / H)`, so `t` is complete iff
    /// `t < (last_frame + 1) * H`. After `hops_done` frames, `w_abs =
    /// hops_done * H + N`, making the boundary exactly `w_abs - N`.
    fn safe_end(&self) -> u64 {
        let n = N as u64;
        if self.w_abs < n {
            return 0;
        }
        self.w_abs - n
    }

    fn available(&self) -> u64 {
        self.safe_end().saturating_sub(self.r_abs)
    }

    fn render_hop(&mut self) {
        let n = N;
        let h = H;
        let frame_start = self.hops_done * h as u64;
        let center = frame_start + (n / 2) as u64;
        self.spec.fill(Complex::new(0.0, 0.0));

        let bend_mult = 2f32.powf(self.bend.at(center) / 12.0);

        let spec = &mut self.spec;
        let lut = &self.lut;
        let fs = self.fs;
        for v in &mut self.voices {
            let t_on = (center as i64 - v.start_sample as i64) as f32 / self.fs;
            let t_rel =
                v.release_sample.map(|r| (center as i64 - r as i64) as f32 / self.fs);
            let env = self.adsr.level(t_on, t_rel);
            if env <= 1e-6 {
                continue;
            }
            let f0 = v.base_f0 * bend_mult;
            // Trapezoidal-rule hop duration; shortened when the voice was
            // triggered inside this frame.
            let dt_samples = (h as f32)
                .min(center as f32 - v.start_sample as f32)
                .max(0.0);
            let dt = dt_samples / self.fs;
            let avg_f0 = 0.5 * (v.prev_f0 + f0);
            let max_h = ((self.fs / 2.0) / f0).floor() as usize;
            let max_h = max_h.min(MAX_HARMONICS);
            let (step, limit) = match v.waveform {
                Waveform::Sine => (1, 1),
                _ => (2, max_h.max(1)),
            };
            for kh in (1..=limit).step_by(step) {
                v.phases[kh] = (v.phases[kh] + std::f32::consts::TAU * kh as f32 * avg_f0 * dt)
                    .rem_euclid(std::f32::consts::TAU);
                let amp = v.waveform.base_amp(kh);
                if amp == 0.0 {
                    continue;
                }
                Self::add_harmonic(spec, lut, fs, v.phases[kh], kh as f32 * f0, env * amp * v.vel);
            }
            v.prev_f0 = f0;
        }

        // Causal re-centering: negate odd-indexed bins (shifts the zero-phase
        // window peak at n=0 to causal sample N/2).
        let nyq = n / 2;
        for k in (1..nyq).step_by(2) {
            self.spec[k] = -self.spec[k];
        }
        // Rebuild the conjugate-symmetric upper half; DC and Nyquist stay 0.
        for k in 1..nyq {
            self.spec[n - k] = self.spec[k].conj();
        }

        self.fft.process(&mut self.spec);

        let rlen = self.ring.len() as u64;
        let s = (frame_start % rlen) as usize;
        // Zero the H samples this frame extends into; they still hold stale
        // data from frames that were already read out.
        let t = (s as u64 + n as u64 - h as u64) % rlen;
        let c0 = (h as u64).min(rlen - t) as usize;
        self.ring[t as usize..t as usize + c0].fill(0.0);
        if c0 < h {
            self.ring[..h - c0].fill(0.0);
        }
        // Overlap-add the frame into the ring.
        let c1 = (n as u64).min(rlen - s as u64) as usize;
        for i in 0..c1 {
            self.ring[s + i] += self.spec[i].re;
        }
        if c1 < n {
            for i in 0..n - c1 {
                self.ring[i] += self.spec[c1 + i].re;
            }
        }

        self.hops_done += 1;
        self.w_abs = self.hops_done * h as u64 + n as u64;
        self.bend.commit(center);

        // Retire fully released voices.
        let r_samples = (self.adsr.release * self.fs).ceil() as u64;
        self.voices.retain(|v| match v.release_sample {
            None => true,
            Some(rel) => center.saturating_sub(rel) < r_samples,
        });
    }

    fn add_harmonic(
        spec: &mut [Complex<f32>],
        lut: &HannLut,
        fs: f32,
        phase: f32,
        freq: f32,
        amplitude: f32,
    ) {
        let k_frac = freq * (N as f32) / fs;
        // Keep the (2RADIUS+1)-bin spread clear of the Nyquist bin.
        if k_frac >= (N / 2 - RADIUS) as f32 {
            return;
        }
        let k_center = k_frac.round() as isize;
        let lo = 1isize.max(k_center - RADIUS as isize);
        let hi = ((N / 2 - 1) as isize).min(k_center + RADIUS as isize);
        // -pi/2 phase offset turns the cosine basis into a sine (spec section 3).
        let angle = phase - std::f32::consts::FRAC_PI_2;
        let c = angle.cos();
        let s = angle.sin();
        // rustfft IFFT is unnormalized: 0.5 stands in for the spec's N/2.
        // 2H/N pre-folds the OLA normalization (ola_norm = N/(2H) = 2.0).
        let mag = amplitude * 0.5 * (2.0 * H as f32 / N as f32);
        for k in lo..=hi {
            let w = lut.lookup(k as f32 - k_frac);
            if w == 0.0 {
                continue;
            }
            let b = &mut spec[k as usize];
            b.re += mag * w * c;
            b.im += mag * w * s;
        }
    }

    #[cfg(test)]
    pub fn test_voice_count(&self) -> usize {
        self.voices.len()
    }

    #[cfg(test)]
    pub fn test_voice_start(&self, key: u8) -> Option<u64> {
        self.voices
            .iter()
            .find(|v| v.key == key)
            .map(|v| v.start_sample)
    }

    #[cfg(test)]
    pub fn test_voice_release(&self, key: u8) -> Option<u64> {
        self.voices
            .iter()
            .find(|v| v.key == key)
            .and_then(|v| v.release_sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f32 = 44100.0;

    fn engine() -> SynthEngine {
        SynthEngine::new(FS)
    }

    fn render_total(engine: &mut SynthEngine, samples: usize) -> Vec<f32> {
        let mut all = Vec::with_capacity(samples);
        while all.len() < samples {
            let n = (samples - all.len()).min(256);
            let mut out = vec![0.0f32; n];
            engine.render(&mut out);
            all.extend(out);
        }
        all
    }

    fn peak_amp(x: &[f32]) -> f32 {
        let (lo, hi) = x
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        (hi - lo) / 2.0
    }

    /// Single-bin Goertzel magnitude.
    fn goertzel(x: &[f32], freq: f32, fs: f32) -> f32 {
        let w = 2.0 * std::f32::consts::PI * freq / fs;
        let c = w.cos();
        let a = 2.0 * c;
        let mut s1 = 0.0f32;
        let mut s2 = 0.0f32;
        for &v in x {
            let s0 = v + a * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - 2.0 * c * s1 * s2).sqrt()
    }

    fn sustained(x: &[f32]) -> &[f32] {
        &x[x.len() / 3..2 * x.len() / 3]
    }

    /// The 3-term Dirichlet kernel has center 0.5 (0.5*D0(0) + 0.25*D0(+-1),
    /// and D0(+-1) = 0), i.e. an on-bin tone splits 0.5/0.25/0.25 across the
    /// three Hann bins.
    #[test]
    fn ola_lut_center_is_half() {
        let l = HannLut::new(N);
        assert!((l.lookup(0.0) - 0.5).abs() < 1e-4);
    }

    /// End-to-end: an off-bin sine must not pick up a hop-rate comb
    /// (sidebands at f0 +/- k*fs/H must be well below the fundamental).
    #[test]
    fn offbin_sine_has_no_comb() {
        let mut e = engine();
        e.set_waveform(Waveform::Sine);
        e.note_on(69, 127, 0); // 440 Hz -> kfrac ~= 20.36 (off-bin)
        let x = render_total(&mut e, 52_920); // 1.2 s
        let s = sustained(&x);
        let f0 = 440.0;
        let fund = goertzel(s, f0, FS);
        let hop = FS / (H as f32); // 86.13 Hz
        let side = (1..=8)
            .flat_map(|k| [f0 + k as f32 * hop, f0 - k as f32 * hop])
            .filter(|&f| f > 0.0 && f < FS / 2.0)
            .map(|f| goertzel(s, f, FS))
            .fold(0.0f32, f32::max);
        assert!(
            side < 0.02 * fund,
            "side {side} fund {fund} ratio {:.1} dB",
            20.0 * (side / fund).log10()
        );
    }

    /// Diagnostic: replicate the engine path for a single off-bin harmonic and
    /// measure the hop-rate comb under different configurations.
    #[test]
    fn comb_diagnostic() {
        let n = N;
        let h = H as i64;
        let hsz = H;
        let n_hops = 96;
        let fs = 44100.0;
        let f0 = 440.0;
        let kfrac = f0 * (n as f64) / fs; // ~20.36
        let pi = std::f64::consts::PI;

        // Measure the hop-rate comb the same way the engine test does: goertzel
        // at the fundamental f0 and at each sideband f0 +/- k*FS/H, take the
        // max sideband over the fundamental. Uses the real part of the OLA sum.
        let hop_hz = fs / (H as f64);
        let sideband_comb = |y: &[f64], f0: f64, start: usize, len: usize| -> f64 {
            let re: Vec<f32> = y[start..start + len].iter().map(|&v| v as f32).collect();
            let fs32 = fs as f32;
            let fund = goertzel(&re, f0 as f32, fs32);
            let mut max_sb = 0.0_f32;
            for k in 1..=40 {
                for s in [-1.0_f32, 1.0] {
                    let f = f0 as f32 + s * (k as f32) * (hop_hz as f32);
                    if f > 0.0 && f < fs32 / 2.0 {
                        let amp = goertzel(&re, f, fs32);
                        if amp > max_sb {
                            max_sb = amp;
                        }
                    }
                }
            }
            (max_sb / fund) as f64
        };

        let run = |mirror: bool, f64exact: bool, rc_full: bool| -> f64 {
            let nf = n as f64;
            let mut buf = vec![0.0_f64; n_hops * hsz + n];
            let mut p32 = FftPlanner::<f32>::new();
            let fft32 = p32.plan_fft_inverse(n);
            let mut p64 = FftPlanner::<f64>::new();
            let fft64 = p64.plan_fft_inverse(n);
            let lut = HannLut::new(n);
            for m in 0..n_hops {
                let phi = 2.0 * pi * kfrac * (m as f64) * (h as f64) / (nf);
                let nyq = n / 2;
                if f64exact {
                    let mut spec = vec![Complex::<f64>::new(0.0, 0.0); n];
                    let radius = 4;
                    let kint = 20i64;
                    for d in -radius..=radius {
                        let k = kint + d;
                        if k >= 0 && (k as usize) < n {
                            let w = 0.5 * dirichlet(k as f64 - kfrac, nf)
                                + 0.25 * dirichlet(k as f64 - kfrac - 1.0, nf)
                                + 0.25 * dirichlet(k as f64 - kfrac + 1.0, nf);
                            spec[k as usize] = Complex::<f64>::new(w, 0.0) * Complex::<f64>::new(phi.cos(), phi.sin());
                        }
                    }
                    if mirror && rc_full {
                        for k in 1..nyq { spec[n - k] = spec[k].conj(); }
                        for k in (1..n - 1).step_by(2) { spec[k] = -spec[k]; }
                    } else {
                        for k in (1..nyq).step_by(2) { spec[k] = -spec[k]; }
                        if mirror { for k in 1..nyq { spec[n - k] = spec[k].conj(); } }
                    }
                    fft64.process(&mut spec);
                    let off = m * hsz;
                    for i in 0..n { buf[off + i] += spec[i].re; }
                } else {
                    // EXACT engine path: f32 spec, f32 IFFT, real OLA
                    let mut spec = vec![Complex::<f32>::new(0.0, 0.0); n];
                    let k_frac = kfrac as f32;
                    let k_center = k_frac.round() as isize;
                    let lo = 1isize.max(k_center - RADIUS as isize);
                    let hi = ((n / 2 - 1) as isize).min(k_center + RADIUS as isize);
                    let angle = (phi - pi / 2.0) as f32;
                    let c = angle.cos();
                    let s = angle.sin();
                    let mag = 0.5 * (2.0 * H as f32 / n as f32);
                    for k in lo..=hi {
                        let w = lut.lookup(k as f32 - k_frac);
                        if w == 0.0 { continue; }
                        let i = k as usize;
                        spec[i].re += mag * w * c;
                        spec[i].im += mag * w * s;
                    }
                    if mirror && rc_full {
                        for k in 1..nyq { spec[n - k] = spec[k].conj(); }
                        for k in (1..n - 1).step_by(2) { spec[k] = -spec[k]; }
                    } else {
                        for k in (1..nyq).step_by(2) { spec[k] = -spec[k]; }
                        if mirror { for k in 1..nyq { spec[n - k] = spec[k].conj(); } }
                    }
                    fft32.process(&mut spec);
                    let off = m * hsz;
                    for i in 0..n { buf[off + i] += spec[i].re as f64; }
                }
            }
            let start = (n_hops / 2) * hsz;
            sideband_comb(&buf, f0, start, n)
        };

        let cases = [
            ("f64 no-mirror rc-lower", false, true, false),
            ("f64 mirror  rc-lower", true, true, false),
            ("f64 mirror  rc-full   ", true, true, true),
            ("f32 mirror  rc-lower", true, false, false),
            ("f32 mirror  rc-full   ", true, false, true),
        ];
        for (name, mirror, f64exact, rc_full) in cases {
            let ratio = run(mirror, f64exact, rc_full);
            eprintln!("{name}: comb {:>7.1} dB", 20.0 * ratio.log10());
        }

        // Measure the REAL engine's comb with the same k=1..40 metric, and
        // compare its output against the fresh-buffer f32 path sample-by-sample.
        {
            let mut e = engine();
            e.set_waveform(Waveform::Sine);
            e.note_on(69, 127, 0);
            let x = render_total(&mut e, 52_920);
            let s = sustained(&x);
            let fund = goertzel(s, 440.0f32, FS);
            let mut max_sb = 0.0_f32;
            for k in 1..=40 {
                for sgn in [-1.0_f32, 1.0] {
                    let f = 440.0f32 + sgn * (k as f32) * (FS / (H as f32));
                    if f > 0.0 && f < FS / 2.0 {
                        let amp = goertzel(s, f, FS);
                        if amp > max_sb {
                            max_sb = amp;
                        }
                    }
                }
            }
            let ratio = (max_sb / fund) as f64;
            eprintln!("real-engine k1..40  : comb {:>7.1} dB", 20.0 * ratio.log10());

            // Compare against the fresh-buffer f32 path.
            let fresh = run(true, false, false); // f32 engine path comb (unused here)
            let _ = fresh;
            // Recompute the fresh buffer and diff against the engine output.
            let nf = n as f64;
            let mut p32 = FftPlanner::<f32>::new();
            let fft32 = p32.plan_fft_inverse(n);
            let lut = HannLut::new(n);
            let mut fbuf = vec![0.0_f64; 52_920];
            for m in 0..(52_920 / hsz) {
                let phi = 2.0 * pi * kfrac * (m as f64) * (h as f64) / (nf);
                let mut spec = vec![Complex::<f32>::new(0.0, 0.0); n];
                let k_frac = kfrac as f32;
                let k_center = k_frac.round() as isize;
                let lo = 1isize.max(k_center - RADIUS as isize);
                let hi = ((n / 2 - 1) as isize).min(k_center + RADIUS as isize);
                let angle = (phi - pi / 2.0) as f32;
                let c = angle.cos();
                let s32 = angle.sin();
                let mag = 0.5 * (2.0 * H as f32 / n as f32);
                for k in lo..=hi {
                    let w = lut.lookup(k as f32 - k_frac);
                    if w == 0.0 {
                        continue;
                    }
                    spec[k as usize].re += mag * w * c;
                    spec[k as usize].im += mag * w * s32;
                }
                let nyq = n / 2;
                for k in (1..nyq).step_by(2) {
                    spec[k] = -spec[k];
                }
                for k in 1..nyq {
                    spec[n - k] = spec[k].conj();
                }
                fft32.process(&mut spec);
                let off = m * hsz;
                for i in 0..n {
                    if off + i < 52_920 {
                        fbuf[off + i] += spec[i].re as f64;
                    }
                }
            }
            let mut maxd = 0.0_f64;
            let mut argmaxd = 0usize;
            for t in 20_000..50_000 {
                let d = (fbuf[t] - x[t] as f64).abs();
                if d > maxd {
                    maxd = d;
                    argmaxd = t;
                }
            }
            eprintln!(
                "fresh-vs-engine max|diff| = {:.4} @ t={} (fund scale ~{})",
                maxd,
                argmaxd,
                goertzel(&x[20_000..50_000], 440.0f32, FS)
            );
            // Print both signals at a few points to inspect alignment.
            for t in [25_000, 25_001, 25_002, 25_003, 25_004, 25_005] {
                eprintln!("t={}: fresh={:.4} engine={:.4}", t, fbuf[t], x[t] as f64);
            }
            // Search for the best integer time shift d such that x[t] ~= fbuf[t+d].
            {
                let lo = 20_000usize;
                let hi = 40_000usize;
                let mut best_d = 0i64;
                let mut best_rms = f64::MAX;
                for d in -60i64..=60 {
                    let mut acc = 0.0_f64;
                    let mut cnt = 0.0_f64;
                    for t in lo..hi {
                        let td = (t as i64 + d) as usize;
                        if td < fbuf.len() {
                            let diff = x[t] as f64 - fbuf[td];
                            acc += diff * diff;
                            cnt += 1.0;
                        }
                    }
                    let rms = (acc / cnt).sqrt();
                    if rms < best_rms {
                        best_rms = rms;
                        best_d = d;
                    }
                }
                eprintln!(
                    "best time shift d={} (x[t] ~= fbuf[t{}{}]), rms={:.4}",
                    best_d,
                    if best_d >= 0 { "+" } else { "" },
                    best_d,
                    best_rms
                );
                // Normalize the engine output by the sustain level (0.8) and
                // re-search, to isolate the pure OLA difference.
                let xs: Vec<f64> = x[lo..hi].iter().map(|&v| (v as f64) / 0.8).collect();
                let fb: Vec<f64> = fbuf[0..fbuf.len()].to_vec();
                let mut best_d2 = 0i64;
                let mut best_rms2 = f64::MAX;
                for d in -60i64..=60 {
                    let mut acc = 0.0_f64;
                    let mut cnt = 0.0_f64;
                    for (i, t) in (lo..hi).enumerate() {
                        let td = (t as i64 + d) as usize;
                        if td < fb.len() {
                            let diff = xs[i] - fb[td];
                            acc += diff * diff;
                            cnt += 1.0;
                        }
                    }
                    let rms = (acc / cnt).sqrt();
                    if rms < best_rms2 {
                        best_rms2 = rms;
                        best_d2 = d;
                    }
                }
                eprintln!(
                    "normalized (x/0.8): best d={}, rms={:.4}",
                    best_d2, best_rms2
                );
            }
            // Measure the fresh buffer's comb on the SAME sustained window as
            // the engine (middle third) to rule out a window-length artifact.
            {
                let fs32 = FS;
                let sstart = 52_920 / 3;
                let send = 2 * 52_920 / 3;
                let s32: Vec<f32> = fbuf[sstart..send].iter().map(|&v| v as f32).collect();
                let fund = goertzel(&s32, 440.0f32, fs32);
                let mut max_sb = 0.0_f32;
                for k in 1..=40 {
                    for sgn in [-1.0_f32, 1.0] {
                        let f = 440.0f32 + sgn * (k as f32) * (FS / (H as f32));
                        if f > 0.0 && f < FS / 2.0 {
                            let amp = goertzel(&s32, f, fs32);
                            if amp > max_sb {
                                max_sb = amp;
                            }
                        }
                    }
                }
                let ratio = (max_sb / fund) as f64;
                eprintln!(
                    "fresh-buf sustained : comb {:>7.1} dB",
                    20.0 * ratio.log10()
                );
            }
        }
    }

    #[test]
    fn adsr_shape() {
        let a = Adsr::default();
        assert_eq!(a.level(0.0, None), 0.0);
        assert!((a.level(0.005, None) - 0.5).abs() < 1e-4);
        assert!((a.level(a.attack, None) - 1.0).abs() < 1e-4);
        assert!((a.level(a.attack + 0.05, None) - 0.9).abs() < 1e-4);
        assert!((a.level(0.5, None) - a.sustain).abs() < 1e-5);
        assert!((a.level(0.5, Some(0.0)) - a.sustain).abs() < 1e-5);
        assert!((a.level(0.5, Some(0.1)) - a.sustain * 0.5).abs() < 1e-4);
        assert_eq!(a.level(0.5, Some(a.release)), 0.0);
        assert_eq!(a.level(-0.1, None), 0.0);
    }

    /// Changing sustain changes the steady-state level.
    #[test]
    fn adsr_sustain_changes_level() {
        let mut e = engine();
        e.set_waveform(Waveform::Sine);
        e.set_sustain(0.5);
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920); // 1.2 s
        let amp = peak_amp(sustained(&x));
        assert!((amp - 0.5 * OUTPUT_GAIN).abs() < 0.05, "sustain amp {amp}");
    }

    /// A longer release keeps a note ringing well past the default release.
    #[test]
    fn adsr_release_extends_decay() {
        let mut e = engine();
        e.set_waveform(Waveform::Sine);
        e.note_on(69, 127, 0);
        e.set_release(1.0);
        e.note_off(69, 22_050); // 0.5 s
        let x = render_total(&mut e, 66_150); // 1.5 s
        // 0.5 s into a 1.0 s release, the level is ~half the sustain.
        let tail = &x[44_100..46_305]; // 1.0..1.05 s
        assert!(peak_amp(tail) > 0.05, "tail too quiet: {}", peak_amp(tail));
    }

    /// A long attack ramps the level up instead of popping to full.
    #[test]
    fn adsr_attack_ramps() {
        let mut e = engine();
        e.set_waveform(Waveform::Sine);
        e.set_attack(1.0);
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920); // 1.2 s
        let early = peak_amp(&x[4_410..8_820]); // 0.1..0.2 s (mid-attack)
        let late = peak_amp(&x[48_510..52_920]); // 1.1..1.2 s (attack done)
        assert!(early < 0.4 * late, "early {early} not well below late {late}");
    }

    #[test]
    fn sine_steady_amplitude() {
        let mut e = engine();
        e.set_waveform(Waveform::Sine);
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920); // 1.2 s
        // Steady-state level is the sustain value (0.8) times vel (1.0),
        // trimmed by the default output gain.
        let amp = peak_amp(sustained(&x));
        assert!((amp - ADSR_S * OUTPUT_GAIN).abs() < 0.05, "sine amp {amp}");
    }

    #[test]
    fn square_steady_amplitude() {
        let mut e = engine();
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920);
        // Band-limited square: Gibbs overshoot (~1.09x ideal) plus OLA
        // accumulation over 49 fractional-bin harmonics -> ~1.18x ideal,
        // times sustain ~= 0.94, trimmed by the output gain.
        let amp = peak_amp(sustained(&x));
        assert!((amp - 0.94 * OUTPUT_GAIN).abs() < 0.06, "square amp {amp}");
    }

    #[test]
    fn triangle_steady_amplitude() {
        let mut e = engine();
        e.set_waveform(Waveform::Triangle);
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920);
        // Triangle series sums to a peak of 1.0, times sustain, trimmed by
        // the output gain.
        let amp = peak_amp(sustained(&x));
        assert!((amp - ADSR_S * OUTPUT_GAIN).abs() < 0.06, "triangle amp {amp}");
    }

    #[test]
    fn velocity_scales_output() {
        let mut e = engine();
        e.note_on(69, 127, 0);
        let full = render_total(&mut e, 52_920);
        let mut e = engine();
        e.note_on(69, 63, 0);
        let half = render_total(&mut e, 52_920);
        let ratio = peak_amp(sustained(&half)) / peak_amp(sustained(&full));
        assert!((ratio - 63.0 / 127.0).abs() < 0.02, "velocity ratio {ratio}");
    }

    #[test]
    fn soft_clip_identity_below_knee() {
        // 0.000 ..= 0.950 (the knee): must be the exact identity.
        for i in 0..=950 {
            let x = i as f32 / 1000.0;
            assert_eq!(soft_clip(x), x, "x={x}");
            assert_eq!(soft_clip(-x), -x, "x={x}");
        }
    }

    #[test]
    fn soft_clip_bounded_monotonic() {
        let mut prev = f32::NEG_INFINITY;
        for i in 0..=2000 {
            let x = -10.0 + (i as f32) * (20.0 / 2000.0); // -10..=10
            let y = soft_clip(x);
            assert!(y > -1.0 && y < 1.0, "unbounded y={y} for x={x}");
            assert!(y + 1e-6 >= prev, "not monotonic at x={x}: {y} < {prev}");
            prev = y;
        }
        // Extreme inputs still stay strictly inside the rails.
        assert!(soft_clip(1e6).abs() < 1.0);
        assert!(soft_clip(-1e6).abs() < 1.0);
    }

    /// The default output trim is -3 dB.
    #[test]
    fn output_gain_is_minus_3_db() {
        let db = 20.0 * OUTPUT_GAIN.log10();
        assert!((db + 3.0).abs() < 1e-4, "trim is {db} dB, expected -3");
    }

    /// Two full-velocity notes sum well above 1.0 raw; the output must be
    /// smoothly limited just under the (trimmed) rail, never pinned at it.
    #[test]
    fn two_notes_do_not_hard_clip() {
        let mut e = engine();
        e.set_waveform(Waveform::Square);
        e.note_on(69, 127, 0); // 440 Hz
        e.note_on(81, 127, 0); // 880 Hz (exact octave: peaks align every period)
        let x = render_total(&mut e, 52_920);
        let s = sustained(&x);
        let max_abs = s.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        // soft_clip < 1.0 always, so the trimmed output is < OUTPUT_GAIN.
        assert!(max_abs < OUTPUT_GAIN, "hard-clipped at {max_abs}");
        assert!(
            max_abs > 0.95 * OUTPUT_GAIN,
            "clipper not engaging: {max_abs}"
        );
    }

    #[test]
    fn output_is_dc_free() {
        let mut e = engine();
        e.note_on(69, 127, 0);
        let x = render_total(&mut e, 52_920);
        let s = sustained(&x);
        let mean = s.iter().sum::<f32>() / s.len() as f32;
        assert!(mean.abs() < 1e-3, "dc {mean}");
    }

    #[test]
    fn harmonics_stay_below_bandlimit() {
        let mut e = engine();
        e.note_on(69, 127, 0); // 440 Hz square, strongest harmonic 49th at ~21.5 kHz
        let x = render_total(&mut e, 52_920);
        let s = sustained(&x);
        let fundamental = goertzel(s, 440.0, FS);
        // 51st harmonic (22.44 kHz) would exceed the Nyquist margin: must be absent.
        let above = goertzel(s, 22_440.0, FS);
        assert!(above < 0.02 * fundamental, "leak {above} vs {fundamental}");
    }

    #[test]
    fn superposition_of_two_voices() {
        // Velocity 32 keeps two summed square voices (peaks ~0.26 each) well
        // below the render() clamp at 1.0, so linearity isn't confounded by
        // clipping. (The 330 Hz square has a fuller harmonic set, so its peak
        // is higher than the 440 Hz one; together they exceed 1.0 even at 63.)
        let n = 52_920;
        let mut a = engine();
        a.note_on(67, 32, 0); // 330 Hz
        let xa = render_total(&mut a, n);
        let mut b = engine();
        b.note_on(69, 32, 0); // 440 Hz
        let xb = render_total(&mut b, n);
        let mut c = engine();
        c.note_on(67, 32, 0);
        c.note_on(69, 32, 0);
        let xc = render_total(&mut c, n);
        let diff = (0..n)
            .map(|i| (xc[i] - (xa[i] + xb[i])).abs())
            .fold(0.0f32, f32::max);
        assert!(diff < 1e-3, "max deviation {diff}");
    }

    #[test]
    fn glide_stays_continuous() {
        let mut e = engine();
        e.note_on(69, 127, 0);
        let total = 3 * (FS as usize); // 3 s
        let bend_end = (FS as u64) / 2; // ramp for the first second
        let mut all = Vec::with_capacity(total);
        let mut i = 0usize;
        while i < total {
            let n = (total - i).min(256);
            let pos = e.position();
            if pos < bend_end {
                let frac = pos as f32 / bend_end as f32;
                let value = (8192.0 + (16383.0 - 8192.0) * frac) as u16; // 0 -> +12 st
                e.set_bend(value, pos);
            }
            let mut out = vec![0.0f32; n];
            e.render(&mut out);
            all.extend(out);
            i += n;
        }
        // Max sample-to-sample delta during the glide must not exceed the
        // steady (post-glide) level: no clicks or phase discontinuities.
        let delta = |x: &[f32]| -> f32 {
            x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max)
        };
        let steady = delta(&all[total - FS as usize..]);
        let glide = delta(&all[FS as usize / 4..total - FS as usize]);
        assert!(glide < steady * 1.5, "glide delta {glide} vs steady {steady}");
    }

    #[test]
    fn release_decays_to_silence() {
        let mut e = engine();
        e.note_on(69, 127, 0);
        e.note_off(69, (0.5 * FS) as u64);
        let x = render_total(&mut e, (1.5 * FS) as usize);
        // Release is 0.2 s: silent well before the end.
        let tail = &x[((1.1 * FS) as usize)..];
        let max = tail.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(max < 1e-3, "tail level {max}");
        assert_eq!(e.test_voice_count(), 0, "voice not retired");
    }

    #[test]
    fn polyphony_cap_evicts_oldest() {
        let mut e = engine();
        for k in 0..=MAX_VOICES as u8 {
            e.note_on(40 + k, 100, 0);
        }
        assert_eq!(e.test_voice_count(), MAX_VOICES);
        assert_eq!(e.test_voice_start(40 + MAX_VOICES as u8), Some(0));
        assert_eq!(e.test_voice_start(40), None);
    }

    #[test]
    fn note_on_replaces_same_key() {
        let mut e = engine();
        e.note_on(60, 127, 0);
        e.note_on(60, 127, 1000);
        assert_eq!(e.test_voice_count(), 1);
        assert_eq!(e.test_voice_start(60), Some(1000));
    }

    #[test]
    fn short_note_ignores_late_release() {
        let mut e = engine();
        e.note_off(60, 0); // no voice: no-op
        e.note_on(60, 127, 100);
        e.note_off(60, 200);
        assert_eq!(e.test_voice_release(60), Some(200));
    }
}
