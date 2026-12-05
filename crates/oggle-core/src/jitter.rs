//! Adaptive jitter buffer: reordering, deduplication, late-packet rejection,
//! RFC 3550 + sliding-window jitter estimation, and PLC / in-band FEC signaling.
//!
//! Pure, deterministic (time is passed as `now_us: u64`), and zero-allocation after
//! construction.

use crate::audio::MAX_OPUS_PACKET;
use crate::opus::packet_may_have_fec;
use crate::ring::PacketFlags;

const JITTER_WINDOW: usize = 64;

/// Configuration for [`JitterBuffer`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JitterConfig {
    /// Nominal frame duration in microseconds (20_000 for 20 ms).
    pub frame_duration_us: u64,
    /// Minimum target buffering depth in milliseconds.
    pub min_delay_ms: u32,
    /// Maximum target buffering depth in milliseconds.
    pub max_delay_ms: u32,
    /// Initial buffering depth in milliseconds before playout starts.
    pub initial_delay_ms: u32,
    /// Number of packet slots (rounded up to a power of two, at least 16).
    pub capacity_slots: usize,
    /// Multiplier applied to RFC 3550 EWMA jitter when setting target depth.
    pub jitter_multiplier: f64,
    /// Allow returning [`PopAction::Fec`] when `playout_seq` is missing and
    /// `playout_seq + 1` is buffered with a SILK/Hybrid TOC.
    pub enable_fec: bool,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            frame_duration_us: 20_000,
            min_delay_ms: 20,
            max_delay_ms: 200,
            initial_delay_ms: 40,
            capacity_slots: 64,
            jitter_multiplier: 3.0,
            enable_fec: true,
        }
    }
}

/// Result of pushing a packet into [`JitterBuffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// Packet stored in its sequence slot.
    Stored,
    /// Packet with the same sequence number was already present.
    Duplicate,
    /// Packet arrived after its playout slot had already passed.
    Late,
    /// Packet sequence number was further ahead than the buffer capacity.
    TooFarAhead,
    /// Payload exceeded [`MAX_OPUS_PACKET`].
    Oversized,
}

/// Decision returned by [`JitterBuffer::pop`] on each playout tick.
#[derive(Clone, Copy, Debug)]
pub enum PopAction<'a> {
    /// Buffer is still priming to its target depth; play silence without advancing sequence.
    Buffering,
    /// Deliver this packet to the decoder.
    Packet {
        /// Sequence number.
        seq: u32,
        /// 48 kHz timestamp.
        timestamp_48k: u64,
        /// Flags.
        flags: PacketFlags,
        /// Arrival time in microseconds (for end-to-end latency metrics).
        arrival_us: u64,
        /// Encoded Opus payload.
        data: &'a [u8],
    },
    /// `seq` is missing, but `seq + 1` is already present and may carry in-band FEC.
    /// Caller should invoke `decoder.decode_fec(next_data, ...)`.
    Fec {
        /// Missing sequence number being recovered.
        seq: u32,
        /// Payload of `seq + 1` containing FEC data.
        next_data: &'a [u8],
    },
    /// `seq` is missing and cannot be recovered by FEC; caller should run PLC.
    Plc {
        /// Missing sequence number being concealed.
        seq: u32,
    },
    /// Adaptive buffer expansion: target delay increased, so insert one concealed/silence
    /// frame without advancing the playout sequence number.
    Expand,
}

/// Statistics tracked by [`JitterBuffer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitterStats {
    /// Total `push` calls.
    pub pushed: u64,
    /// Packets stored successfully.
    pub stored: u64,
    /// Packets played out via [`PopAction::Packet`].
    pub played: u64,
    /// Duplicate packets ignored.
    pub duplicates: u64,
    /// Late packets rejected.
    pub late: u64,
    /// Packets dropped because sequence jumped beyond slot capacity.
    pub overflow_drops: u64,
    /// Frames concealed via PLC.
    pub plc_frames: u64,
    /// Frames recovered via FEC.
    pub fec_frames: u64,
    /// Extra frames inserted via [`PopAction::Expand`] to grow playout delay.
    pub adaptive_expands: u64,
    /// Oldest buffered packets dropped to shrink excessive buffer depth.
    pub adaptive_drops: u64,
    /// Current number of packets buffered.
    pub buffered_frames: usize,
    /// Current adaptive target depth in frames.
    pub target_depth_frames: usize,
    /// Current RFC 3550 inter-arrival jitter estimate in microseconds.
    pub jitter_us: u64,
}

