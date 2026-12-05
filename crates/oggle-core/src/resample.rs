//! Rational polyphase Kaiser-windowed sinc resampler (voice/STT grade, ≥ 70 dB stopband).
//!
//! - Any `from_hz -> to_hz` ratio reduced to `L/M` (8/16/48 kHz pairs give L, M ≤ 6;
//!   44.1 → 48 kHz gives 160/147).
//! - Filter taps and history are allocated in [`Resampler::new`]; [`Resampler::process`]
//!   and [`Resampler::flush`] are allocation-free and deterministic.
//! - The filter's group delay is compensated: output sample 0 is aligned with input
//!   sample 0, and after `flush` exactly `ceil(n_in * to / from)` frames have been produced.

/// Zero crossings on each side of the sinc, measured at the lower of the two rates.
const ZERO_CROSSINGS: usize = 32;
/// Kaiser β (≈ 80 dB stopband).
const KAISER_BETA: f64 = 8.0;
/// Passband edge as a fraction of the lower Nyquist frequency.
const ROLLOFF: f64 = 0.90;

/// Streaming multichannel resampler for interleaved `f32`.
#[derive(Debug, Clone)]
pub struct Resampler {
    from_hz: u32,
    to_hz: u32,
    l: u64,
    m: u64,
    channels: usize,
    /// Taps per phase.
    k: usize,
    /// `taps[p * k + j]`, reversed so it lines up with chronological history.
    taps: Box<[f32]>,
    /// Per channel: `2k` floats (doubled ring for contiguous windows).
    hist: Box<[f32]>,
    hist_pos: usize,
    /// `n * M` for the next output `n`.
    next_t: u64,
    /// Inputs pushed into the filter (real + flush zeros).
    in_count: u64,
    /// Real inputs consumed.
    real_in: u64,
    /// Outputs computed (including discarded warm-up outputs).
    out_count: u64,
    /// Warm-up outputs to discard (group delay).
    discard: u64,
    /// Outputs delivered to the caller.
    emitted: u64,
}

impl Resampler {
    /// Creates a resampler, returning `None` if a rate or `channels` is zero or if the
    /// filter dimensions would overflow.
    pub fn try_new(from_hz: u32, to_hz: u32, channels: usize) -> Option<Self> {
        if from_hz == 0 || to_hz == 0 || channels == 0 {
            return None;
        }
        let g = gcd(u64::from(from_hz), u64::from(to_hz));
        let l = u64::from(to_hz) / g;
        let m = u64::from(from_hz) / g;
        let (k, taps, discard) = if l == m {
            (1, vec![1.0f32].into_boxed_slice(), 0)
        } else {
            design(usize::try_from(l).ok()?, usize::try_from(m).ok()?)?
        };
        let hist_len = 2usize.checked_mul(k)?.checked_mul(channels)?;
        Some(Self {
            from_hz,
            to_hz,
            l,
            m,
            channels,
            k,
            taps,
            hist: vec![0.0; hist_len].into_boxed_slice(),
            hist_pos: 0,
            next_t: 0,
            in_count: 0,
            real_in: 0,
            out_count: 0,
            discard,
            emitted: 0,
        })
    }

    /// Creates a resampler.
    ///
    /// # Panics
    ///
    /// Panics if `from_hz == 0`, `to_hz == 0`, or `channels == 0`. Prefer
    /// [`try_new`](Self::try_new) for untrusted parameters.
    pub fn new(from_hz: u32, to_hz: u32, channels: usize) -> Self {
        Self::try_new(from_hz, to_hz, channels).expect("rates and channels must be > 0")
    }

    /// Input rate.
    pub fn from_hz(&self) -> u32 {
        self.from_hz
    }

    /// Output rate.
    pub fn to_hz(&self) -> u32 {
        self.to_hz
    }

    /// Channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Maximum output frames produced per input frame (size output buffers with this).
    pub fn max_out_per_in(&self) -> usize {
        self.l.div_ceil(self.m) as usize
    }

    /// Output frames that `n_in` input frames produce in total (after `flush`).
    pub fn output_len(&self, n_in: u64) -> u64 {
        let num = u128::from(n_in) * u128::from(self.l);
        num.div_ceil(u128::from(self.m)).min(u128::from(u64::MAX)) as u64
    }

    /// Restores the initial state (keeps the filter).
    pub fn reset(&mut self) {
        self.hist.fill(0.0);
        self.hist_pos = 0;
        self.next_t = 0;
        self.in_count = 0;
        self.real_in = 0;
        self.out_count = 0;
        self.emitted = 0;
    }

