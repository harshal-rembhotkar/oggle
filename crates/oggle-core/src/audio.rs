//! Basic audio vocabulary: sample rates, channel layouts, frame durations, sample conversion.

/// Sample rates natively supported by Opus.
///
/// Every rate divides 48 kHz exactly, so conversions to the 48 kHz granule clock are exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SampleRate {
    /// 8 kHz (narrowband telephony).
    Hz8000,
    /// 12 kHz.
    Hz12000,
    /// 16 kHz (wideband; the usual STT rate).
    Hz16000,
    /// 24 kHz.
    Hz24000,
    /// 48 kHz (fullband; the Opus/Ogg reference clock).
    Hz48000,
}

impl SampleRate {
    /// Rate in Hz.
    pub const fn hz(self) -> u32 {
        match self {
            Self::Hz8000 => 8_000,
            Self::Hz12000 => 12_000,
            Self::Hz16000 => 16_000,
            Self::Hz24000 => 24_000,
            Self::Hz48000 => 48_000,
        }
    }

    /// Parses a rate in Hz; `None` if Opus does not support it natively.
    pub const fn from_hz(hz: u32) -> Option<Self> {
        match hz {
            8_000 => Some(Self::Hz8000),
            12_000 => Some(Self::Hz12000),
            16_000 => Some(Self::Hz16000),
            24_000 => Some(Self::Hz24000),
            48_000 => Some(Self::Hz48000),
            _ => None,
        }
    }

    /// How many 48 kHz ticks one sample at this rate spans (6 for 8 kHz, 1 for 48 kHz).
    pub const fn ticks_48k(self) -> u32 {
        48_000 / self.hz()
    }

    /// Converts a sample count at this rate to 48 kHz ticks (exact).
    pub const fn to_48k(self, samples: u64) -> u64 {
        samples * self.ticks_48k() as u64
    }

    /// Converts 48 kHz ticks to samples at this rate (truncating).
    pub const fn from_48k(self, ticks_48k: u64) -> u64 {
        ticks_48k / self.ticks_48k() as u64
    }
}

/// Channel layout. Only mono and stereo (Ogg mapping family 0) are supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channels {
    /// One channel.
    Mono,
    /// Two interleaved channels (L, R).
    Stereo,
}

impl Channels {
    /// Number of channels.
    pub const fn count(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }

    /// Parses a channel count.
    pub const fn from_count(n: usize) -> Option<Self> {
        match n {
            1 => Some(Self::Mono),
            2 => Some(Self::Stereo),
            _ => None,
        }
    }
}

/// Opus frame duration.
///
/// The pipeline defaults to 20 ms, balancing voice quality, packet overhead, low latency,
/// and compatibility with 20 ms VAD frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum FrameDuration {
    /// 10 ms.
    Ms10,
    /// 20 ms (default).
    #[default]
    Ms20,
    /// 40 ms.
    Ms40,
    /// 60 ms.
    Ms60,
}

impl FrameDuration {
    /// Duration in milliseconds.
    pub const fn ms(self) -> u32 {
        match self {
            Self::Ms10 => 10,
            Self::Ms20 => 20,
            Self::Ms40 => 40,
            Self::Ms60 => 60,
        }
    }

    /// Samples per channel in one frame at `rate`.
    pub const fn samples(self, rate: SampleRate) -> usize {
        (rate.hz() * self.ms() / 1000) as usize
    }

    /// Frame length in 48 kHz ticks.
    pub const fn ticks_48k(self) -> u64 {
        48 * self.ms() as u64
    }
}

/// Largest Opus packet we ever produce or accept per frame (libopus recommends 4000).
pub const MAX_OPUS_PACKET: usize = 4000;

/// Largest decoded frame per channel at 48 kHz (120 ms).
pub const MAX_FRAME_SAMPLES_48K: usize = 5760;

/// Converts `i16` PCM to `f32` in `[-1, 1)`. `out` must be at least as long as `input`.
#[inline]
pub fn i16_to_f32(input: &[i16], out: &mut [f32]) {
    for (o, &s) in out.iter_mut().zip(input) {
        *o = f32::from(s) / 32768.0;
    }
}

/// Converts `f32` PCM to `i16` with rounding and saturation.
#[inline]
pub fn f32_to_i16(input: &[f32], out: &mut [i16]) {
    for (o, &s) in out.iter_mut().zip(input) {
        *o = f32_sample_to_i16(s);
    }
}

/// Converts one `f32` sample to `i16` with rounding and saturation (NaN maps to 0).
#[inline]
pub fn f32_sample_to_i16(s: f32) -> i16 {
    let v = (s * 32768.0).round();
    // `as` saturates for floats and maps NaN to 0.
    v as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_conversions_are_exact() {
        for r in [
            SampleRate::Hz8000,
            SampleRate::Hz12000,
            SampleRate::Hz16000,
            SampleRate::Hz24000,
            SampleRate::Hz48000,
        ] {
            assert_eq!(SampleRate::from_hz(r.hz()), Some(r));
            assert_eq!(r.from_48k(r.to_48k(12345)), 12345);
            assert_eq!(
                FrameDuration::Ms20.samples(r) as u64 * r.ticks_48k() as u64,
                960
            );
        }
        assert_eq!(SampleRate::from_hz(44_100), None);
    }

    #[test]
    fn sample_conversion_saturates() {
        let mut out = [0i16; 5];
        f32_to_i16(&[2.0, -2.0, 0.5, f32::NAN, -1.0], &mut out);
        assert_eq!(out, [i16::MAX, i16::MIN, 16384, 0, i16::MIN]);
        let mut f = [0f32; 2];
        i16_to_f32(&[i16::MIN, 16384], &mut f);
        assert_eq!(f, [-1.0, 0.5]);
    }
}