#[derive(Clone, Debug)]
struct Slot {
    occupied: bool,
    seq: u32,
    timestamp_48k: u64,
    arrival_us: u64,
    flags: PacketFlags,
    len: u16,
    data: [u8; MAX_OPUS_PACKET],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            occupied: false,
            seq: 0,
            timestamp_48k: 0,
            arrival_us: 0,
            flags: PacketFlags::default(),
            len: 0,
            data: [0u8; MAX_OPUS_PACKET],
        }
    }
}

/// Adaptive, fixed-memory jitter buffer.
#[derive(Debug)]
pub struct JitterBuffer {
    cfg: JitterConfig,
    slots: Box<[Slot]>,
    mask: usize,
    min_frames: usize,
    max_frames: usize,
    init_frames: usize,
    target_frames: usize,
    current_delay_frames: usize,
    buffered: usize,
    playout_seq: Option<u32>,
    buffering: bool,
    buffer_start_us: u64,
    consecutive_plc: u32,
    // RFC 3550 jitter estimator state
    last_arrival_us: Option<u64>,
    last_ts_us: Option<u64>,
    jitter_ewma_us: f64,
    // Fixed sliding window of recent |D| jitter samples (no heap allocs)
    jitter_window: [u64; JITTER_WINDOW],
    jitter_window_pos: usize,
    jitter_window_len: usize,
    stats: JitterStats,
}

impl JitterBuffer {
    /// Creates a jitter buffer and preallocates all packet slots.
    ///
    /// Non-finite or negative `jitter_multiplier` values are sanitized safely.
    pub fn new(mut cfg: JitterConfig) -> Self {
        let frame_us = cfg.frame_duration_us.max(1_000);
        cfg.frame_duration_us = frame_us;
        cfg.jitter_multiplier = if cfg.jitter_multiplier.is_finite() {
            cfg.jitter_multiplier.max(0.0)
        } else {
            JitterConfig::default().jitter_multiplier
        };
        let cap = cfg
            .capacity_slots
            .max(16)
            .checked_next_power_of_two()
            .expect("jitter buffer capacity overflow");
        let min_frames = ((u64::from(cfg.min_delay_ms) * 1_000).div_ceil(frame_us) as usize).max(1);
        let max_frames = ((u64::from(cfg.max_delay_ms) * 1_000).div_ceil(frame_us) as usize)
            .max(min_frames)
            .min(cap / 2);
        let init_frames = ((u64::from(cfg.initial_delay_ms) * 1_000).div_ceil(frame_us) as usize)
            .clamp(min_frames, max_frames);

        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(Slot::default());
        }

        let stats = JitterStats {
            target_depth_frames: init_frames,
            ..JitterStats::default()
        };

