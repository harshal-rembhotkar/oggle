//! Speech segmenter (chunker) for STT front-ends.
//!
//! Consumes a continuous 16 kHz mono stream, runs [`VadGate`] (pre-roll + hangover
//! endpointing), and emits [`Segment`] slices with zero allocations on the hot path.
//!
//! When continuous speech hits `max_segment_ms`, the chunker searches a configurable
//! look-back window for the quietest frame (minimum RMS) and splits there, carrying the
//! post-split tail seamlessly into the next segment so words are rarely cut mid-syllable.

use crate::audio::SampleRate;
use crate::vad::{Vad, VadGate, VadGateConfig, VadState};

/// Why a [`Segment`] was closed and emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentReason {
    /// Trailing silence (hangover / endpointing) ended the utterance.
    Endpoint,
    /// Utterance hit `max_segment_ms` and was split at the quietest look-back frame.
    MaxLength,
    /// Caller flushed the stream (EOF).
    Flush,
}

/// Configuration for [`Chunker`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChunkerConfig {
    /// Minimum segment duration in ms; shorter utterances are dropped as noise blips
    /// (does not drop `MaxLength` splits).
    pub min_segment_ms: u32,
    /// Maximum segment duration in ms before forcing a split.
    pub max_segment_ms: u32,
    /// Trailing silence in ms required to endpoint an utterance.
    pub endpoint_silence_ms: u32,
    /// Leading audio in ms prepended before speech onset (from the pre-roll ring).
    pub pre_roll_ms: u32,
    /// Look-back window in ms searched for the quietest frame when forcing a max-length split.
    pub split_lookback_ms: u32,
    /// Speech probability threshold passed to [`VadGate`].
    pub speech_threshold: f32,
    /// Release probability threshold passed to [`VadGate`].
    pub release_threshold: f32,
    /// Consecutive speech frames needed to confirm onset.
    pub min_speech_frames: usize,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            min_segment_ms: 240,
            max_segment_ms: 15_000,
            endpoint_silence_ms: 400,
            pre_roll_ms: 200,
            split_lookback_ms: 1_000,
            speech_threshold: 0.5,
            release_threshold: 0.35,
            min_speech_frames: 2,
        }
    }
}

/// A borrowed speech segment emitted by [`Chunker`].
#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    /// Zero-based sequential segment ID.
    pub id: u64,
    /// Start timestamp in 48 kHz ticks relative to the stream start.
    pub start_48k: u64,
    /// End timestamp in 48 kHz ticks relative to the stream start.
    pub end_48k: u64,
    /// Mono 16 kHz PCM samples.
    pub samples_16k: &'a [i16],
    /// Reason this segment was finalized.
    pub reason: SegmentReason,
}

impl Segment<'_> {
    /// Duration of the segment in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.end_48k.saturating_sub(self.start_48k) / 48
    }
}

/// Counters maintained by [`Chunker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkerStats {
    /// Total 20 ms frames processed.
    pub frames_processed: u64,
    /// Segments emitted.
    pub segments_emitted: u64,
    /// Segments closed by endpointing.
    pub endpoints: u64,
    /// Segments closed by forced max-length split.
    pub max_length_splits: u64,
    /// Short blips discarded because duration < `min_segment_ms`.
    pub short_blips_dropped: u64,
}

const FRAME_MS: u32 = 20;
const FRAME_SAMPLES_16K: usize = 320;
const FRAME_TICKS_48K: u64 = 960;

/// Streaming STT speech chunker. Preallocates its segment and framing buffers at
/// construction; [`push_frame`](Self::push_frame) and [`push_samples`](Self::push_samples)
/// perform zero heap allocations.
#[derive(Debug)]
pub struct Chunker<V: Vad> {
    gate: VadGate<V>,
    min_frames: usize,
    max_frames: usize,
    lookback_frames: usize,
    // Preallocated active segment buffer (up to `cap_frames` 20 ms frames).
    seg_buf: Box<[i16]>,
    frame_rms: Box<[f32]>,
    cap_frames: usize,
    seg_frames: usize,
    seg_start_48k: u64,
    // Internal 20 ms framer for arbitrary-sized `push_samples` calls.
    in_buf: [i16; FRAME_SAMPLES_16K],
    in_fill: usize,
    stream_pos_48k: u64,
    next_id: u64,
    stats: ChunkerStats,
}

