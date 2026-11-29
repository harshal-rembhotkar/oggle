//! Seeded mutation smoke tests for all parsers (runs on stable `cargo test`).
//!
//! Full coverage-guided fuzzing lives in `fuzz/fuzz_targets/`.

use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy, parse_page};
use oggle_core::opus::{OpusHead, OpusTags, packet_samples_48k};
use oggle_core::packet::decode_wire_packet;
use oggle_core::rng::SimRng;

fn seed_ogg_stream() -> Vec<u8> {
    let mut m = Muxer::new(7, PagePolicy::STREAMING);
    let mut out = Vec::new();
    let head = OpusHead::new(1, 312, 16_000).to_bytes();
    let tags = OpusTags {
        vendor: "oggle".into(),
        comments: vec!["A=B".into()],
    }
    .to_bytes();
    m.write_header_packet(&head, &mut out).unwrap();
    m.write_header_packet(&tags, &mut out).unwrap();
    for i in 1..=6u64 {
        m.write_packet(&[0x08, 0x01, 0x02, i as u8], i * 960, i == 6, &mut out)
            .unwrap();
    }
    out
}

fn hammer_demuxer(data: &[u8], chunk_size: usize) {
    let mut d = Demuxer::new(DemuxConfig {
        max_packet_size: 8192,
        serial: None,
    });
    let mut off = 0;
    let mut iters = 0usize;
    while off < data.len() {
        let end = (off + chunk_size.max(1)).min(data.len());
        let n = d.feed(&data[off..end]);
        off += n;
        while let Some(p) = d.next_packet() {
            let _ = OpusHead::parse(p.data);
            let _ = OpusTags::parse(p.data);
            let _ = packet_samples_48k(p.data);
        }
        iters += 1;
        assert!(iters < data.len() + 64, "demuxer failed to make progress");
    }
    d.finish_input();
    while d.next_packet().is_some() {}
}

#[test]
fn random_bytes_never_panic_parsers() {
    let mut rng = SimRng::new(0x5EED_0001);
    let mut buf = vec![0u8; 4096];
    for case in 0..400 {
        let len = rng.range(0, 512) as usize;
        rng.fill_bytes(&mut buf[..len]);
        let slice = &buf[..len];
        let _ = parse_page(slice);
        let _ = OpusHead::parse(slice);
        let _ = OpusTags::parse(slice);
        let _ = packet_samples_48k(slice);
        let _ = decode_wire_packet(slice);
        let chunk = rng.range(1, 64) as usize;
        hammer_demuxer(slice, chunk);
        if case % 50 == 0 && len >= 4 {
            // Force an OggS prefix to hit deeper header/CRC paths.
            buf[..4].copy_from_slice(b"OggS");
            let _ = parse_page(&buf[..len]);
            hammer_demuxer(&buf[..len], 7);
        }
    }
}

#[test]
fn mutated_valid_stream_never_panics() {
    let base = seed_ogg_stream();
    let mut rng = SimRng::new(0x5EED_0002);
    for _ in 0..300 {
        let mut mutated = base.clone();
        let flips = rng.range(1, 16) as usize;
        for _ in 0..flips {
            let idx = rng.range(0, mutated.len() as u64) as usize;
            mutated[idx] ^= 1u8 << rng.range(0, 8);
        }
        if rng.chance(0.4) {
            let trunc = rng.range(0, mutated.len() as u64) as usize;
            mutated.truncate(trunc);
        }
        let chunk = rng.range(1, 128) as usize;
        hammer_demuxer(&mutated, chunk);
    }
}
