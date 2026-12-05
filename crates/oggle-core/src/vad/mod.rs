//! Trait-based Voice Activity Detection (VAD) with hysteresis, hangover, and pre-roll.
//!
//! - [`Vad`]: minimal hot-path trait (`speech_probability` in `[0, 1]`, allocation-free).
//! - [`EnergyVad`]: adaptive noise-floor RMS + zero-crossing detector.
//! - [`SpectralVad`]: WebRTC-style 6-band speech/noise log-likelihood detector with 4 modes.
//! - [`VadGate`]: wraps any [`Vad`] with onset confirmation, hangover, and a fixed pre-roll ring.
//!
//! External ML backends (such as Silero VAD via ONNX Runtime) can implement [`Vad`] directly.

mod energy;
mod spectral;

pub use energy::{EnergyVad, EnergyVadConfig};
pub use spectral::{SpectralVad, VadMode};

/// Hot-path Voice Activity Detector trait.
///
/// Implementations must not allocate, lock, or block in [`speech_probability`](Self::speech_probability).
pub trait Vad {
    /// Evaluates one mono frame (standard: 20 ms = 320 samples at 16 kHz) and returns a
    /// speech probability in `[0.0, 1.0]`.
    fn speech_probability(&mut self, frame_16k: &[i16]) -> f32;

    /// Resets internal adaptive state.
    fn reset(&mut self);
}

/// Configuration for [`VadGate`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadGateConfig {
    /// Upper probability threshold to enter speech (`[0, 1]`).
    pub speech_threshold: f32,
    /// Lower probability threshold to stay in speech (hysteresis).
    pub release_threshold: f32,
    /// Consecutive speech frames required to confirm onset (reduces click false triggers).
    pub min_speech_frames: usize,
    /// Trailing silence frames kept active as speech before transitioning back to silence.
    pub hangover_frames: usize,
    /// Number of pre-speech frames retained in the pre-roll ring.
    pub pre_roll_frames: usize,
    /// Frame size in samples (320 = 20 ms at 16 kHz).
    pub frame_samples: usize,
}

impl Default for VadGateConfig {
    fn default() -> Self {
        Self {
            speech_threshold: 0.5,
            release_threshold: 0.35,
            min_speech_frames: 2,
            hangover_frames: 15, // 300 ms at 20 ms/frame
            pre_roll_frames: 10, // 200 ms at 20 ms/frame
            frame_samples: 320,
        }
    }
}

/// Gate state after evaluating a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadState {
    /// Non-speech.
    Silence,
    /// First frame on which speech onset was confirmed (pre-roll is ready to drain).
    SpeechStart,
    /// Ongoing active speech.
    Speech,
    /// Speech dropped below threshold; still within hangover window.
    Hangover,
    /// Hangover expired; speech segment ended on this frame.
    SpeechEnd,
}

impl VadState {
    /// Returns `true` while inside an active speech span (`SpeechStart`, `Speech`, `Hangover`).
    #[inline]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::SpeechStart | Self::Speech | Self::Hangover)
    }
}

/// Per-frame output of [`VadGate::process`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadFrame {
    /// Raw probability returned by the underlying [`Vad`].
    pub probability: f32,
    /// Resulting gate state.
    pub state: VadState,
}

/// Wraps any [`Vad`] with onset confirmation, hysteresis, hangover, and a preallocated
/// pre-roll ring buffer. Zero heap allocations during [`process`](Self::process).
#[derive(Debug)]
pub struct VadGate<V: Vad> {
    vad: V,
    cfg: VadGateConfig,
    active: bool,
    onset_count: usize,
    hangover_left: usize,
    // Fixed pre-roll circular buffer storing up to `ring_cap` frames of `frame_samples`.
    ring: Box<[i16]>,
    ring_cap: usize,
    ring_head: usize,
    ring_len: usize,
}

impl<V: Vad> VadGate<V> {
    /// Creates a gate wrapping `vad`. Allocates the pre-roll ring once.
    pub fn new(vad: V, cfg: VadGateConfig) -> Self {
        let frame_samples = cfg.frame_samples.max(1);
        let min_speech = cfg.min_speech_frames.max(1);
        // Hold pre_roll + pending onset confirmation frames (`min_speech - 1`) so none of
        // the speech onset is lost, while `pre_roll_frames=0, min_speech=1` buffers 0 frames.
        let ring_cap = cfg.pre_roll_frames + (min_speech - 1);
        Self {
            vad,
            cfg: VadGateConfig {
                frame_samples,
                min_speech_frames: min_speech,
                ..cfg
            },
            active: false,
            onset_count: 0,
            hangover_left: 0,
            ring: vec![0i16; ring_cap * frame_samples].into_boxed_slice(),
            ring_cap,
            ring_head: 0,
            ring_len: 0,
        }
    }

    /// Underlying detector reference.
    pub fn vad(&self) -> &V {
        &self.vad
    }

    /// Gate configuration.
    pub fn config(&self) -> VadGateConfig {
        self.cfg
    }

    /// Number of frames currently held in the pre-roll ring.
    pub fn pre_roll_len(&self) -> usize {
        self.ring_len
    }

