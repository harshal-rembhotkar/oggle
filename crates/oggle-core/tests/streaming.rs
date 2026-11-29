//! Milestone 2 integration tests: live Ogg streaming (1 packet/page) and
//! multi-threaded SPSC streaming pipeline.

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::{Application, EncoderConfig};
use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy};
use oggle_core::opus::{OpusHead, OpusTags};
use oggle_core::ring::{PacketSlot, spsc_ring};
use oggle_core::stream::{StreamDecoder, StreamDecoderConfig, StreamEncoder};

fn sine_i16(rate: SampleRate, frames: usize, freq_hz: f64) -> Vec<i16> {
    (0..frames)
        .map(|i| {
            ((2.0 * std::f64::consts::PI * freq_hz * i as f64 / f64::from(rate.hz())).sin()
                * 10_000.0) as i16
        })
        .collect()
}

#[test]
fn live_ogg_streaming_one_packet_per_page_arbitrary_chunks() {
    let enc_cfg = EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        application: Application::Audio,
        bitrate_bps: Some(32_000),
        ..EncoderConfig::default()
    };
    let mut enc = StreamEncoder::new(enc_cfg).unwrap();
    let mut mux = Muxer::new(0x0042, PagePolicy::STREAMING);
    let mut demux = Demuxer::new(DemuxConfig::default());
    let mut dec = StreamDecoder::new(StreamDecoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        ..StreamDecoderConfig::default()
    })
    .unwrap();

    let mut wire = Vec::new();
    let head = OpusHead::new(1, enc.pre_skip_48k(), 16_000);
    let tags = OpusTags {
        vendor: "oggle-stream".into(),
        comments: vec![],
    };
    mux.write_header_packet(&head.to_bytes(), &mut wire)
        .unwrap();
    mux.write_header_packet(&tags.to_bytes(), &mut wire)
        .unwrap();

    let input = sine_i16(SampleRate::Hz16000, 320 * 25, 440.0);
    let mut decoded = Vec::new();
    let mut seen_headers = 0usize;
    let mut audio_seq = 0u32;

    // Stream PCM in odd-sized chunks, mux each packet immediately (1 packet/page),
    // and feed the demuxer in 13-byte network fragments.
    for pcm_chunk in input.chunks(97) {
        enc.push_pcm(pcm_chunk, |pkt| {
            mux.write_packet(pkt.data, pkt.header.timestamp_48k + 960, false, &mut wire)
                .unwrap();
        })
        .unwrap();

        let mut off = 0;
        while off < wire.len() {
            let end = (off + 13).min(wire.len());
            off += demux.feed(&wire[off..end]);
            while let Some(ogg_pkt) = demux.next_packet() {
                if seen_headers == 0 {
                    assert_eq!(OpusHead::parse(ogg_pkt.data).unwrap().channels, 1);
                    seen_headers += 1;
                } else if seen_headers == 1 {
                    assert_eq!(
                        OpusTags::parse(ogg_pkt.data).unwrap().vendor,
                        "oggle-stream"
                    );
                    seen_headers += 1;
                } else {
                    dec.decode_with_gap(audio_seq, ogg_pkt.data, |pcm| {
                        decoded.extend_from_slice(pcm);
                    })
                    .unwrap();
                    audio_seq += 1;
                }
            }
        }
        wire.clear();
    }

    assert_eq!(seen_headers, 2);
    assert_eq!(audio_seq, 25);
    assert_eq!(decoded.len(), input.len());
    assert_eq!(demux.stats().bytes_skipped, 0);
    assert_eq!(dec.stats().packets_decoded, 25);
}

#[test]
fn multithreaded_spsc_encode_decode_pipeline() {
    let total_frames = 50usize;
    let frame_samples = 320usize;
    let input = sine_i16(SampleRate::Hz16000, total_frames * frame_samples, 440.0);

    let (mut in_pcm_tx, mut in_pcm_rx) = spsc_ring::<i16>(4096);
    let (mut pkt_tx, mut pkt_rx) = spsc_ring::<PacketSlot>(32);
    let (mut out_pcm_tx, mut out_pcm_rx) = spsc_ring::<i16>(4096);

    let encode_thread = std::thread::spawn(move || {
        let mut enc = StreamEncoder::new(EncoderConfig::default()).unwrap();
        let mut scratch = [0i16; 160];
        let mut encoded_pkts = 0usize;
        while encoded_pkts < total_frames {
            let n = in_pcm_rx.pop_slice(&mut scratch);
            if n == 0 {
                std::thread::yield_now();
                continue;
            }
            enc.push_pcm(&scratch[..n], |pkt| {
                while !pkt_tx.try_push_with(|slot| {
                    slot.seq = pkt.header.seq;
                    slot.timestamp_48k = pkt.header.timestamp_48k;
                    slot.flags = pkt.header.flags;
                    let _ = slot.set_payload(pkt.data);
                }) {
                    std::thread::yield_now();
                }
                encoded_pkts += 1;
            })
            .unwrap();
        }
    });

    let decode_thread = std::thread::spawn(move || {
        let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
        let mut decoded_pkts = 0usize;
        while decoded_pkts < total_frames {
            let got = pkt_rx.try_pop_with(|slot| {
                dec.decode_with_gap(slot.seq, slot.payload(), |pcm| {
                    let mut off = 0;
                    while off < pcm.len() {
                        let pushed = out_pcm_tx.push_slice(&pcm[off..]);
                        if pushed == 0 {
                            std::thread::yield_now();
                        } else {
                            off += pushed;
                        }
                    }
                })
                .unwrap();
            });
            if got.is_some() {
                decoded_pkts += 1;
            } else {
                std::thread::yield_now();
            }
        }
    });

    // Feed input samples and drain output samples concurrently.
    let mut fed = 0usize;
    let mut out = Vec::with_capacity(input.len());
    let mut drain = [0i16; 256];
    while out.len() < input.len() {
        if fed < input.len() {
            fed += in_pcm_tx.push_slice(&input[fed..]);
        }
        let n = out_pcm_rx.pop_slice(&mut drain);
        if n > 0 {
            out.extend_from_slice(&drain[..n]);
        } else {
            std::thread::yield_now();
        }
    }

    encode_thread.join().unwrap();
    decode_thread.join().unwrap();
    assert_eq!(out.len(), input.len());
}