    /// Resamples interleaved `input` into `output`.
    ///
    /// Returns `(input_frames_consumed, output_frames_written)`. Consumes as much input as
    /// the output has room for; call again with the remainder.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) -> (usize, usize) {
        let ch = self.channels;
        let in_frames = input.len() / ch;
        let out_frames = output.len() / ch;
        let per_in = self.max_out_per_in();
        let (mut ci, mut co) = (0, 0);
        while ci < in_frames && out_frames - co >= per_in {
            self.push_frame(Some(&input[ci * ch..(ci + 1) * ch]));
            self.real_in += 1;
            ci += 1;
            co += self.emit(&mut output[co * ch..]);
        }
        (ci, co)
    }

    /// Drains the filter tail by feeding silence. Returns output frames written; call until
    /// it returns 0. Afterwards the total output equals [`output_len`](Self::output_len) of
    /// the input consumed. Call [`reset`](Self::reset) before reusing.
    pub fn flush(&mut self, output: &mut [f32]) -> usize {
        let ch = self.channels;
        let out_frames = output.len() / ch;
        let per_in = self.max_out_per_in();
        let target = self.output_len(self.real_in);
        let mut co = 0;
        while self.emitted < target && out_frames - co >= per_in {
            self.push_frame(None);
            co += self.emit(&mut output[co * ch..]);
        }
        co
    }

    fn push_frame(&mut self, frame: Option<&[f32]>) {
        let k = self.k;
        for c in 0..self.channels {
            let s = frame.map_or(0.0, |f| f[c]);
            let h = &mut self.hist[c * 2 * k..(c + 1) * 2 * k];
            h[self.hist_pos] = s;
            h[self.hist_pos + k] = s;
        }
        self.hist_pos = (self.hist_pos + 1) % k;
        self.in_count += 1;
    }

    fn emit(&mut self, out: &mut [f32]) -> usize {
        let k = self.k;
        let ch = self.channels;
        let target = self.output_len(self.real_in);
        let mut written = 0;
        while self.next_t < self.in_count * self.l && self.emitted < target {
            let phase = (self.next_t % self.l) as usize;
            self.next_t += self.m;
            self.out_count += 1;
            if self.out_count <= self.discard {
                continue;
            }
            let taps = &self.taps[phase * k..(phase + 1) * k];
            for c in 0..ch {
                // Window = last k inputs, oldest first.
                let base = c * 2 * k + self.hist_pos;
                let win = &self.hist[base..base + k];
                out[written * ch + c] = dot(taps, win);
            }
            written += 1;
            self.emitted += 1;
        }
        written
    }
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Four accumulators help auto-vectorization; order is fixed, so results are deterministic.
    let mut acc = [0.0f32; 4];
    let chunks = a.len() / 4;
    for i in 0..chunks {
        for j in 0..4 {
            acc[j] += a[4 * i + j] * b[4 * i + j];
        }
    }
    let mut s = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for i in chunks * 4..a.len() {
        s += a[i] * b[i];
    }
    s
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Bessel I0 by power series (converges quickly for β ≤ 20).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Builds the reversed polyphase filter bank. Returns `(taps_per_phase, taps, discard)`.
fn design(l: usize, m: usize) -> Option<(usize, Box<[f32]>, u64)> {
    let up = l.max(m);
    // Choose the filter center as an exact multiple of `m` so the group delay is an exact
    // integer number of output samples (`discard`), giving zero phase offset.
    let discard = ZERO_CROSSINGS.checked_mul(up)?.div_ceil(m);
    let center = discard.checked_mul(m)?;
    let n_proto = center.checked_mul(2)?.checked_add(1)?;
    let k = n_proto.div_ceil(l);
    let n = k.checked_mul(l)?;
    let fc = ROLLOFF * 0.5 / up as f64; // cycles per upsampled sample
    let center_f = center as f64;
    let i0b = bessel_i0(KAISER_BETA);
    let proto: Vec<f64> = (0..n)
        .map(|r| {
            if r >= n_proto {
                return 0.0;
            }
            let t = r as f64 - center_f;
            let x = 2.0 * fc * t;
            let sinc = if x.abs() < 1e-12 {
                1.0
            } else {
                (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
            };
            let ratio = t / center_f;
            let w = bessel_i0(KAISER_BETA * (1.0 - ratio * ratio).max(0.0).sqrt()) / i0b;
            2.0 * fc * sinc * w
        })
        .collect();
    let mut taps = vec![0.0f32; n];
    for p in 0..l {
        // Normalize each phase to unity DC gain (removes DC ripple between phases).
        let sum: f64 = (0..k).map(|j| proto[p + j * l]).sum();
        let norm = if sum.abs() > 1e-12 { 1.0 / sum } else { 0.0 };
        for j in 0..k {
            taps[p * k + (k - 1 - j)] = (proto[p + j * l] * norm) as f32;
        }
    }
    Some((k, taps.into_boxed_slice(), discard as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, rate: u32, n: usize, amp: f64) -> Vec<f32> {
        (0..n)
            .map(|i| {
                (amp * (2.0 * std::f64::consts::PI * hz * i as f64 / rate as f64).sin()) as f32
            })
            .collect()
    }

    fn run(r: &mut Resampler, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut buf = vec![0.0f32; 4096 * r.channels()];
        let mut off = 0;
        while off < input.len() {
            let end = (off + chunk * r.channels()).min(input.len());
            let mut pos = off;
            while pos < end {
                let (ci, co) = r.process(&input[pos..end], &mut buf);
                pos += ci * r.channels();
                out.extend_from_slice(&buf[..co * r.channels()]);
            }
            off = end;
        }
        loop {
            let co = r.flush(&mut buf);
            if co == 0 {
                break;
            }
            out.extend_from_slice(&buf[..co * r.channels()]);
        }
        out
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    #[test]
    fn lengths_are_exact() {
        for (f, t) in [
            (48_000, 16_000),
            (16_000, 48_000),
            (8_000, 48_000),
            (48_000, 8_000),
            (16_000, 8_000),
            (44_100, 48_000),
            (16_000, 16_000),
        ] {
            let mut r = Resampler::new(f, t, 1);
            for n in [0usize, 1, 7, 1000, 4801] {
                r.reset();
                let input = vec![0.1f32; n];
                let out = run(&mut r, &input, 333);
                assert_eq!(out.len() as u64, r.output_len(n as u64), "{f}->{t} n={n}");
            }
        }
    }

    #[test]
    fn passband_tone_is_preserved_and_aligned() {
        for (f, t) in [
            (48_000u32, 16_000u32),
            (16_000, 48_000),
            (8_000, 16_000),
            (44_100, 48_000),
        ] {
            let n = f as usize / 2;
            let input = tone(1000.0, f, n, 0.5);
            let mut r = Resampler::new(f, t, 1);
            let out = run(&mut r, &input, 160);
            let reference = tone(1000.0, t, out.len(), 0.5);
            // Skip edges (filter transients), compare the middle.
            let a = out.len() / 8;
            let b = out.len() - a;
            let err: Vec<f32> = out[a..b]
                .iter()
                .zip(&reference[a..b])
                .map(|(x, y)| x - y)
                .collect();
            let snr = 20.0 * (rms(&reference[a..b]) / rms(&err)).log10();
            assert!(snr > 50.0, "{f}->{t}: snr {snr:.1} dB");
        }
    }

    #[test]
    fn stopband_is_attenuated() {
        // 12 kHz is above the 8 kHz output Nyquist of 48k -> 16k.
        let input = tone(12_000.0, 48_000, 48_000, 0.5);
        let mut r = Resampler::new(48_000, 16_000, 1);
        let out = run(&mut r, &input, 960);
        let mid = &out[2000..out.len() - 2000];
        let atten = 20.0 * (0.5 / 2f64.sqrt() / rms(mid)).log10();
        assert!(atten > 70.0, "attenuation {atten:.1} dB");
    }

    #[test]
    fn stereo_channels_are_independent_and_chunking_invariant() {
        let left = tone(500.0, 16_000, 3000, 0.4);
        let right = tone(1500.0, 16_000, 3000, 0.2);
        let inter: Vec<f32> = left
            .iter()
            .zip(&right)
            .flat_map(|(&l, &r)| [l, r])
            .collect();
        let mut r1 = Resampler::new(16_000, 48_000, 2);
        let a = run(&mut r1, &inter, 1);
        let mut r2 = Resampler::new(16_000, 48_000, 2);
        let b = run(&mut r2, &inter, 977);
        assert_eq!(a, b, "output must not depend on chunking");
        let mut rm = Resampler::new(16_000, 48_000, 1);
        let lm = run(&mut rm, &left, 100);
        let l_from_stereo: Vec<f32> = a.iter().step_by(2).copied().collect();
        assert_eq!(lm, l_from_stereo);
    }

    #[test]
    fn identity_is_bit_exact() {
        let input = tone(440.0, 16_000, 1234, 0.3);
        let mut r = Resampler::new(16_000, 16_000, 1);
        assert_eq!(run(&mut r, &input, 50), input);
    }

    #[test]
    fn try_new_validates_inputs_and_output_len_does_not_overflow() {
        assert!(Resampler::try_new(0, 16_000, 1).is_none());
        assert!(Resampler::try_new(16_000, 0, 1).is_none());
        assert!(Resampler::try_new(16_000, 48_000, 0).is_none());
        let r = Resampler::try_new(16_000, 48_000, 1).unwrap();
        assert_eq!(r.output_len(u64::MAX / 2), u64::MAX);
    }
}
