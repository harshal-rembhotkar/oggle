//! WebRTC-style 6-band spectral Voice Activity Detector (pure Rust, allocation-free).
//!
//! Splits 16 kHz mono frames into 6 contiguous speech bands covering 80–4000 Hz using
//! 2nd-order RBJ biquad bandpass filters (zero spectral blind spots), tracks an adaptive
//! noise floor per band, and maps the aggregated speech-band SNR to `[0.0, 1.0]`.

use super::Vad;

const NUM_BANDS: usize = 6;
/// Contiguous speech sub-bands: `(center_hz, Q)` spanning 80–4000 Hz at 16 kHz.
const BANDS: [(f64, f64); NUM_BANDS] = [
    (165.0, 1.0),  // ~80..250 Hz
    (375.0, 1.5),  // ~250..500 Hz
    (750.0, 1.5),  // ~500..1000 Hz
    (1500.0, 1.5), // ~1000..2000 Hz
    (2500.0, 2.5), // ~2000..3000 Hz
    (3500.0, 3.5), // ~3000..4000 Hz
];
const BAND_WEIGHTS: [f32; NUM_BANDS] = [0.16, 0.24, 0.24, 0.18, 0.12, 0.06];

/// Operating aggressiveness mode (mirrors WebRTC VAD modes 0..=3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VadMode {
    /// Most sensitive (least aggressive filtering of non-speech).
    Quality,
    /// Moderate filtering.
    #[default]
    LowBitrate,
    /// Aggressive rejection of background noise.
    Aggressive,
    /// Very aggressive rejection of non-speech.
    VeryAggressive,
}

impl VadMode {
    const fn snr_midpoint_db(self) -> f32 {
        match self {
            Self::Quality => 6.0,
            Self::LowBitrate => 9.0,
            Self::Aggressive => 12.5,
            Self::VeryAggressive => 16.0,
        }
    }

    const fn min_rms(self) -> f32 {
        match self {
            Self::Quality => 100.0,
            Self::LowBitrate => 150.0,
            Self::Aggressive => 220.0,
            Self::VeryAggressive => 320.0,
        }
    }
}