impl<V: Vad> Chunker<V> {
    /// Creates a chunker wrapping `vad`. Allocates all segment buffers once.
    pub fn new(vad: V, cfg: ChunkerConfig) -> Self {
        let min_frames = (cfg.min_segment_ms.div_ceil(FRAME_MS) as usize).max(1);
        let max_frames = (cfg.max_segment_ms.div_ceil(FRAME_MS) as usize).max(min_frames + 1);
        let hangover_frames = cfg.endpoint_silence_ms.div_ceil(FRAME_MS) as usize;
        let pre_roll_frames = cfg.pre_roll_ms.div_ceil(FRAME_MS) as usize;
        let lookback_frames =
            (cfg.split_lookback_ms.div_ceil(FRAME_MS) as usize).min(max_frames.saturating_sub(1));

        let gate_cfg = VadGateConfig {
            speech_threshold: cfg.speech_threshold,
            release_threshold: cfg.release_threshold,
            min_speech_frames: cfg.min_speech_frames.max(1),
            hangover_frames,
            pre_roll_frames,
            frame_samples: FRAME_SAMPLES_16K,
        };
        let gate = VadGate::new(vad, gate_cfg);
        let cap_frames = max_frames + pre_roll_frames + cfg.min_speech_frames.max(1) + 2;

        Self {
            gate,
            min_frames,
            max_frames,
            lookback_frames,
            seg_buf: vec![0i16; cap_frames * FRAME_SAMPLES_16K].into_boxed_slice(),
            frame_rms: vec![0.0f32; cap_frames].into_boxed_slice(),
            cap_frames,
            seg_frames: 0,
            seg_start_48k: 0,
            in_buf: [0i16; FRAME_SAMPLES_16K],
            in_fill: 0,
            stream_pos_48k: 0,
            next_id: 0,
            stats: ChunkerStats::default(),
        }
    }

    /// Statistics snapshot.
    pub fn stats(&self) -> ChunkerStats {
        self.stats
    }

    /// Underlying VAD gate.
    pub fn gate(&self) -> &VadGate<V> {
        &self.gate
    }

    /// Returns `true` while the chunker is inside an active speech segment.
    pub fn in_speech(&self) -> bool {
        self.gate.is_speech()
    }

    /// Resets chunker and VAD state without reallocating.
    pub fn reset(&mut self) {
        self.gate.reset();
        self.seg_frames = 0;
        self.seg_start_48k = 0;
        self.in_fill = 0;
        self.stream_pos_48k = 0;
        self.next_id = 0;
        self.stats = ChunkerStats::default();
    }

