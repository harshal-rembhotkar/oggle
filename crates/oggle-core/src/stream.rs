//! Frame-at-a-time streaming encoder and decoder.
//!
//! Designed for the real-time audio path: all buffers are preallocated at construction,
//! and per-chunk / per-packet methods never allocate or lock.

use crate::audio::{Channels, FrameDuration, MAX_OPUS_PACKET, SampleRate};
use crate::codec::{CodecError, Decoder, Encoder, EncoderConfig};
use crate::opus::{packet_may_have_fec, packet_samples_48k};
use crate::packet::PacketHeader;
use crate::ring::{PacketFlags, PacketSlot, Producer};

/// Borrowed packet emitted by [`StreamEncoder`].
#[derive(Clone, Copy, Debug)]
pub struct EncodedPacket<'a> {
    /// Wire-compatible header (sequence number, 48 kHz timestamp, flags).
    pub header: PacketHeader,
    /// Raw Opus packet bytes.
    pub data: &'a [u8],
}

/// Summary returned by [`StreamEncoder::push_pcm_to_ring`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamEncodeReport {
    /// Packets encoded and pushed into the ring.
    pub pushed: usize,
    /// Packets dropped because the destination ring was full.
    pub dropped_full: usize,
}

/// Accepts arbitrary-sized interleaved `i16` PCM chunks, frames them into fixed Opus
/// frames (20 ms by default), and emits sequenced packets without allocating.
#[derive(Debug)]
pub struct StreamEncoder {
    encoder: Encoder,
    channels: usize,
    frame_ticks_48k: u64,
    frame_buf: Box<[i16]>,
    frame_fill: usize,
    pkt_buf: [u8; MAX_OPUS_PACKET],
    next_seq: u32,
    next_timestamp_48k: u64,
    inband_fec: bool,
}

impl StreamEncoder {
    /// Creates a streaming encoder. Allocates the encoder state and one frame buffer.
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        let encoder = Encoder::new(cfg)?;
        let frame_len = encoder.frame_len();
        Ok(Self {
            channels: cfg.channels.count(),
            frame_ticks_48k: cfg.frame.ticks_48k(),
            frame_buf: vec![0i16; frame_len].into_boxed_slice(),
            frame_fill: 0,
            pkt_buf: [0u8; MAX_OPUS_PACKET],
            next_seq: 0,
            next_timestamp_48k: 0,
            inband_fec: cfg.inband_fec,
            encoder,
        })
    }

    /// Underlying encoder configuration.
    pub fn config(&self) -> &EncoderConfig {
        self.encoder.config()
    }

    /// Interleaved samples per Opus frame.
    pub fn frame_len(&self) -> usize {
        self.frame_buf.len()
    }

    /// Encoder lookahead in 48 kHz ticks (`OpusHead::pre_skip`).
    pub fn pre_skip_48k(&self) -> u16 {
        self.encoder.pre_skip_48k()
    }

    /// Next sequence number to be assigned.
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Next 48 kHz timestamp to be assigned.
    pub fn next_timestamp_48k(&self) -> u64 {
        self.next_timestamp_48k
    }

    /// Resets encoder state, framing buffer, and counters.
    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.encoder.reset()?;
        self.frame_fill = 0;
        self.next_seq = 0;
        self.next_timestamp_48k = 0;
        Ok(())
    }

    /// Feeds interleaved `i16` PCM of any channel-aligned length and calls `on_packet` for
    /// each complete frame encoded. Returns the number of packets emitted.
    pub fn push_pcm<F>(&mut self, pcm: &[i16], mut on_packet: F) -> Result<usize, CodecError>
    where
        F: FnMut(EncodedPacket<'_>),
    {
        if pcm.len() % self.channels != 0 {
            return Err(CodecError::UnalignedPcm {
                channels: self.channels,
                got: pcm.len(),
            });
        }
        let frame_len = self.frame_buf.len();
        let mut off = 0;
        let mut emitted = 0;
        while off < pcm.len() {
            let take = (frame_len - self.frame_fill).min(pcm.len() - off);
            self.frame_buf[self.frame_fill..self.frame_fill + take]
                .copy_from_slice(&pcm[off..off + take]);
            self.frame_fill += take;
            off += take;
            if self.frame_fill == frame_len {
                let pkt = self.encode_buffered(false)?;
                on_packet(pkt);
                emitted += 1;
            }
        }
        Ok(emitted)
    }

    /// Feeds PCM and writes encoded packets directly into a lock-free SPSC [`PacketSlot`]
    /// ring (in-place, zero allocations). `time_us` is stamped onto each emitted slot.
    pub fn push_pcm_to_ring(
        &mut self,
        pcm: &[i16],
        time_us: u64,
        tx: &mut Producer<PacketSlot>,
    ) -> Result<StreamEncodeReport, CodecError> {
        let mut report = StreamEncodeReport::default();
        self.push_pcm(pcm, |pkt| {
            let ok = tx.try_push_with(|slot| {
                slot.seq = pkt.header.seq;
                slot.timestamp_48k = pkt.header.timestamp_48k;
                slot.time_us = time_us;
                slot.flags = pkt.header.flags;
                let _ = slot.set_payload(pkt.data);
            });
            if ok {
                report.pushed += 1;
            } else {
                report.dropped_full += 1;
            }
        })?;
        Ok(report)
    }

    /// Pads any partial frame with silence, encodes it with `PacketFlags::EOS`, and calls
    /// `on_packet`. Returns `true` if a frame was emitted.
    pub fn flush_eos<F>(&mut self, mut on_packet: F) -> Result<bool, CodecError>
    where
        F: FnMut(EncodedPacket<'_>),
    {
        if self.frame_fill == 0 {
            return Ok(false);
        }
        self.frame_buf[self.frame_fill..].fill(0);
        let pkt = self.encode_buffered(true)?;
        on_packet(pkt);
        Ok(true)
    }

    fn encode_buffered(&mut self, eos: bool) -> Result<EncodedPacket<'_>, CodecError> {
        let n = self.encoder.encode(&self.frame_buf, &mut self.pkt_buf)?;
        self.frame_fill = 0;
        let seq = self.next_seq;
        let timestamp_48k = self.next_timestamp_48k;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_timestamp_48k = self.next_timestamp_48k.wrapping_add(self.frame_ticks_48k);
        let mut flags = 0u8;
        if eos {
            flags |= PacketFlags::EOS;
        }
        if self.inband_fec {
            flags |= PacketFlags::FEC;
        }
        Ok(EncodedPacket {
            header: PacketHeader {
                seq,
                timestamp_48k,
                flags: PacketFlags(flags),
            },
            data: &self.pkt_buf[..n],
        })
    }
}