/// Direct Form II Transposed 2nd-order bandpass biquad (0 dB peak gain).
#[derive(Clone, Copy, Debug)]
struct Biquad {
    b0: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn bandpass(sample_rate: f64, center_hz: f64, q: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * center_hz / sample_rate;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (alpha / a0) as f32,
            b2: (-alpha / a0) as f32,
            a1: (-2.0 * w0.cos() / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = -self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Multi-band spectral VAD with adaptive per-band noise tracking.
#[derive(Clone, Debug)]
pub struct SpectralVad {
    mode: VadMode,
    filters: [Biquad; NUM_BANDS],
    band_noise: [f32; NUM_BANDS],
}

impl SpectralVad {
    /// Creates a `SpectralVad` configured for 16 kHz mono frames.
    pub fn new(mode: VadMode) -> Self {
        let filters = std::array::from_fn(|i| Biquad::bandpass(16_000.0, BANDS[i].0, BANDS[i].1));
        let floor_min = mode.min_rms() * mode.min_rms() * 0.05;
        Self {
            mode,
            filters,
            band_noise: [floor_min; NUM_BANDS],
        }
    }

    /// Operating mode.
    pub fn mode(&self) -> VadMode {
        self.mode
    }
}

impl Default for SpectralVad {
    fn default() -> Self {
        Self::new(VadMode::default())
    }
}

impl Vad for SpectralVad {
    fn speech_probability(&mut self, frame_16k: &[i16]) -> f32 {
        let n = frame_16k.len();
        if n == 0 {
            return 0.0;
        }

        let mut total_e = 0.0f64;
        let mut band_e = [0.0f64; NUM_BANDS];
        for &s in frame_16k {
            let x = f32::from(s);
            total_e += f64::from(x) * f64::from(x);
            for (b, filt) in self.filters.iter_mut().enumerate() {
                let y = filt.process(x);
                band_e[b] += f64::from(y) * f64::from(y);
            }
        }
        let inv_n = 1.0 / n as f64;
        let rms = (total_e * inv_n).sqrt() as f32;
        let mut band_power = [0.0f32; NUM_BANDS];
        for (dst, &e) in band_power.iter_mut().zip(&band_e) {
            *dst = (e * inv_n) as f32;
        }

        let floor_min = self.mode.min_rms() * self.mode.min_rms() * 0.05;
        for (nf, &p) in self.band_noise.iter_mut().zip(&band_power) {
            if p < *nf {
                *nf += 0.15 * (p - *nf);
            } else if p < *nf * 3.0 {
                *nf += 0.01 * (p - *nf);
            }
            *nf = nf.max(floor_min);
        }

        if rms < self.mode.min_rms() {
            return 0.0;
        }

        let mut weighted_snr_db = 0.0f32;
        let mut max_band_db = f32::NEG_INFINITY;
        for b in 0..NUM_BANDS {
            let snr_db = (10.0 * ((band_power[b] + 1.0) / (self.band_noise[b] + 1.0)).log10())
                .clamp(-10.0, 35.0);
            weighted_snr_db += BAND_WEIGHTS[b] * snr_db;
            if snr_db > max_band_db {
                max_band_db = snr_db;
            }
        }
        let score_db = 0.55 * weighted_snr_db + 0.45 * max_band_db;

        let mid = self.mode.snr_midpoint_db();
        (1.0 / (1.0 + (-(score_db - mid) * 0.45).exp())).clamp(0.0, 1.0)
    }

    fn reset(&mut self) {
        for f in &mut self.filters {
            f.reset();
        }
        let floor_min = self.mode.min_rms() * self.mode.min_rms() * 0.05;
        self.band_noise = [floor_min; NUM_BANDS];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SimRng;

    fn voiced_speech_frame(frame_idx: usize, amp: f64) -> Vec<i16> {
        // Synthetic voiced speech spanning multiple bands (300/700/1400 Hz).
        (0..320)
            .map(|i| {
                let t = (frame_idx * 320 + i) as f64 / 16_000.0;
                let s = 0.45 * (2.0 * std::f64::consts::PI * 300.0 * t).sin()
                    + 0.35 * (2.0 * std::f64::consts::PI * 700.0 * t).sin()
                    + 0.20 * (2.0 * std::f64::consts::PI * 1400.0 * t).sin();
                (s * amp).clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
            })
            .collect()
    }

    fn low_noise_frame(rng: &mut SimRng, amp: f64) -> Vec<i16> {
        (0..320)
            .map(|_| ((rng.next_f64() * 2.0 - 1.0) * amp) as i16)
            .collect()
    }

    #[test]
    fn precision_and_recall_on_labeled_synthetic_clip() {
        let mut rng = SimRng::new(99);
        let mut vad = SpectralVad::new(VadMode::LowBitrate);
        let mut tp = 0u32;
        let mut fp = 0u32;
        let mut fn_ = 0u32;
        for f in 0..170usize {
            let is_speech = (30..70).contains(&f) || (100..140).contains(&f);
            let mut frame = low_noise_frame(&mut rng, 180.0);
            if is_speech {
                let sp = voiced_speech_frame(f, 5000.0);
                for (a, b) in frame.iter_mut().zip(sp) {
                    *a = a.saturating_add(b);
                }
            }
            let pred = vad.speech_probability(&frame) >= 0.5;
            match (is_speech, pred) {
                (true, true) => tp += 1,
                (false, true) => fp += 1,
                (true, false) => fn_ += 1,
                (false, false) => {}
            }
        }
        let precision = f64::from(tp) / f64::from(tp + fp).max(1.0);
        let recall = f64::from(tp) / f64::from(tp + fn_).max(1.0);
        assert!(precision > 0.95, "precision too low: {precision:.3}");
        assert!(recall > 0.95, "recall too low: {recall:.3}");
    }

    #[test]
    fn detects_speech_starting_at_frame_zero() {
        let mut vad = SpectralVad::new(VadMode::LowBitrate);
        let speech = voiced_speech_frame(0, 6000.0);
        assert!(
            vad.speech_probability(&speech) > 0.8,
            "speech starting at t=0 must not be swallowed into noise floor"
        );
    }
}