    /// Returns `true` while the gate is latched in active speech or hangover.
    pub fn is_speech(&self) -> bool {
        self.active
    }

    /// Resets the gate and underlying VAD without reallocating.
    pub fn reset(&mut self) {
        self.vad.reset();
        self.active = false;
        self.onset_count = 0;
        self.hangover_left = 0;
        self.ring_head = 0;
        self.ring_len = 0;
    }

    /// Evaluates one frame (`frame_16k.len() == cfg.frame_samples`). Allocation-free.
    pub fn process(&mut self, frame_16k: &[i16]) -> VadFrame {
        let raw = self.vad.speech_probability(frame_16k);
        let prob = if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let state = if !self.active {
            if prob >= self.cfg.speech_threshold {
                self.onset_count += 1;
                if self.onset_count >= self.cfg.min_speech_frames {
                    self.active = true;
                    self.hangover_left = self.cfg.hangover_frames;
                    self.onset_count = 0;
                    VadState::SpeechStart
                } else {
                    self.push_pre_roll(frame_16k);
                    VadState::Silence
                }
            } else {
                self.onset_count = 0;
                self.push_pre_roll(frame_16k);
                VadState::Silence
            }
        } else if prob >= self.cfg.release_threshold {
            self.hangover_left = self.cfg.hangover_frames;
            VadState::Speech
        } else if self.hangover_left > 0 {
            self.hangover_left -= 1;
            VadState::Hangover
        } else {
            self.active = false;
            self.ring_len = 0;
            self.ring_head = 0;
            self.push_pre_roll(frame_16k);
            VadState::SpeechEnd
        };

        VadFrame {
            probability: prob,
            state,
        }
    }

    /// Drains all buffered pre-roll frames in chronological order (oldest first) via
    /// `on_frame`, without allocating. Typically called right after [`VadState::SpeechStart`].
    pub fn drain_pre_roll<F: FnMut(&[i16])>(&mut self, mut on_frame: F) -> usize {
        if self.ring_cap == 0 || self.ring_len == 0 {
            return 0;
        }
        let fs = self.cfg.frame_samples;
        let count = self.ring_len;
        let oldest = (self.ring_head + self.ring_cap - count) % self.ring_cap;
        for i in 0..count {
            let slot = (oldest + i) % self.ring_cap;
            let base = slot * fs;
            on_frame(&self.ring[base..base + fs]);
        }
        self.ring_len = 0;
        self.ring_head = 0;
        count
    }

    fn push_pre_roll(&mut self, frame: &[i16]) {
        if self.ring_cap == 0 {
            return;
        }
        let fs = self.cfg.frame_samples;
        let base = self.ring_head * fs;
        let n = frame.len().min(fs);
        self.ring[base..base + n].copy_from_slice(&frame[..n]);
        if n < fs {
            self.ring[base + n..base + fs].fill(0);
        }
        self.ring_head = (self.ring_head + 1) % self.ring_cap;
        if self.ring_len < self.ring_cap {
            self.ring_len += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedVad(f32);
    impl Vad for FixedVad {
        fn speech_probability(&mut self, _: &[i16]) -> f32 {
            self.0
        }
        fn reset(&mut self) {}
    }

    #[test]
    fn gate_pre_roll_onset_and_hangover() {
        let mut gate = VadGate::new(
            FixedVad(0.0),
            VadGateConfig {
                min_speech_frames: 2,
                hangover_frames: 3,
                pre_roll_frames: 2,
                frame_samples: 4,
                ..VadGateConfig::default()
            },
        );

        // 3 silence frames -> pre-roll ring holds frames [0, 1, 2] (cap = 2 + 2 = 4).
        for i in 1i16..=3 {
            let r = gate.process(&[i; 4]);
            assert_eq!(r.state, VadState::Silence);
        }
        // 1st speech frame (below min_speech_frames=2) -> still Silence, buffered in pre-roll.
        gate.vad.0 = 0.9;
        assert_eq!(gate.process(&[10; 4]).state, VadState::Silence);
        // 2nd speech frame -> SpeechStart!
        assert_eq!(gate.process(&[11; 4]).state, VadState::SpeechStart);

        let mut drained = Vec::new();
        let n = gate.drain_pre_roll(|f| drained.push(f[0]));
        assert_eq!(n, 3);
        assert_eq!(drained, vec![2, 3, 10]);

        // Drop back to silence -> 3 Hangover frames, then SpeechEnd.
        gate.vad.0 = 0.0;
        for _ in 0..3 {
            assert_eq!(gate.process(&[0; 4]).state, VadState::Hangover);
        }
        assert_eq!(gate.process(&[0; 4]).state, VadState::SpeechEnd);
        assert_eq!(gate.process(&[0; 4]).state, VadState::Silence);
    }

    #[test]
    fn gate_sanitizes_nan_probability() {
        let mut gate = VadGate::new(FixedVad(f32::NAN), VadGateConfig::default());
        let f = gate.process(&[0; 320]);
        assert_eq!(f.probability, 0.0);
        assert_eq!(f.state, VadState::Silence);
        assert!(!gate.is_speech());
    }
}
