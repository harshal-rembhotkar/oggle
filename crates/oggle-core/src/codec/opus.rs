//! Safe, allocation-free (per frame) wrappers around libopus via `opusic-sys`.
//!
//! Construction allocates libopus state; `encode*` / `decode*` write into caller-provided
//! buffers and never allocate or block.

use std::ffi::c_int;
use std::ptr::NonNull;

use opusic_sys as ffi;

use crate::audio::{Channels, FrameDuration, MAX_FRAME_SAMPLES_48K, SampleRate};

/// Codec errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    /// libopus returned an error code.
    #[error("libopus error {code}: {}", opus_error_name(*code))]
    Opus {
        /// Raw libopus error code (negative).
        code: i32,
    },
    /// Input PCM length is not exactly one frame.
    #[error("expected {expected} interleaved samples, got {got}")]
    BadFrameSize {
        /// Required length.
        expected: usize,
        /// Provided length.
        got: usize,
    },
    /// Input PCM slice length is not a multiple of the channel count.
    #[error("PCM length {got} is not a multiple of {channels} channels")]
    UnalignedPcm {
        /// Channel count.
        channels: usize,
        /// Provided length.
        got: usize,
    },
    /// Output buffer cannot hold the result.
    #[error("output buffer too small")]
    BufferTooSmall,
    /// Configuration value out of range.
    #[error("invalid configuration: {0}")]
    InvalidConfig(&'static str),
}

/// Human-readable name of a libopus error code (static, no allocation).
pub fn opus_error_name(code: i32) -> &'static str {
    match code {
        ffi::OPUS_BAD_ARG => "bad argument",
        ffi::OPUS_BUFFER_TOO_SMALL => "buffer too small",
        ffi::OPUS_INTERNAL_ERROR => "internal error",
        ffi::OPUS_INVALID_PACKET => "invalid packet",
        ffi::OPUS_UNIMPLEMENTED => "unimplemented",
        ffi::OPUS_INVALID_STATE => "invalid state",
        ffi::OPUS_ALLOC_FAIL => "allocation failed",
        _ => "unknown error",
    }
}

fn check(ret: c_int) -> Result<c_int, CodecError> {
    if ret < 0 {
        Err(CodecError::Opus { code: ret })
    } else {
        Ok(ret)
    }
}

/// Opus application mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Application {
    /// Optimized for speech intelligibility (default).
    #[default]
    Voip,
    /// Optimized for fidelity on general audio.
    Audio,
    /// Lowest algorithmic delay (CELT only).
    LowDelay,
}

impl Application {
    fn raw(self) -> c_int {
        match self {
            Self::Voip => ffi::OPUS_APPLICATION_VOIP,
            Self::Audio => ffi::OPUS_APPLICATION_AUDIO,
            Self::LowDelay => ffi::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
        }
    }
}

/// Encoder settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Input sample rate.
    pub sample_rate: SampleRate,
    /// Channel layout.
    pub channels: Channels,
    /// Application mode.
    pub application: Application,
    /// Target bitrate in bits/s; `None` lets libopus choose.
    pub bitrate_bps: Option<u32>,
    /// Complexity 0..=10.
    pub complexity: u8,
    /// Frame duration (20 ms by default).
    pub frame: FrameDuration,
    /// Variable bitrate.
    pub vbr: bool,
    /// In-band forward error correction (LBRR).
    pub inband_fec: bool,
    /// Expected packet loss percentage (tunes FEC), 0..=100.
    pub packet_loss_perc: u8,
    /// Discontinuous transmission.
    pub dtx: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            application: Application::Voip,
            bitrate_bps: Some(24_000),
            complexity: 5,
            frame: FrameDuration::Ms20,
            vbr: true,
            inband_fec: false,
            packet_loss_perc: 0,
            dtx: false,
        }
    }
}

/// Opus encoder producing exactly one packet per frame.
#[derive(Debug)]
pub struct Encoder {
    st: NonNull<ffi::OpusEncoder>,
    cfg: EncoderConfig,
    frame_len: usize,
    lookahead: u32,
}