    /// Processes arbitrary-length mono 16 kHz PCM samples, invoking `on_segment` whenever
    /// a segment completes. Zero heap allocations.
    pub fn push_samples<F>(&mut self, samples_16k: &[i16], mut on_segment: F)
    where
        F: FnMut(Segment<'_>),
    {
        let mut off = 0;
        while off < samples_16k.len() {
            let take = (FRAME_SAMPLES_16K - self.in_fill).min(samples_16k.len() - off);
            self.in_buf[self.in_fill..self.in_fill + take]
                .copy_from_slice(&samples_16k[off..off + take]);
            self.in_fill += take;
            off += take;
            if self.in_fill == FRAME_SAMPLES_16K {
                let frame = self.in_buf;
                self.in_fill = 0;
                self.push_frame(&frame, &mut on_segment);
            }
        }
    }

    /// Processes exactly one 20 ms mono 16 kHz frame (320 samples). Zero heap allocations.
    pub fn push_frame<F>(&mut self, frame_16k: &[i16], mut on_segment: F)
    where
        F: FnMut(Segment<'_>),
    {
        let frame_start_48k = self.stream_pos_48k;
        self.stream_pos_48k += FRAME_TICKS_48K;
        self.stats.frames_processed += 1;

        let vf = self.gate.process(frame_16k);
        match vf.state {
            VadState::Silence => {}
            VadState::SpeechStart => {
                // Start a fresh segment with buffered pre-roll frames + this frame.
                self.seg_frames = 0;
                let pre_count = self.gate.pre_roll_len();
                self.seg_start_48k =
                    frame_start_48k.saturating_sub(pre_count as u64 * FRAME_TICKS_48K);
                let mut pre_idx = 0usize;
                let cap = self.cap_frames;
                let seg_buf = &mut self.seg_buf;
                let frame_rms = &mut self.frame_rms;
                self.gate.drain_pre_roll(|pf| {
                    if pre_idx < cap {
                        let base = pre_idx * FRAME_SAMPLES_16K;
                        seg_buf[base..base + FRAME_SAMPLES_16K].copy_from_slice(pf);
                        frame_rms[pre_idx] = compute_rms(pf);
                        pre_idx += 1;
                    }
                });
                self.seg_frames = pre_idx;
                self.append_frame(frame_16k);
                self.maybe_split(&mut on_segment);
            }
            VadState::Speech | VadState::Hangover => {
                self.append_frame(frame_16k);
                self.maybe_split(&mut on_segment);
            }
            VadState::SpeechEnd => {
                self.emit_current(SegmentReason::Endpoint, &mut on_segment);
            }
        }
    }

    /// Flushes any partial input frame and emits any in-progress speech segment with
    /// [`SegmentReason::Flush`].
    pub fn flush<F>(&mut self, mut on_segment: F)
    where
        F: FnMut(Segment<'_>),
    {
        if self.in_fill > 0 {
            self.in_buf[self.in_fill..].fill(0);
            let frame = self.in_buf;
            self.in_fill = 0;
            self.push_frame(&frame, &mut on_segment);
        }
        if self.seg_frames > 0 {
            self.emit_current(SegmentReason::Flush, &mut on_segment);
        }
    }

    fn append_frame(&mut self, frame_16k: &[i16]) {
        if self.seg_frames >= self.cap_frames {
            return;
        }
        let base = self.seg_frames * FRAME_SAMPLES_16K;
        let n = frame_16k.len().min(FRAME_SAMPLES_16K);
        self.seg_buf[base..base + n].copy_from_slice(&frame_16k[..n]);
        if n < FRAME_SAMPLES_16K {
            self.seg_buf[base + n..base + FRAME_SAMPLES_16K].fill(0);
        }
        self.frame_rms[self.seg_frames] =
            compute_rms(&self.seg_buf[base..base + FRAME_SAMPLES_16K]);
        self.seg_frames += 1;
    }

    fn maybe_split<F: FnMut(Segment<'_>)>(&mut self, on_segment: &mut F) {
        if self.seg_frames < self.max_frames {
            return;
        }
        // Find the quietest frame within the trailing look-back window (excluding frame 0).
        let search_start = self.seg_frames.saturating_sub(self.lookback_frames).max(1);
        let mut best_idx = self.seg_frames - 1;
        let mut best_rms = f32::INFINITY;
        for i in search_start..self.seg_frames {
            if self.frame_rms[i] < best_rms {
                best_rms = self.frame_rms[i];
                best_idx = i;
            }
        }
        // Cut right after `best_idx` (so the split point includes the quiet frame).
        let split_frames = (best_idx + 1).min(self.seg_frames);
        let split_samples = split_frames * FRAME_SAMPLES_16K;
        let end_48k = self.seg_start_48k + split_frames as u64 * FRAME_TICKS_48K;

        let id = self.next_id;
        self.next_id += 1;
        self.stats.segments_emitted += 1;
        self.stats.max_length_splits += 1;
        on_segment(Segment {
            id,
            start_48k: self.seg_start_48k,
            end_48k,
            samples_16k: &self.seg_buf[..split_samples],
            reason: SegmentReason::MaxLength,
        });

        // Shift remaining post-split tail to the start of the buffer without allocating.
        let rem_frames = self.seg_frames - split_frames;
        if rem_frames > 0 {
            let rem_samples = rem_frames * FRAME_SAMPLES_16K;
            self.seg_buf
                .copy_within(split_samples..split_samples + rem_samples, 0);
            self.frame_rms
                .copy_within(split_frames..split_frames + rem_frames, 0);
        }
        self.seg_frames = rem_frames;
        self.seg_start_48k = end_48k;
    }

    fn emit_current<F: FnMut(Segment<'_>)>(&mut self, reason: SegmentReason, on_segment: &mut F) {
        let frames = self.seg_frames;
        self.seg_frames = 0;
        if frames == 0 {
            return;
        }
        if frames < self.min_frames && reason == SegmentReason::Endpoint {
            self.stats.short_blips_dropped += 1;
            return;
        }
        let samples = frames * FRAME_SAMPLES_16K;
        let end_48k = self.seg_start_48k + SampleRate::Hz16000.to_48k(samples as u64);
        let id = self.next_id;
        self.next_id += 1;
        self.stats.segments_emitted += 1;
        if reason == SegmentReason::Endpoint {
            self.stats.endpoints += 1;
        }
        on_segment(Segment {
            id,
            start_48k: self.seg_start_48k,
            end_48k,
            samples_16k: &self.seg_buf[..samples],
            reason,
        });
    }
}

#[inline]
fn compute_rms(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let e: f64 = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (e / frame.len() as f64).sqrt() as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vad::{EnergyVad, SpectralVad, VadMode};

    fn speech_frame(idx: usize, amp: f64) -> [i16; 320] {
        let mut f = [0i16; 320];
        for (i, s) in f.iter_mut().enumerate() {
            let t = (idx * 320 + i) as f64 / 16_000.0;
            let v = 0.5 * (2.0 * std::f64::consts::PI * 300.0 * t).sin()
                + 0.3 * (2.0 * std::f64::consts::PI * 800.0 * t).sin();
            *s = (v * amp) as i16;
        }
        f
    }

    #[test]
    fn endpoints_two_utterances_with_pre_roll() {
        let mut chunker = Chunker::new(
            SpectralVad::new(VadMode::LowBitrate),
            ChunkerConfig {
                min_segment_ms: 200,
                max_segment_ms: 5_000,
                endpoint_silence_ms: 200, // 10 frames
                pre_roll_ms: 100,         // 5 frames
                ..ChunkerConfig::default()
            },
        );
        let silence = [0i16; 320];
        let mut segs = Vec::new();
        let mut emit = |s: Segment<'_>| {
            segs.push((s.id, s.start_48k, s.end_48k, s.samples_16k.len(), s.reason));
        };

        // 15 silence -> 25 speech (500 ms) -> 20 silence -> 30 speech (600 ms) -> 20 silence
        for f in 0..110usize {
            let frame = if (15..40).contains(&f) || (60..90).contains(&f) {
                speech_frame(f, 7000.0)
            } else {
                silence
            };
            chunker.push_frame(&frame, &mut emit);
        }
        chunker.flush(&mut emit);

        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].4, SegmentReason::Endpoint);
        assert_eq!(segs[1].4, SegmentReason::Endpoint);
        // Segment 0 should start before frame 15 thanks to pre-roll.
        assert!(segs[0].1 < 15 * 960, "expected pre-roll before frame 15");
        assert_eq!(segs[0].3 as u64 * 3, segs[0].2 - segs[0].1);
        assert_eq!(chunker.stats().endpoints, 2);
    }

