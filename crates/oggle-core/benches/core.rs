//! Criterion microbenchmarks for `oggle-core` hot-path components.

#![allow(missing_docs)]

use std::io::{self, Write};

use criterion::{Criterion, Throughput, black_box, criterion_group, criterion_main};
use oggle_core::audio::{Channels, FrameDuration, MAX_OPUS_PACKET, SampleRate};
use oggle_core::chunker::{Chunker, ChunkerConfig};
use oggle_core::codec::{Decoder, Encoder, EncoderConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig};
use oggle_core::metrics::LatencyHistogram;
use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy, crc};
use oggle_core::packet::{PacketHeader, decode_wire_packet, encode_wire_packet};
use oggle_core::resample::Resampler;
use oggle_core::ring::{MAX_SLOT_BYTES, PacketFlags, PacketSlot, spsc_ring};
use oggle_core::vad::{EnergyVad, SpectralVad, Vad, VadMode};

struct NullSink;
impl Write for NullSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        black_box(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn sine_i16(rate: SampleRate, samples: usize) -> Vec<i16> {
    (0..samples)
        .map(|i| {
            ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / f64::from(rate.hz())).sin()
                * 10_000.0) as i16
        })
        .collect()
}

fn bench_ogg(c: &mut Criterion) {
    let mut group = c.benchmark_group("ogg");
    let data = vec![0x5Au8; 4096];
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function("crc_4kb", |b| b.iter(|| crc::checksum(black_box(&data))));

    let pkt = vec![0x33u8; 80];
    let mut mux = Muxer::new(1, PagePolicy::STREAMING);
    let mut page_bytes = Vec::new();
    mux.write_packet(&pkt, 960, false, &mut page_bytes).unwrap();

    group.throughput(Throughput::Elements(1));
    group.bench_function("mux_streaming_pkt", |b| {
        let mut m = Muxer::new(1, PagePolicy::STREAMING);
        let mut sink = NullSink;
        let mut g = 0u64;
        b.iter(|| {
            g += 960;
            m.write_packet(black_box(&pkt), g, false, &mut sink)
                .unwrap();
        });
    });

    group.bench_function("demux_streaming_pkt", |b| {
        let mut d = Demuxer::new(DemuxConfig::default());
        b.iter(|| {
            d.reset();
            d.feed(black_box(&page_bytes));
            let p = d.next_packet().unwrap();
            black_box(p.data.len());
        });
    });
    group.finish();
}

fn bench_codec(c: &mut Criterion) {
    let mut group = c.benchmark_group("codec_20ms");
    for rate in [SampleRate::Hz16000, SampleRate::Hz48000] {
        let samples = FrameDuration::Ms20.samples(rate);
        let pcm = sine_i16(rate, samples);
        let mut enc = Encoder::new(EncoderConfig {
            sample_rate: rate,
            channels: Channels::Mono,
            ..EncoderConfig::default()
        })
        .unwrap();
        let mut pkt = [0u8; MAX_OPUS_PACKET];
        let pkt_len = enc.encode(&pcm, &mut pkt).unwrap();
        let encoded = pkt[..pkt_len].to_vec();

        group.bench_function(format!("encode_{}hz", rate.hz()), |b| {
            b.iter(|| {
                let n = enc.encode(black_box(&pcm), &mut pkt).unwrap();
                black_box(n);
            });
        });

        let mut dec = Decoder::new(rate, Channels::Mono).unwrap();
        let mut out = vec![0i16; dec.max_frame_len()];
        group.bench_function(format!("decode_{}hz", rate.hz()), |b| {
            b.iter(|| {
                let n = dec.decode(Some(black_box(&encoded)), &mut out).unwrap();
                black_box(n);
            });
        });
    }
    group.finish();
}

fn bench_resample(c: &mut Criterion) {
    let mut group = c.benchmark_group("resample_20ms");
    for (from, to) in [(48_000u32, 16_000u32), (16_000, 48_000), (48_000, 8_000)] {
        let in_len = (from / 50) as usize;
        let input: Vec<f32> = (0..in_len).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let mut r = Resampler::new(from, to, 1);
        let mut out = vec![0.0f32; in_len * r.max_out_per_in() + 16];
        group.bench_function(format!("{from}_to_{to}"), |b| {
            b.iter(|| {
                let (_, co) = r.process(black_box(&input), &mut out);
                black_box(co);
            });
        });
    }
    group.finish();
}

fn bench_ring_and_wire(c: &mut Criterion) {
    let mut group = c.benchmark_group("streaming");
    let samples = [123i16; 320];
    let mut out = [0i16; 320];
    let (mut tx, mut rx) = spsc_ring::<i16>(1024);
    group.bench_function("spsc_320_samples", |b| {
        b.iter(|| {
            tx.push_slice(black_box(&samples));
            let n = rx.pop_slice(&mut out);
            black_box(n);
        });
    });

    let payload = [0x42u8; 80];
    let (mut ptx, mut prx) = spsc_ring::<PacketSlot>(16);
    let mut wire = [0u8; MAX_SLOT_BYTES];
    let hdr = PacketHeader {
        seq: 1,
        timestamp_48k: 960,
        flags: PacketFlags::default(),
    };
    group.bench_function("spsc_packet_slot_plus_wire", |b| {
        b.iter(|| {
            ptx.try_push_with(|s| {
                s.seq = hdr.seq;
                s.timestamp_48k = hdr.timestamp_48k;
                s.set_payload(black_box(&payload));
            });
            let len = prx
                .try_pop_with(|s| encode_wire_packet(hdr, s.payload(), &mut wire).unwrap())
                .unwrap();
            let (h, p) = decode_wire_packet(&wire[..len]).unwrap();
            black_box((h.seq, p.len()));
        });
    });
    group.finish();
}

fn bench_pipeline_stages(c: &mut Criterion) {
    let mut group = c.benchmark_group("pipeline_20ms");
    let frame = sine_i16(SampleRate::Hz16000, 320);
    let payload = [0x08u8; 80];

    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut seq = 0u32;
    group.bench_function("jitter_push_pop", |b| {
        b.iter(|| {
            let now = u64::from(seq) * 20_000;
            jb.push(
                seq,
                u64::from(seq) * 960,
                PacketFlags::default(),
                black_box(&payload),
                now,
            );
            let act = jb.pop(now);
            black_box(&act);
            seq = seq.wrapping_add(1);
        });
    });

    let mut evad = EnergyVad::default();
    group.bench_function("vad_energy", |b| {
        b.iter(|| black_box(evad.speech_probability(black_box(&frame))));
    });

    let mut svad = SpectralVad::new(VadMode::LowBitrate);
    group.bench_function("vad_spectral", |b| {
        b.iter(|| black_box(svad.speech_probability(black_box(&frame))));
    });

    let mut chunker = Chunker::new(
        SpectralVad::new(VadMode::LowBitrate),
        ChunkerConfig::default(),
    );
    group.bench_function("chunker_push_frame", |b| {
        b.iter(|| {
            chunker.push_frame(black_box(&frame), |seg| {
                black_box(seg.samples_16k.len());
            });
        });
    });

    let mut hist = LatencyHistogram::new();
    let mut v = 100u64;
    group.bench_function("histogram_record", |b| {
        b.iter(|| {
            v = (v.wrapping_mul(1664525) + 1013904223) & 0xFFFF;
            hist.record_us(black_box(v));
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_ogg,
    bench_codec,
    bench_resample,
    bench_ring_and_wire,
    bench_pipeline_stages
);
criterion_main!(benches);