// SAFETY: the libopus encoder state is a plain heap block with no thread affinity; we hand
// out `&mut self` only, so it is never accessed concurrently.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Creates and configures an encoder.
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        if cfg.complexity > 10 {
            return Err(CodecError::InvalidConfig("complexity must be 0..=10"));
        }
        if cfg.packet_loss_perc > 100 {
            return Err(CodecError::InvalidConfig(
                "packet_loss_perc must be 0..=100",
            ));
        }
        let mut err: c_int = 0;
        // SAFETY: valid rate/channels/application; `err` is a valid out-pointer.
        let raw = unsafe {
            ffi::opus_encoder_create(
                cfg.sample_rate.hz() as i32,
                cfg.channels.count() as c_int,
                cfg.application.raw(),
                &mut err,
            )
        };
        check(err)?;
        let st = NonNull::new(raw).ok_or(CodecError::Opus {
            code: ffi::OPUS_ALLOC_FAIL,
        })?;
        let mut enc = Self {
            st,
            cfg,
            frame_len: cfg.frame.samples(cfg.sample_rate) * cfg.channels.count(),
            lookahead: 0,
        };
        let bitrate = match cfg.bitrate_bps {
            Some(b) => i32::try_from(b).map_err(|_| CodecError::InvalidConfig("bitrate"))?,
            None => ffi::OPUS_AUTO,
        };
        enc.ctl(ffi::OPUS_SET_BITRATE_REQUEST, bitrate)?;
        enc.ctl(
            ffi::OPUS_SET_COMPLEXITY_REQUEST,
            c_int::from(cfg.complexity),
        )?;
        enc.ctl(ffi::OPUS_SET_VBR_REQUEST, c_int::from(cfg.vbr))?;
        enc.ctl(
            ffi::OPUS_SET_INBAND_FEC_REQUEST,
            c_int::from(cfg.inband_fec),
        )?;
        enc.ctl(
            ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
            c_int::from(cfg.packet_loss_perc),
        )?;
        enc.ctl(ffi::OPUS_SET_DTX_REQUEST, c_int::from(cfg.dtx))?;
        if cfg.application == Application::Voip {
            enc.ctl(ffi::OPUS_SET_SIGNAL_REQUEST, ffi::OPUS_SIGNAL_VOICE)?;
        }
        let mut la: c_int = 0;
        // SAFETY: GET_LOOKAHEAD takes a single `opus_int32*` argument.
        check(unsafe {
            ffi::opus_encoder_ctl(
                enc.st.as_ptr(),
                ffi::OPUS_GET_LOOKAHEAD_REQUEST,
                &mut la as *mut c_int,
            )
        })?;
        enc.lookahead = la.max(0) as u32;
        Ok(enc)
    }

    fn ctl(&mut self, request: c_int, value: c_int) -> Result<(), CodecError> {
        // SAFETY: all SET requests used here take one `opus_int32` by value.
        check(unsafe { ffi::opus_encoder_ctl(self.st.as_ptr(), request, value) }).map(|_| ())
    }

    /// Configuration in effect.
    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    /// Interleaved samples per frame (`samples_per_channel * channels`).
    pub fn frame_len(&self) -> usize {
        self.frame_len
    }

    /// Encoder lookahead in samples at the encoder rate.
    pub fn lookahead(&self) -> u32 {
        self.lookahead
    }

    /// Lookahead in 48 kHz ticks: the `pre_skip` to write into `OpusHead`.
    pub fn pre_skip_48k(&self) -> u16 {
        (self.lookahead * self.cfg.sample_rate.ticks_48k()).min(u32::from(u16::MAX)) as u16
    }

    /// Changes the bitrate at runtime.
    pub fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        let b = i32::try_from(bps).map_err(|_| CodecError::InvalidConfig("bitrate"))?;
        self.ctl(ffi::OPUS_SET_BITRATE_REQUEST, b)?;
        self.cfg.bitrate_bps = Some(bps);
        Ok(())
    }

    /// Updates the expected loss percentage (drives FEC strength).
    pub fn set_packet_loss_perc(&mut self, perc: u8) -> Result<(), CodecError> {
        if perc > 100 {
            return Err(CodecError::InvalidConfig(
                "packet_loss_perc must be 0..=100",
            ));
        }
        self.ctl(ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST, c_int::from(perc))?;
        self.cfg.packet_loss_perc = perc;
        Ok(())
    }

    /// Resets the encoder state (as if newly created, keeping the configuration).
    pub fn reset(&mut self) -> Result<(), CodecError> {
        // SAFETY: OPUS_RESET_STATE takes no arguments.
        check(unsafe { ffi::opus_encoder_ctl(self.st.as_ptr(), ffi::OPUS_RESET_STATE) }).map(|_| ())
    }

    /// Encodes one frame of interleaved `i16` PCM into `out`; returns the packet length.
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize, CodecError> {
        self.check_frame(pcm.len())?;
        if out.is_empty() {
            return Err(CodecError::BufferTooSmall);
        }
        let samples = (self.frame_len / self.cfg.channels.count()) as c_int;
        let max = i32::try_from(out.len()).unwrap_or(i32::MAX);
        // SAFETY: `pcm` holds exactly `samples * channels` values; `out` is writable for
        // `max` bytes; the state pointer is valid for the lifetime of `self`.
        let n = unsafe {
            ffi::opus_encode(
                self.st.as_ptr(),
                pcm.as_ptr(),
                samples,
                out.as_mut_ptr(),
                max,
            )
        };
        Ok(check(n)? as usize)
    }

    /// Encodes one frame of interleaved `f32` PCM (nominal range ±1.0).
    pub fn encode_f32(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, CodecError> {
        self.check_frame(pcm.len())?;
        if out.is_empty() {
            return Err(CodecError::BufferTooSmall);
        }
        let samples = (self.frame_len / self.cfg.channels.count()) as c_int;
        let max = i32::try_from(out.len()).unwrap_or(i32::MAX);
        // SAFETY: as in `encode`.
        let n = unsafe {
            ffi::opus_encode_float(
                self.st.as_ptr(),
                pcm.as_ptr(),
                samples,
                out.as_mut_ptr(),
                max,
            )
        };
        Ok(check(n)? as usize)
    }

    fn check_frame(&self, got: usize) -> Result<(), CodecError> {
        if got != self.frame_len {
            return Err(CodecError::BadFrameSize {
                expected: self.frame_len,
                got,
            });
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_encoder_create`, destroyed exactly once.
        unsafe { ffi::opus_encoder_destroy(self.st.as_ptr()) }
    }
}

/// Opus decoder with packet-loss concealment and FEC entry points.
#[derive(Debug)]
pub struct Decoder {
    st: NonNull<ffi::OpusDecoder>,
    sample_rate: SampleRate,
    channels: Channels,
}

// SAFETY: see `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Creates a decoder producing PCM at `sample_rate` with `channels`.
    pub fn new(sample_rate: SampleRate, channels: Channels) -> Result<Self, CodecError> {
        let mut err: c_int = 0;
        // SAFETY: valid rate/channels; `err` is a valid out-pointer.
        let raw = unsafe {
            ffi::opus_decoder_create(sample_rate.hz() as i32, channels.count() as c_int, &mut err)
        };
        check(err)?;
        let st = NonNull::new(raw).ok_or(CodecError::Opus {
            code: ffi::OPUS_ALLOC_FAIL,
        })?;
        Ok(Self {
            st,
            sample_rate,
            channels,
        })
    }

    /// Output sample rate.
    pub fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    /// Output channels.
    pub fn channels(&self) -> Channels {
        self.channels
    }

    /// Interleaved buffer length that can hold any packet (120 ms).
    pub fn max_frame_len(&self) -> usize {
        MAX_FRAME_SAMPLES_48K / self.sample_rate.ticks_48k() as usize * self.channels.count()
    }

    /// Sets the output gain in Q7.8 dB (e.g. from `OpusHead::output_gain_q8`).
    pub fn set_gain_q8(&mut self, gain_q8: i16) -> Result<(), CodecError> {
        // SAFETY: SET_GAIN takes one `opus_int32` by value.
        check(unsafe {
            ffi::opus_decoder_ctl(
                self.st.as_ptr(),
                ffi::OPUS_SET_GAIN_REQUEST,
                c_int::from(gain_q8),
            )
        })
        .map(|_| ())
    }

    /// Resets decoder state (e.g. after a seek or stream switch).
    pub fn reset(&mut self) -> Result<(), CodecError> {
        // SAFETY: OPUS_RESET_STATE takes no arguments.
        check(unsafe { ffi::opus_decoder_ctl(self.st.as_ptr(), ffi::OPUS_RESET_STATE) }).map(|_| ())
    }

    /// Decodes `packet` into `out`, or conceals a lost frame when `packet` is `None`.
    ///
    /// For a real packet, `out` must hold the packet's duration (use
    /// [`max_frame_len`](Self::max_frame_len) to be safe). For concealment, the length of
    /// `out` sets how much audio to synthesize and must be a multiple of 2.5 ms.
    /// Returns samples per channel written.
    pub fn decode(&mut self, packet: Option<&[u8]>, out: &mut [i16]) -> Result<usize, CodecError> {
        let (ptr, len) = Self::packet_ptr(packet)?;
        let frame = self.out_frames(out.len())?;
        // SAFETY: `ptr`/`len` describe a valid (or null, 0) packet; `out` holds
        // `frame * channels` samples.
        let n = unsafe { ffi::opus_decode(self.st.as_ptr(), ptr, len, out.as_mut_ptr(), frame, 0) };
        Ok(check(n)? as usize)
    }

    /// `f32` variant of [`decode`](Self::decode).
    pub fn decode_f32(
        &mut self,
        packet: Option<&[u8]>,
        out: &mut [f32],
    ) -> Result<usize, CodecError> {
        let (ptr, len) = Self::packet_ptr(packet)?;
        let frame = self.out_frames(out.len())?;
        // SAFETY: as in `decode`.
        let n = unsafe {
            ffi::opus_decode_float(self.st.as_ptr(), ptr, len, out.as_mut_ptr(), frame, 0)
        };
        Ok(check(n)? as usize)
    }

    /// Recovers the frame *preceding* `next_packet` from its in-band FEC data. `out`'s
    /// length must equal the lost frame's duration. Falls back to PLC inside libopus if
    /// the packet carries no FEC.
    pub fn decode_fec(&mut self, next_packet: &[u8], out: &mut [i16]) -> Result<usize, CodecError> {
        let (ptr, len) = Self::packet_ptr(Some(next_packet))?;
        let frame = self.out_frames(out.len())?;
        // SAFETY: as in `decode`.
        let n = unsafe { ffi::opus_decode(self.st.as_ptr(), ptr, len, out.as_mut_ptr(), frame, 1) };
        Ok(check(n)? as usize)
    }

    fn packet_ptr(packet: Option<&[u8]>) -> Result<(*const u8, i32), CodecError> {
        match packet {
            None => Ok((std::ptr::null(), 0)),
            Some(p) => {
                let len = i32::try_from(p.len()).map_err(|_| CodecError::Opus {
                    code: ffi::OPUS_INVALID_PACKET,
                })?;
                Ok((p.as_ptr(), len))
            }
        }
    }

    fn out_frames(&self, out_len: usize) -> Result<c_int, CodecError> {
        let frames = out_len / self.channels.count();
        if frames == 0 {
            return Err(CodecError::BufferTooSmall);
        }
        Ok(frames.min(c_int::MAX as usize) as c_int)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_decoder_create`, destroyed exactly once.
        unsafe { ffi::opus_decoder_destroy(self.st.as_ptr()) }
    }
}

/// libopus version string (e.g. `"libopus 1.6.1"`).
pub fn libopus_version() -> &'static str {
    // SAFETY: libopus returns a pointer to a static NUL-terminated string.
    let s = unsafe { std::ffi::CStr::from_ptr(ffi::opus_get_version_string()) };
    s.to_str().unwrap_or("libopus (unknown)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::MAX_OPUS_PACKET;

    fn sine(rate: SampleRate, n: usize, freq: f32) -> Vec<i16> {
        (0..n)
            .map(|i| {
                ((i as f32 * freq * 2.0 * std::f32::consts::PI / rate.hz() as f32).sin() * 8000.0)
                    as i16
            })
            .collect()
    }

    #[test]
    fn encode_decode_frame_each_rate() {
        for rate in [SampleRate::Hz8000, SampleRate::Hz16000, SampleRate::Hz48000] {
            let cfg = EncoderConfig {
                sample_rate: rate,
                ..EncoderConfig::default()
            };
            let mut enc = Encoder::new(cfg).unwrap();
            let mut dec = Decoder::new(rate, Channels::Mono).unwrap();
            assert_eq!(enc.frame_len(), FrameDuration::Ms20.samples(rate));
            assert_eq!(enc.pre_skip_48k() as u32 % rate.ticks_48k(), 0);
            let pcm = sine(rate, enc.frame_len(), 440.0);
            let mut pkt = [0u8; MAX_OPUS_PACKET];
            let n = enc.encode(&pcm, &mut pkt).unwrap();
            assert!(n > 0);
            assert_eq!(crate::opus::packet_samples_48k(&pkt[..n]), Ok(960));
            let mut out = vec![0i16; dec.max_frame_len()];
            assert_eq!(
                dec.decode(Some(&pkt[..n]), &mut out).unwrap(),
                enc.frame_len()
            );
            // PLC for one 20 ms frame.
            let mut plc = vec![0i16; enc.frame_len()];
            assert_eq!(dec.decode(None, &mut plc).unwrap(), enc.frame_len());
        }
    }

    #[test]
    fn rejects_wrong_frame_size_and_garbage() {
        let mut enc = Encoder::new(EncoderConfig::default()).unwrap();
        let mut pkt = [0u8; 100];
        assert!(matches!(
            enc.encode(&[0; 10], &mut pkt),
            Err(CodecError::BadFrameSize {
                expected: 320,
                got: 10
            })
        ));
        assert_eq!(
            enc.encode(&[0; 320], &mut []),
            Err(CodecError::BufferTooSmall)
        );
        assert_eq!(
            enc.encode_f32(&[0.0; 320], &mut []),
            Err(CodecError::BufferTooSmall)
        );
        let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono).unwrap();
        let mut out = vec![0i16; dec.max_frame_len()];
        assert!(dec.decode(Some(&[0xFF, 0xFF, 0xFF]), &mut out).is_err());
        assert!(
            Encoder::new(EncoderConfig {
                complexity: 11,
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn version_string() {
        assert!(libopus_version().starts_with("libopus"));
    }
}