/// Configuration for [`StreamDecoder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamDecoderConfig {
    /// Output sample rate.
    pub sample_rate: SampleRate,
    /// Output channel layout.
    pub channels: Channels,
    /// Nominal frame duration (used for PLC synthesis).
    pub frame: FrameDuration,
    /// Maximum number of consecutive PLC frames synthesized on a single sequence gap.
    pub max_plc_burst: u32,
    /// When a single/final missing frame precedes an arriving packet, attempt in-band FEC
    /// recovery from the arriving packet before decoding it.
    pub use_inband_fec: bool,
}

impl Default for StreamDecoderConfig {
    fn default() -> Self {
        Self {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            frame: FrameDuration::Ms20,
            max_plc_burst: 5,
            use_inband_fec: true,
        }
    }
}

/// Counters maintained by [`StreamDecoder`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamDecodeStats {
    /// Real packets decoded.
    pub packets_decoded: u64,
    /// Frames synthesized via PLC.
    pub plc_frames: u64,
    /// Frames recovered via in-band FEC.
    pub fec_frames: u64,
    /// Late or duplicate packets ignored.
    pub dropped_late_or_dup: u64,
    /// Samples dropped when writing to a full sample ring.
    pub dropped_ring_samples: u64,
}

/// Packet-at-a-time streaming Opus decoder with gap concealment (PLC / FEC).
#[derive(Debug)]
pub struct StreamDecoder {
    decoder: Decoder,
    cfg: StreamDecoderConfig,
    plc_len: usize,
    pcm_buf: Box<[i16]>,
    expected_seq: Option<u32>,
    stats: StreamDecodeStats,
}

impl StreamDecoder {
    /// Creates a streaming decoder and preallocates its scratch PCM buffer.
    pub fn new(cfg: StreamDecoderConfig) -> Result<Self, CodecError> {
        let decoder = Decoder::new(cfg.sample_rate, cfg.channels)?;
        let plc_len = cfg.frame.samples(cfg.sample_rate) * cfg.channels.count();
        let max_len = decoder.max_frame_len().max(plc_len);
        Ok(Self {
            decoder,
            cfg,
            plc_len,
            pcm_buf: vec![0i16; max_len].into_boxed_slice(),
            expected_seq: None,
            stats: StreamDecodeStats::default(),
        })
    }

