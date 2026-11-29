//! Seeded jitter / loss / reorder / duplicate scenario tests driven by `VirtualClock`.

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::clock::{Clock, VirtualClock};
use oggle_core::codec::{Decoder, EncoderConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig, PopAction};
use oggle_core::sim::{NetProfile, NetworkSim};
use oggle_core::stream::StreamEncoder;

fn run_scenario(
    seed: u64,
    profile: NetProfile,
    frames: u32,
) -> (Vec<u32>, Vec<i16>, oggle_core::jitter::JitterStats) {
    let mut clock = VirtualClock::new(0);
    let mut sim = NetworkSim::new(seed, profile);
    let mut enc = StreamEncoder::new(EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        inband_fec: true,
        packet_loss_perc: 10,
        ..EncoderConfig::default()
    })
    .unwrap();
    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono).unwrap();
    let mut pcm_scratch = vec![0i16; dec.max_frame_len()];
    let mut played_seqs = Vec::new();
    let mut out_pcm = Vec::new();

    // Run `frames` send ticks + 15 drain ticks.
    for tick in 0..(frames + 15) {
        let now = clock.now_us();
        if tick < frames {
            let frame_pcm: Vec<i16> = (0..320)
                .map(|j| {
                    let s = tick as usize * 320 + j;
                    ((2.0 * std::f64::consts::PI * 440.0 * s as f64 / 16_000.0).sin() * 9_000.0)
                        as i16
                })
                .collect();
            enc.push_pcm(&frame_pcm, |pkt| {
                sim.send(
                    now,
                    pkt.header.seq,
                    pkt.header.timestamp_48k,
                    pkt.header.flags,
                    pkt.data,
                );
            })
            .unwrap();
        }

        sim.deliver(now, |p| {
            jb.push(p.seq, p.timestamp_48k, p.flags, &p.payload, p.deliver_at_us);
        });

        match jb.pop(now) {
            PopAction::Buffering => {}
            PopAction::Packet { seq, data, .. } => {
                played_seqs.push(seq);
                let n = dec.decode(Some(data), &mut pcm_scratch).unwrap();
                out_pcm.extend_from_slice(&pcm_scratch[..n]);
            }
            PopAction::Fec { seq, next_data } => {
                played_seqs.push(seq);
                let n = dec.decode_fec(next_data, &mut pcm_scratch[..320]).unwrap();
                out_pcm.extend_from_slice(&pcm_scratch[..n]);
            }
            PopAction::Plc { seq } => {
                played_seqs.push(seq);
                let n = dec.decode(None, &mut pcm_scratch[..320]).unwrap();
                out_pcm.extend_from_slice(&pcm_scratch[..n]);
            }
            PopAction::Expand => {
                let n = dec.decode(None, &mut pcm_scratch[..320]).unwrap();
                out_pcm.extend_from_slice(&pcm_scratch[..n]);
            }
        }
        clock.advance_us(20_000);
    }
    (played_seqs, out_pcm, jb.stats())
}

#[test]
fn clean_link_delivers_all_frames_without_plc() {
    let (seqs, pcm, st) = run_scenario(1, NetProfile::clean(), 100);
    assert_eq!(st.played, 100);
    assert_eq!(st.duplicates, 0);
    assert_eq!(st.late, 0);
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
    assert!(pcm.len() >= 100 * 320);
}

#[test]
fn choppy_mobile_replays_bit_exact_and_stays_monotonic() {
    for seed in [7u64, 42, 999, 2026] {
        let (seqs_a, pcm_a, st_a) = run_scenario(seed, NetProfile::choppy_mobile(), 200);
        let (seqs_b, pcm_b, st_b) = run_scenario(seed, NetProfile::choppy_mobile(), 200);
        assert_eq!(seqs_a, seqs_b, "seed {seed} must replay identically");
        assert_eq!(pcm_a, pcm_b, "seed {seed} PCM must replay identically");
        assert_eq!(st_a, st_b, "seed {seed} stats must replay identically");

        // Property: playout sequence numbers are strictly increasing (no reordering leaks or dups).
        assert!(
            seqs_a
                .windows(2)
                .all(|w| (w[1].wrapping_sub(w[0]) as i32) > 0),
            "seed {seed}: non-monotonic playout sequence"
        );
        // Adaptive target depth should have expanded above the 1-frame minimum under 40 ms jitter.
        assert!(
            st_a.target_depth_frames >= 2,
            "seed {seed}: target depth failed to adapt (got {})",
            st_a.target_depth_frames
        );
        assert!(
            st_a.played > 150,
            "seed {seed}: too few packets played ({})",
            st_a.played
        );
    }
}