    #[test]
    fn max_length_splits_on_quietest_lookback_frame_without_losing_samples() {
        let mut chunker = Chunker::new(
            EnergyVad::default(),
            ChunkerConfig {
                min_segment_ms: 100,
                max_segment_ms: 1_000,    // 50 frames
                endpoint_silence_ms: 400, // 20 frames
                pre_roll_ms: 0,
                split_lookback_ms: 300, // last 15 frames
                min_speech_frames: 1,
                ..ChunkerConfig::default()
            },
        );
        let mut segs = Vec::new();
        let mut emit = |s: Segment<'_>| {
            segs.push((s.start_48k, s.end_48k, s.samples_16k.len(), s.reason));
        };

        // Warm up noise floor with 5 silence frames.
        for _ in 0..5 {
            chunker.push_frame(&[0i16; 320], &mut emit);
        }
        // Feed 70 continuous speech frames, with a dip (quiet pause) at speech frame #42!
        for i in 0..70usize {
            let amp = if i == 42 { 600.0 } else { 8000.0 };
            let f = speech_frame(i + 5, amp);
            chunker.push_frame(&f, &mut emit);
        }
        chunker.flush(&mut emit);

        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].3, SegmentReason::MaxLength);
        assert_eq!(segs[1].3, SegmentReason::Flush);
        // The split should land right after quiet frame 42 (i.e. 43 frames = 13_760 samples).
        assert_eq!(segs[0].2, 43 * 320);
        // Seamless timestamp continuity: seg[1].start == seg[0].end, zero samples lost!
        assert_eq!(segs[1].0, segs[0].1);
        assert_eq!(segs[0].2 + segs[1].2, 70 * 320);
    }
}