    /// Decoder configuration.
    pub fn config(&self) -> StreamDecoderConfig {
        self.cfg
    }

    /// Counters.
    pub fn stats(&self) -> StreamDecodeStats {
        self.stats
    }

    /// Expected next sequence number, if initialized.
    pub fn expected_seq(&self) -> Option<u32> {
        self.expected_seq
    }

    /// Resets decoder state and sequence tracking.
    pub fn reset(&mut self) -> Result<(), CodecError> {
        self.decoder.reset()?;
        self.expected_seq = None;
        self.stats = StreamDecodeStats::default();
        Ok(())
    }

    /// Decodes a packet with sequence number `seq`, synthesizing PLC/FEC for any missing
    /// sequence numbers first, and calls `on_pcm` with each decoded frame (interleaved `i16`).
    ///
    /// Late or duplicate packets (`seq < expected_seq` in wrapping 32-bit space) are ignored.
    /// Returns total interleaved samples emitted.
    pub fn decode_with_gap<F>(
        &mut self,
        seq: u32,
        payload: &[u8],
        mut on_pcm: F,
    ) -> Result<usize, CodecError>
    where
        F: FnMut(&[i16]),
    {
        // Validate the packet TOC before emitting any gap concealment so empty/truncated
        // packets don't spuriously advance sequence state.
        if packet_samples_48k(payload).is_err() {
            return Err(CodecError::Opus {
                code: opusic_sys::OPUS_INVALID_PACKET,
            });
        }

        let ch = self.cfg.channels.count();
        let mut total = 0usize;

        if let Some(exp) = self.expected_seq {
            let delta = seq.wrapping_sub(exp) as i32;
            if delta < 0 {
                self.stats.dropped_late_or_dup += 1;
                return Ok(0);
            }
            if delta > 0 {
                let missing = (delta as u32).min(self.cfg.max_plc_burst);
                let try_fec =
                    self.cfg.use_inband_fec && missing > 0 && packet_may_have_fec(payload);
                let plc_count = if try_fec { missing - 1 } else { missing };
                let mut cur_seq = seq.wrapping_sub(missing);
                for _ in 0..plc_count {
                    let n = self
                        .decoder
                        .decode(None, &mut self.pcm_buf[..self.plc_len])?;
                    let samples = n * ch;
                    on_pcm(&self.pcm_buf[..samples]);
                    total += samples;
                    self.stats.plc_frames += 1;
                    cur_seq = cur_seq.wrapping_add(1);
                    self.expected_seq = Some(cur_seq);
                }
                if try_fec {
                    let n = self
                        .decoder
                        .decode_fec(payload, &mut self.pcm_buf[..self.plc_len])?;
                    let samples = n * ch;
                    on_pcm(&self.pcm_buf[..samples]);
                    total += samples;
                    self.stats.fec_frames += 1;
                    cur_seq = cur_seq.wrapping_add(1);
                    self.expected_seq = Some(cur_seq);
                }
            }
        }

        let n = self.decoder.decode(Some(payload), &mut self.pcm_buf)?;
        let samples = n * ch;
        on_pcm(&self.pcm_buf[..samples]);
        total += samples;
        self.stats.packets_decoded += 1;
        self.expected_seq = Some(seq.wrapping_add(1));
        Ok(total)
    }

    /// Synthesizes one missing frame via PLC (e.g. when a jitter buffer signals a lost
    /// slot) and advances `expected_seq`.
    pub fn conceal_one<F>(&mut self, mut on_pcm: F) -> Result<usize, CodecError>
    where
        F: FnMut(&[i16]),
    {
        let ch = self.cfg.channels.count();
        let n = self
            .decoder
            .decode(None, &mut self.pcm_buf[..self.plc_len])?;
        let samples = n * ch;
        on_pcm(&self.pcm_buf[..samples]);
        self.stats.plc_frames += 1;
        if let Some(exp) = self.expected_seq {
            self.expected_seq = Some(exp.wrapping_add(1));
        }
        Ok(samples)
    }