        Self {
            cfg,
            slots: slots.into_boxed_slice(),
            mask: cap - 1,
            min_frames,
            max_frames,
            init_frames,
            target_frames: init_frames,
            current_delay_frames: init_frames,
            buffered: 0,
            playout_seq: None,
            buffering: true,
            buffer_start_us: 0,
            consecutive_plc: 0,
            last_arrival_us: None,
            last_ts_us: None,
            jitter_ewma_us: 0.0,
            jitter_window: [0; JITTER_WINDOW],
            jitter_window_pos: 0,
            jitter_window_len: 0,
            stats,
        }
    }

    /// Current statistics snapshot.
    pub fn stats(&self) -> JitterStats {
        let mut s = self.stats;
        s.buffered_frames = self.buffered;
        s.target_depth_frames = self.target_frames;
        s.jitter_us = self.jitter_ewma_us.round() as u64;
        s
    }

    /// Current target buffering depth in frames.
    pub fn target_depth_frames(&self) -> usize {
        self.target_frames
    }

    /// Number of packets currently buffered.
    pub fn buffered_frames(&self) -> usize {
        self.buffered
    }

    /// Next sequence number expected for playout, if initialized.
    pub fn playout_seq(&self) -> Option<u32> {
        self.playout_seq
    }

    /// Clears all buffered packets and resets state without reallocating.
    pub fn reset(&mut self) {
        for s in &mut self.slots {
            s.occupied = false;
        }
        self.buffered = 0;
        self.target_frames = self.init_frames;
        self.current_delay_frames = self.init_frames;
        self.playout_seq = None;
        self.buffering = true;
        self.buffer_start_us = 0;
        self.consecutive_plc = 0;
        self.last_arrival_us = None;
        self.last_ts_us = None;
        self.jitter_ewma_us = 0.0;
        self.jitter_window_pos = 0;
        self.jitter_window_len = 0;
        self.stats = JitterStats {
            target_depth_frames: self.init_frames,
            ..JitterStats::default()
        };
    }

    /// Inserts an arriving packet at virtual/monotonic time `now_us`. Allocation-free.
    pub fn push(
        &mut self,
        seq: u32,
        timestamp_48k: u64,
        flags: PacketFlags,
        payload: &[u8],
        now_us: u64,
    ) -> PushOutcome {
        self.stats.pushed += 1;
        if payload.len() > MAX_OPUS_PACKET {
            return PushOutcome::Oversized;
        }

        // Convert 48 kHz timestamp to microseconds (exact for multiples of 48 ticks = 1 ms).
        let ts_us = timestamp_48k.saturating_mul(1_000) / 48;
        self.update_jitter(now_us, ts_us);

        let Some(base) = self.playout_seq else {
            self.playout_seq = Some(seq);
            self.buffering = true;
            self.buffer_start_us = now_us;
            self.store_slot(seq, timestamp_48k, flags, payload, now_us);
            return PushOutcome::Stored;
        };

        let delta = seq.wrapping_sub(base) as i32;
        if delta < 0 {
            // While still priming, allow an earlier-sequenced packet arriving out of order
            // to pull `playout_seq` back if it fits within capacity.
            if self.buffering && (delta.unsigned_abs() as usize) < self.slots.len() / 2 {
                self.playout_seq = Some(seq);
                self.store_slot(seq, timestamp_48k, flags, payload, now_us);
                return PushOutcome::Stored;
            }
            self.stats.late += 1;
            return PushOutcome::Late;
        }

        if (delta as usize) >= self.slots.len() {
            self.stats.overflow_drops += 1;
            return PushOutcome::TooFarAhead;
        }

        let idx = (seq as usize) & self.mask;
        if self.slots[idx].occupied && self.slots[idx].seq == seq {
            self.stats.duplicates += 1;
            return PushOutcome::Duplicate;
        }

        self.store_slot(seq, timestamp_48k, flags, payload, now_us);
        PushOutcome::Stored
    }

    /// Polls the next playout frame at time `now_us` (call once per frame period, e.g. 20 ms).
    /// Allocation-free; returned slices borrow the preallocated slot array.
    pub fn pop(&mut self, now_us: u64) -> PopAction<'_> {
        let Some(mut seq) = self.playout_seq else {
            return PopAction::Buffering;
        };

        if self.buffering {
            let target_us = self.target_frames as u64 * self.cfg.frame_duration_us;
            let elapsed = now_us.saturating_sub(self.buffer_start_us);
            if self.buffered < self.target_frames && elapsed < target_us {
                return PopAction::Buffering;
            }
            self.buffering = false;
            self.current_delay_frames = self.buffered.max(self.target_frames);
        }

        // Adaptive shrink: if the buffer has grown well past target (e.g. after a burst
        // or network spike subsided), drop one excess frame to restore low latency.
        while self.buffered > self.target_frames + 3 {
            let idx = (seq as usize) & self.mask;
            if self.slots[idx].occupied && self.slots[idx].seq == seq {
                self.slots[idx].occupied = false;
                self.buffered -= 1;
                self.stats.adaptive_drops += 1;
                self.current_delay_frames = self.current_delay_frames.saturating_sub(1);
            }
            seq = seq.wrapping_add(1);
            self.playout_seq = Some(seq);
        }

        let idx = (seq as usize) & self.mask;
        if self.slots[idx].occupied && self.slots[idx].seq == seq {
            self.slots[idx].occupied = false;
            self.buffered -= 1;
            self.consecutive_plc = 0;
            self.playout_seq = Some(seq.wrapping_add(1));
            self.stats.played += 1;
            let s = &self.slots[idx];
            return PopAction::Packet {
                seq: s.seq,
                timestamp_48k: s.timestamp_48k,
                flags: s.flags,
                arrival_us: s.arrival_us,
                data: &s.data[..usize::from(s.len)],
            };
        }

        // Adaptive expand: current packet hasn't arrived yet AND our effective delay is
        // below the adaptive target — hold `playout_seq` for one tick to let jittered
        // packets arrive in time.
        if self.current_delay_frames < self.target_frames {
            self.current_delay_frames += 1;
            self.stats.adaptive_expands += 1;
            return PopAction::Expand;
        }

        // Current slot is missing; check whether `seq + 1` is buffered and carries FEC.
        let next_seq = seq.wrapping_add(1);
        let next_idx = (next_seq as usize) & self.mask;
        if self.cfg.enable_fec
            && self.slots[next_idx].occupied
            && self.slots[next_idx].seq == next_seq
        {
            let next_len = usize::from(self.slots[next_idx].len);
            if packet_may_have_fec(&self.slots[next_idx].data[..next_len]) {
                self.consecutive_plc = 0;
                self.playout_seq = Some(next_seq);
                self.stats.fec_frames += 1;
                return PopAction::Fec {
                    seq,
                    next_data: &self.slots[next_idx].data[..next_len],
                };
            }
        }

        self.consecutive_plc += 1;
        self.playout_seq = Some(next_seq);
        self.stats.plc_frames += 1;
        if self.consecutive_plc >= 10 && self.buffered == 0 {
            // Extended outage/silence: re-prime when packets resume.
            self.buffering = true;
            self.buffer_start_us = now_us;
        }
        PopAction::Plc { seq }
    }

    fn store_slot(
        &mut self,
        seq: u32,
        timestamp_48k: u64,
        flags: PacketFlags,
        payload: &[u8],
        now_us: u64,
    ) {
        let idx = (seq as usize) & self.mask;
        let slot = &mut self.slots[idx];
        if !slot.occupied {
            self.buffered += 1;
        }
        slot.occupied = true;
        slot.seq = seq;
        slot.timestamp_48k = timestamp_48k;
        slot.arrival_us = now_us;
        slot.flags = flags;
        slot.len = payload.len() as u16;
        slot.data[..payload.len()].copy_from_slice(payload);
        self.stats.stored += 1;
    }

    fn update_jitter(&mut self, arrival_us: u64, ts_us: u64) {
        if let (Some(prev_arr), Some(prev_ts)) = (self.last_arrival_us, self.last_ts_us) {
            let d_arr = i128::from(arrival_us) - i128::from(prev_arr);
            let d_ts = i128::from(ts_us) - i128::from(prev_ts);
            let transit_diff = d_arr.abs_diff(d_ts).min(u128::from(u64::MAX)) as u64;
            // RFC 3550 §6.4.1 EWMA: J <- J + (|D| - J) / 16
            self.jitter_ewma_us += (transit_diff as f64 - self.jitter_ewma_us) / 16.0;

            self.jitter_window[self.jitter_window_pos] = transit_diff;
            self.jitter_window_pos = (self.jitter_window_pos + 1) % JITTER_WINDOW;
            if self.jitter_window_len < JITTER_WINDOW {
                self.jitter_window_len += 1;
            }
            self.recompute_target();
        }
        self.last_arrival_us = Some(arrival_us);
        self.last_ts_us = Some(ts_us);
    }

    fn recompute_target(&mut self) {
        let mut scratch = [0u64; JITTER_WINDOW];
        let n = self.jitter_window_len;
        scratch[..n].copy_from_slice(&self.jitter_window[..n]);
        scratch[..n].sort_unstable();
        let p95 = if n > 0 {
            scratch[(n * 95 / 100).min(n - 1)]
        } else {
            0
        };
        let desired_us = (self.jitter_ewma_us * self.cfg.jitter_multiplier).max(p95 as f64);
        let frames = (desired_us / self.cfg.frame_duration_us as f64).ceil() as usize;
        self.target_frames = frames.clamp(self.min_frames, self.max_frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_dedups_and_rejects_late() {
        let mut jb = JitterBuffer::new(JitterConfig {
            initial_delay_ms: 40, // 2 frames
            min_delay_ms: 20,
            max_delay_ms: 200,
            ..JitterConfig::default()
        });
        // Out-of-order arrival: 1, then 0, then duplicate 1, then 2.
        assert_eq!(
            jb.push(1, 960, PacketFlags::default(), &[0x08, 1], 20_000),
            PushOutcome::Stored
        );
        assert_eq!(
            jb.push(0, 0, PacketFlags::default(), &[0x08, 0], 25_000),
            PushOutcome::Stored
        );
        assert_eq!(
            jb.push(1, 960, PacketFlags::default(), &[0x08, 1], 26_000),
            PushOutcome::Duplicate
        );
        assert_eq!(
            jb.push(2, 1920, PacketFlags::default(), &[0x08, 2], 40_000),
            PushOutcome::Stored
        );

        let mut seqs = Vec::new();
        for tick in 0..3u64 {
            match jb.pop(40_000 + tick * 20_000) {
                PopAction::Packet { seq, data, .. } => {
                    assert_eq!(data[1], seq as u8);
                    seqs.push(seq);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(seqs, vec![0, 1, 2]);
        // Late packet 0 arrives after playout moved to 3.
        assert_eq!(
            jb.push(0, 0, PacketFlags::default(), &[0x08, 0], 100_000),
            PushOutcome::Late
        );
        assert_eq!(jb.stats().duplicates, 1);
        assert_eq!(jb.stats().late, 1);
    }

    #[test]
    fn signals_fec_when_next_packet_present_and_plc_otherwise() {
        let mut jb = JitterBuffer::new(JitterConfig {
            initial_delay_ms: 20,
            min_delay_ms: 20,
            ..JitterConfig::default()
        });
        // Packet 0 and 2 arrive (packet 1 lost); packet 2 has SILK TOC 0x08 -> FEC!
        jb.push(0, 0, PacketFlags::default(), &[0x08, 0], 0);
        jb.push(2, 1920, PacketFlags::default(), &[0x08, 2], 40_000);

        assert!(matches!(jb.pop(20_000), PopAction::Packet { seq: 0, .. }));
        assert!(matches!(jb.pop(40_000), PopAction::Fec { seq: 1, .. }));
        assert!(matches!(jb.pop(60_000), PopAction::Packet { seq: 2, .. }));
        assert!(matches!(jb.pop(80_000), PopAction::Plc { seq: 3 }));
        let st = jb.stats();
        assert_eq!(st.fec_frames, 1);
        assert_eq!(st.plc_frames, 1);
    }

    #[test]
    fn push_handles_i32_min_seq_wrap_and_huge_timestamp_jump() {
        let mut jb = JitterBuffer::new(JitterConfig {
            jitter_multiplier: f64::NAN,
            ..JitterConfig::default()
        });
        assert_eq!(
            jb.push(0, 0, PacketFlags::default(), &[0x08, 0], 0),
            PushOutcome::Stored
        );
        // `seq = 0x8000_0000` produces `delta == i32::MIN`; must not panic on negation,
        // and huge `timestamp_48k` jump must not overflow jitter arithmetic.
        assert_eq!(
            jb.push(
                0x8000_0000,
                u64::MAX,
                PacketFlags::default(),
                &[0x08, 1],
                20_000
            ),
            PushOutcome::Late
        );
        // After jitter spikes, reset() must restore initial target depth.
        jb.reset();
        assert_eq!(jb.target_depth_frames(), 2);
        assert_eq!(jb.buffered_frames(), 0);
        assert_eq!(jb.playout_seq(), None);
    }
}
