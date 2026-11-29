//! Example: Deterministic streaming over a choppy mobile network simulation
//! (`VirtualClock` + `NetworkSim` -> `JitterBuffer` -> `Decoder` + `LatencyHistogram`).
//!
//! Run: `cargo run --example jitter_sim`

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::clock::{Clock, VirtualClock};
use oggle_core::codec::{Decoder, EncoderConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig, PopAction};
use oggle_core::metrics::LatencyHistogram;
use oggle_core::sim::{NetProfile, NetworkSim};
use oggle_core::stream::StreamEncoder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const SEED: u64 = 42;
    const FRAMES: u32 = 250; // 5 seconds at 20 ms/frame

    let mut clock = VirtualClock::new(0);
    let mut sim = NetworkSim::new(SEED, NetProfile::choppy_mobile());
    let mut enc = StreamEncoder::new(EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        inband_fec: true,
        packet_loss_perc: 10,
        ..EncoderConfig::default()
    })?;
    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
    let mut pcm_out = vec![0i16; dec.max_frame_len()];
    let mut e2e_latency = LatencyHistogram::new();
    let mut sent_at = vec![0u64; FRAMES as usize];

    for tick in 0..(FRAMES + 15) {
        let now = clock.now_us();
        if tick < FRAMES {
            let frame: Vec<i16> = (0..320)
                .map(|j| {
                    let s = tick as usize * 320 + j;
                    ((2.0 * std::f64::consts::PI * 350.0 * s as f64 / 16_000.0).sin() * 8_000.0)
                        as i16
                })
                .collect();
            sent_at[tick as usize] = now;
            enc.push_pcm(&frame, |pkt| {
                sim.send(
                    now,
                    pkt.header.seq,
                    pkt.header.timestamp_48k,
                    pkt.header.flags,
                    pkt.data,
                );
            })?;
        }

        sim.deliver(now, |pkt| {
            jb.push(
                pkt.seq,
                pkt.timestamp_48k,
                pkt.flags,
                &pkt.payload,
                pkt.deliver_at_us,
            );
        });

        match jb.pop(now) {
            PopAction::Buffering => {}
            PopAction::Packet { seq, data, .. } => {
                e2e_latency.record_us(now.saturating_sub(sent_at[seq as usize]));
                let _ = dec.decode(Some(data), &mut pcm_out)?;
            }
            PopAction::Fec { next_data, .. } => {
                let _ = dec.decode_fec(next_data, &mut pcm_out[..320])?;
            }
            PopAction::Plc { .. } | PopAction::Expand => {
                let _ = dec.decode(None, &mut pcm_out[..320])?;
            }
        }
        clock.advance_us(20_000);
    }

    let st = jb.stats();
    let lat = e2e_latency.summary();
    println!("network (seed={SEED}): {:?}", sim.stats());
    println!(
        "jitter buffer: played={} fec={} plc={} expands={} dup={} late={} target_depth={} frames ({} ms)",
        st.played,
        st.fec_frames,
        st.plc_frames,
        st.adaptive_expands,
        st.duplicates,
        st.late,
        st.target_depth_frames,
        st.target_depth_frames * 20
    );
    println!(
        "end-to-end latency: p50={} ms, p95={} ms, p99={} ms, max={} ms",
        lat.p50_us / 1_000,
        lat.p95_us / 1_000,
        lat.p99_us / 1_000,
        lat.max_us / 1_000
    );
    Ok(())
}
