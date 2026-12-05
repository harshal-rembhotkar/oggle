//! Deterministic, seeded network simulator for testing and benchmarking jitter buffers.
//!
//! Models base latency, jitter, independent or Gilbert–Elliott burst loss, packet
//! reordering, and duplication — all driven by [`SimRng`] and microsecond virtual time.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::ring::PacketFlags;
use crate::rng::SimRng;

/// Network impairment profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetProfile {
    /// Minimum one-way propagation delay in microseconds.
    pub base_delay_us: u64,
    /// Peak random delay jitter in microseconds (added uniformly in `[0, jitter_us]`).
    pub jitter_us: u64,
    /// Independent packet loss probability in `[0.0, 1.0]` (used when `burst_loss_p == 0.0`).
    pub loss_rate: f64,
    /// Gilbert–Elliott transition probability Good → Bad (`0.0` disables burst model).
    pub burst_loss_p: f64,
    /// Gilbert–Elliott transition probability Bad → Good (e.g. `0.5` ≈ avg 2-packet burst).
    pub burst_recover_q: f64,
    /// Probability of applying extra reorder delay.
    pub reorder_prob: f64,
    /// Extra delay applied to reordered packets in microseconds.
    pub reorder_extra_delay_us: u64,
    /// Probability of duplicating a delivered packet.
    pub dup_prob: f64,
    /// Extra delay applied to the duplicate copy in microseconds.
    pub dup_extra_delay_us: u64,
}

impl Default for NetProfile {
    fn default() -> Self {
        Self {
            base_delay_us: 20_000,
            jitter_us: 10_000,
            loss_rate: 0.0,
            burst_loss_p: 0.0,
            burst_recover_q: 0.5,
            reorder_prob: 0.0,
            reorder_extra_delay_us: 35_000,
            dup_prob: 0.0,
            dup_extra_delay_us: 5_000,
        }
    }
}

impl NetProfile {
    /// Clean LAN-like link (10 ms base, 2 ms jitter, no loss).
    pub fn clean() -> Self {
        Self {
            base_delay_us: 10_000,
            jitter_us: 2_000,
            ..Self::default()
        }
    }

    /// Challenging Wi-Fi / mobile link (30 ms base, 40 ms jitter, 5% bursty loss, 10% reorder, 3% dup).
    pub fn choppy_mobile() -> Self {
        Self {
            base_delay_us: 30_000,
            jitter_us: 40_000,
            loss_rate: 0.0,
            burst_loss_p: 0.04,
            burst_recover_q: 0.45,
            reorder_prob: 0.10,
            reorder_extra_delay_us: 45_000,
            dup_prob: 0.03,
            dup_extra_delay_us: 12_000,
        }
    }
}

/// A packet delivered by [`NetworkSim`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPacket {
    /// Sequence number.
    pub seq: u32,
    /// 48 kHz timestamp.
    pub timestamp_48k: u64,
    /// Flags.
    pub flags: PacketFlags,
    /// Send time in microseconds.
    pub sent_us: u64,
    /// Delivery time in microseconds.
    pub deliver_at_us: u64,
    /// Payload bytes.
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct QueuedPacket {
    order_id: u64,
    pkt: SimPacket,
}

impl Ord for QueuedPacket {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by `deliver_at_us`, tie-broken deterministically by `order_id`.
        other
            .pkt
            .deliver_at_us
            .cmp(&self.pkt.deliver_at_us)
            .then_with(|| other.order_id.cmp(&self.order_id))
    }
}