    /// Decodes a packet (with gap concealment) directly into an SPSC `i16` sample ring.
    pub fn decode_into_ring(
        &mut self,
        seq: u32,
        payload: &[u8],
        pcm_tx: &mut Producer<i16>,
    ) -> Result<usize, CodecError> {
        let mut pushed_total = 0usize;
        let mut dropped = 0u64;
        self.decode_with_gap(seq, payload, |frame| {
            let n = pcm_tx.push_slice(frame);
            pushed_total += n;
            dropped += (frame.len() - n) as u64;
        })?;
        self.stats.dropped_ring_samples += dropped;
        Ok(pushed_total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::spsc_ring;

    fn sine(rate: SampleRate, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| {
                ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / f64::from(rate.hz())).sin()
                    * 10_000.0) as i16
            })
            .collect()
    }

    #[test]
    fn stream_encode_decode_with_arbitrary_chunks_and_loss() {
        let cfg = EncoderConfig {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            inband_fec: true,
            packet_loss_perc: 10,
            ..EncoderConfig::default()
        };
        let mut enc = StreamEncoder::new(cfg).unwrap();
        let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();

        let input = sine(SampleRate::Hz16000, 320 * 10 + 100); // 10 full frames + partial
        let mut packets = Vec::new();
        for chunk in input.chunks(113) {
            enc.push_pcm(chunk, |p| packets.push((p.header, p.data.to_vec())))
                .unwrap();
        }
        assert!(
            enc.flush_eos(|p| packets.push((p.header, p.data.to_vec())))
                .unwrap()
        );
        assert_eq!(packets.len(), 11);
        assert!(packets.last().unwrap().0.flags.eos());

        let mut decoded = Vec::new();
        for (i, (hdr, data)) in packets.iter().enumerate() {
            if i == 4 {
                // Drop packet 4 -> triggers 1 FEC recovery when packet 5 arrives.
                continue;
            }
            dec.decode_with_gap(hdr.seq, data, |pcm| decoded.extend_from_slice(pcm))
                .unwrap();
            if i == 2 {
                // Duplicate packet 2 -> ignored.
                dec.decode_with_gap(hdr.seq, data, |pcm| decoded.extend_from_slice(pcm))
                    .unwrap();
            }
        }

        assert_eq!(decoded.len(), 11 * 320);
        let st = dec.stats();
        assert_eq!(st.packets_decoded, 10);
        assert_eq!(st.fec_frames, 1);
        assert_eq!(st.plc_frames, 0);
        assert_eq!(st.dropped_late_or_dup, 1);
    }

    #[test]
    fn stream_through_spsc_rings() {
        let mut enc = StreamEncoder::new(EncoderConfig::default()).unwrap();
        let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
        let (mut pkt_tx, mut pkt_rx) = spsc_ring::<PacketSlot>(16);
        let (mut pcm_tx, pcm_rx) = spsc_ring::<i16>(4096);

        let input = sine(SampleRate::Hz16000, 320 * 5);
        let rep = enc.push_pcm_to_ring(&input, 1_000, &mut pkt_tx).unwrap();
        assert_eq!(rep.pushed, 5);
        assert_eq!(rep.dropped_full, 0);

        while let Some(res) =
            pkt_rx.try_pop_with(|slot| dec.decode_into_ring(slot.seq, slot.payload(), &mut pcm_tx))
        {
            assert_eq!(res.unwrap(), 320);
        }
        assert_eq!(pcm_rx.len(), 320 * 5);
    }

    #[test]
    fn corrupt_packet_after_gap_does_not_corrupt_sequence_and_celt_skips_fec() {
        let mut enc = StreamEncoder::new(EncoderConfig {
            channels: Channels::Stereo,
            ..EncoderConfig::default()
        })
        .unwrap();
        assert!(matches!(
            enc.push_pcm(&[0i16; 3], |_| {}),
            Err(CodecError::UnalignedPcm {
                channels: 2,
                got: 3
            })
        ));

        let mut mono_enc = StreamEncoder::new(EncoderConfig {
            application: crate::codec::Application::LowDelay, // CELT-only
            ..EncoderConfig::default()
        })
        .unwrap();
        let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
        let input = sine(SampleRate::Hz16000, 320 * 4);
        let mut pkts = Vec::new();
        mono_enc
            .push_pcm(&input, |p| pkts.push((p.header.seq, p.data.to_vec())))
            .unwrap();

        dec.decode_with_gap(pkts[0].0, &pkts[0].1, |_| {}).unwrap();
        // Empty/corrupt packet at seq 2 must fail before emitting PLC or advancing seq.
        assert!(dec.decode_with_gap(2, &[], |_| {}).is_err());
        assert_eq!(dec.expected_seq(), Some(1));
        assert_eq!(dec.stats().plc_frames, 0);

        // Now deliver CELT-only packet 2 (skipping 1): must count as PLC, not FEC.
        dec.decode_with_gap(pkts[2].0, &pkts[2].1, |_| {}).unwrap();
        assert_eq!(dec.stats().fec_frames, 0);
        assert_eq!(dec.stats().plc_frames, 1);
    }
}
