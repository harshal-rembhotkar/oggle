//! Adaptive noise-floor energy + zero-crossing-rate VAD.

use super::Vad;

/// Configuration for [`EnergyVad`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnergyVadConfig {
    /// Minimum absolute RMS floor (in `i16` units, e.g. `120.0` ≈ -49 dBFS) so pure
    /// digital silence does not trigger on quantization noise.
    pub min_rms: f32,
    /// SNR (dB above adaptive noise floor) mapped to probability 0.5.
    pub snr_midpoint_db: f32,
    /// Logistic steepness (higher = sharper transition around `snr_midpoint_db`).
    pub slope: f32,
    /// Smoothing factor when noise floor decreases (fast tracking).
    pub floor_down_alpha: f32,
    /// Smoothing factor when noise floor increases during non-speech (slow tracking).
    pub floor_up_alpha: f32,
}

impl Default for EnergyVadConfig {
    fn default() -> Self {
        Self {
            min_rms: 150.0,
            snr_midpoint_db: 8.0,
            slope: 0.6,
            floor_down_alpha: 0.15,
            floor_up_alpha: 0.01,
        }
    }
}

/// Lightweight, allocation-free energy VAD with adaptive noise-floor estimation.
#[derive(Clone, Debug)]
pub struct EnergyVad {
    cfg: EnergyVadConfig,
    noise_floor_rms: f32,
}

impl EnergyVad {
    /// Creates a new `EnergyVad`, sanitizing non-finite or out-of-range parameters.
    pub fn new(mut cfg: EnergyVadConfig) -> Self {
        let def = EnergyVadConfig::default();
        cfg.min_rms = if cfg.min_rms.is_finite() {
            cfg.min_rms.max(1.0)
        } else {
            def.min_rms
        };
        if !cfg.snr_midpoint_db.is_finite() {
            cfg.snr_midpoint_db = def.snr_midpoint_db;
        }
        cfg.slope = if cfg.slope.is_finite() {
            cfg.slope.max(0.01)
        } else {
            def.slope
        };
        cfg.floor_down_alpha = if cfg.floor_down_alpha.is_finite() {
            cfg.floor_down_alpha.clamp(0.0, 1.0)
        } else {
            def.floor_down_alpha
        };
        cfg.floor_up_alpha = if cfg.floor_up_alpha.is_finite() {
            cfg.floor_up_alpha.clamp(0.0, 1.0)
        } else {
            def.floor_up_alpha
        };
        Self {
            noise_floor_rms: cfg.min_rms,
            cfg,
        }
    }

    /// Current estimated background noise RMS.
    pub fn noise_floor_rms(&self) -> f32 {
        self.noise_floor_rms
    }
}

impl Default for EnergyVad {
    fn default() -> Self {
        Self::new(EnergyVadConfig::default())
    }
}

impl Vad for EnergyVad {
    fn speech_probability(&mut self, frame_16k: &[i16]) -> f32 {
        if frame_16k.is_empty() {
            return 0.0;
        }
        let mut energy = 0.0f64;
        let mut zcr = 0u32;
        let mut prev = frame_16k[0];
        for &s in frame_16k {
            let v = f64::from(s);
            energy += v * v;
            if (s >= 0) != (prev >= 0) {
                zcr += 1;
            }
            prev = s;
        }
        let rms = (energy / frame_16k.len() as f64).sqrt() as f32;
        let zcr_rate = zcr as f32 / frame_16k.len() as f32;

        if rms < self.noise_floor_rms {
            self.noise_floor_rms += self.cfg.floor_down_alpha * (rms - self.noise_floor_rms);
        } else if rms < self.noise_floor_rms * 2.5 {
            self.noise_floor_rms += self.cfg.floor_up_alpha * (rms - self.noise_floor_rms);
        }
        self.noise_floor_rms = self.noise_floor_rms.max(self.cfg.min_rms);

        if rms < self.cfg.min_rms * 1.2 {
            return 0.0;
        }

        let snr_db = 20.0 * (rms / self.noise_floor_rms).log10();
        let mut prob = 1.0 / (1.0 + (-(snr_db - self.cfg.snr_midpoint_db) * self.cfg.slope).exp());
        // Penalize pure DC / ultra-high-frequency impulse artifacts (speech ZCR at 16 kHz is ~0.02..0.45).
        if !(0.005..=0.55).contains(&zcr_rate) {
            prob *= 0.25;
        }
        prob.clamp(0.0, 1.0)
    }

    fn reset(&mut self) {
        self.noise_floor_rms = self.cfg.min_rms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f64, amp: f64, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| ((2.0 * std::f64::consts::PI * freq * i as f64 / 16_000.0).sin() * amp) as i16)
            .collect()
    }

    #[test]
    fn separates_speech_tone_from_silence_and_noise() {
        let mut vad = EnergyVad::default();
        let silence = vec![0i16; 320];
        for _ in 0..10 {
            assert!(vad.speech_probability(&silence) < 0.1);
        }
        let speech = tone(300.0, 4000.0, 320);
        assert!(vad.speech_probability(&speech) > 0.85);
    }

    #[test]
    fn sanitizes_zero_or_nan_config() {
        let mut vad = EnergyVad::new(EnergyVadConfig {
            min_rms: 0.0,
            snr_midpoint_db: f32::NAN,
            slope: f32::NAN,
            floor_down_alpha: -1.0,
            floor_up_alpha: 2.0,
        });
        let p = vad.speech_probability(&tone(300.0, 4000.0, 320));
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));
    }
}