impl PartialOrd for QueuedPacket {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Counters recorded by [`NetworkSim`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimStats {
    /// Total packets submitted.
    pub sent: u64,
    /// Packets delivered (including duplicates).
    pub delivered: u64,
    /// Packets dropped by loss model.
    pub dropped: u64,
    /// Packets delayed for reordering.
    pub reordered: u64,
    /// Duplicate copies injected.
    pub duplicated: u64,
}

/// Seeded virtual-time network simulator.
#[derive(Debug)]
pub struct NetworkSim {
    rng: SimRng,
    profile: NetProfile,
    in_burst_loss: bool,
    next_order_id: u64,
    queue: BinaryHeap<QueuedPacket>,
    stats: SimStats,
}

impl NetworkSim {
    /// Creates a simulator from a fixed seed and impairment profile.
    pub fn new(seed: u64, profile: NetProfile) -> Self {
        Self {
            rng: SimRng::new(seed),
            profile,
            in_burst_loss: false,
            next_order_id: 0,
            queue: BinaryHeap::new(),
            stats: SimStats::default(),
        }
    }

    /// Simulator statistics.
    pub fn stats(&self) -> SimStats {
        self.stats
    }

    /// Packets still in flight.
    pub fn in_flight(&self) -> usize {
        self.queue.len()
    }

    /// Submits a packet at time `now_us`.
    pub fn send(
        &mut self,
        now_us: u64,
        seq: u32,
        timestamp_48k: u64,
        flags: PacketFlags,
        payload: &[u8],
    ) {
        self.stats.sent += 1;
        if self.should_drop() {
            self.stats.dropped += 1;
            return;
        }
        let jitter = self.rng.range(0, self.profile.jitter_us.saturating_add(1));
        let mut delay = self.profile.base_delay_us.saturating_add(jitter);
        if self.profile.reorder_prob > 0.0 && self.rng.chance(self.profile.reorder_prob) {
            delay = delay.saturating_add(self.profile.reorder_extra_delay_us);
            self.stats.reordered += 1;
        }
        let deliver_at_us = now_us.saturating_add(delay);
        self.enqueue(SimPacket {
            seq,
            timestamp_48k,
            flags,
            sent_us: now_us,
            deliver_at_us,
            payload: payload.to_vec(),
        });

        if self.profile.dup_prob > 0.0 && self.rng.chance(self.profile.dup_prob) {
            self.stats.duplicated += 1;
            let dup_at = deliver_at_us.saturating_add(self.profile.dup_extra_delay_us);
            self.enqueue(SimPacket {
                seq,
                timestamp_48k,
                flags,
                sent_us: now_us,
                deliver_at_us: dup_at,
                payload: payload.to_vec(),
            });
        }
    }

    /// Delivers all packets scheduled for `<= now_us` in arrival order.
    pub fn deliver<F: FnMut(SimPacket)>(&mut self, now_us: u64, mut on_packet: F) {
        while let Some(top) = self.queue.peek() {
            if top.pkt.deliver_at_us > now_us {
                break;
            }
            if let Some(item) = self.queue.pop() {
                self.stats.delivered += 1;
                on_packet(item.pkt);
            }
        }
    }

    fn enqueue(&mut self, pkt: SimPacket) {
        let order_id = self.next_order_id;
        self.next_order_id += 1;
        self.queue.push(QueuedPacket { order_id, pkt });
    }

    fn should_drop(&mut self) -> bool {
        if self.profile.burst_loss_p > 0.0 {
            if self.in_burst_loss {
                if self.rng.chance(self.profile.burst_recover_q) {
                    self.in_burst_loss = false;
                }
            } else if self.rng.chance(self.profile.burst_loss_p) {
                self.in_burst_loss = true;
            }
            self.in_burst_loss
        } else {
            self.profile.loss_rate > 0.0 && self.rng.chance(self.profile.loss_rate)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_from_seed_is_identical() {
        let run = |seed| {
            let mut sim = NetworkSim::new(seed, NetProfile::choppy_mobile());
            let mut out = Vec::new();
            for i in 0..100u32 {
                let t = u64::from(i) * 20_000;
                sim.send(t, i, u64::from(i) * 960, PacketFlags::default(), &[i as u8]);
                sim.deliver(t, |p| out.push((p.seq, p.deliver_at_us)));
            }
            sim.deliver(u64::MAX, |p| out.push((p.seq, p.deliver_at_us)));
            (out, sim.stats())
        };
        let (a, sa) = run(12345);
        let (b, sb) = run(12345);
        assert_eq!(a, b);
        assert_eq!(sa, sb);
        assert!(sa.dropped > 0);
        assert!(sa.reordered > 0);
    }

    #[test]
    fn saturates_extreme_jitter_without_overflow() {
        let profile = NetProfile {
            base_delay_us: u64::MAX - 10,
            jitter_us: u64::MAX,
            ..NetProfile::default()
        };
        let mut sim = NetworkSim::new(1, profile);
        sim.send(100, 0, 0, PacketFlags::default(), b"hi");
        let mut delivered = 0usize;
        sim.deliver(u64::MAX, |_| delivered += 1);
        assert_eq!(delivered, 1);
    }
}
