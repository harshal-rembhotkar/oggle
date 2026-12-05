# oggle

[![CI](https://github.com/harshal-rembhotkar/oggle/actions/workflows/ci.yml/badge.svg)](https://github.com/harshal-rembhotkar/oggle/actions/workflows/ci.yml)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-orange.svg)](https://www.rust-lang.org)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Real-time Ogg/Opus voice streaming pipeline in Rust: RFC 3533/7845 container framing, bundled `libopus` encode/decode with PLC and in-band FEC, polyphase resampling, lock-free SPSC rings, adaptive jitter buffering, trait-based VAD, STT utterance chunking, pluggable transports, and HDR-style latency histograms.

## Design Properties

- **Zero-allocation hot path:** Per-frame encode/decode, resampling, Ogg mux/demux, wire framing, jitter buffering, VAD, chunking, and latency recording preallocate at construction and perform zero heap allocations or locks in steady state (enforced by a counting-allocator integration test).
- **Pure, deterministic core:** `oggle-core` never touches wall clocks, threads, or sockets. Time is injected via `now_us: u64` / `Clock` and randomness via seeded SplitMix64 (`SimRng`), making every network simulation replayable bit-for-bit from a single `u64` seed.
- **Panic-free parsing:** All Ogg, `OpusHead`/`OpusTags`, TOC, wire header, and transport framing parsers return typed errors or resynchronize on malformed input.
- **Confined `unsafe`:** `unsafe` is restricted to the `libopus` FFI wrapper (`oggle-core::codec::opus`) and the lock-free SPSC ring (`oggle-core::ring`).

## Workspace Crates

| Crate / Dir | Role |
|---|---|
| `crates/oggle-core` | Pure, deterministic core: Ogg mux/demux, `OpusHead`/`OpusTags`, `libopus` codec, Kaiser-sinc polyphase resampler, `OggOpusWriter`/`OggOpusReader`, SPSC rings, 16-byte wire packets, `StreamEncoder`/`StreamDecoder`, adaptive `JitterBuffer`, `NetworkSim`, `EnergyVad`/`SpectralVad`/`VadGate`, STT `Chunker`, and `LatencyHistogram` |
| `crates/oggle-transport` | Synchronous slice-based `Transport` trait with `MemoryTransport` (SPSC rings), `FileTransport` (timestamped `"OGPL"` packet logs), non-blocking `UdpTransport`, and zero-dependency RFC 6455 binary `WsTransport` |
| `crates/oggle-cli` | `oggle` binary: `encode`, `decode`, `record`, `play`, `chunk`, and `bench` |
| `examples/` | Standalone runnable examples (`file_roundtrip`, `jitter_sim`, `stt_chunker`, `udp_loopback`, `ws_loopback`) |
| `fuzz/` | `cargo-fuzz` targets (`demux`, `opus_head`) excluded from the main workspace |

## Prerequisites

- Rust **1.85+** (Edition 2024)
- CMake ≥ 3.16 and a C compiler (for building bundled `libopus` via `opusic-sys`; set `CMAKE=/path/to/cmake` if not on `PATH`)

## Quick Start

### Encode & Decode an Ogg/Opus Stream

```rust
use std::io::Cursor;
use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::EncoderConfig;
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pcm: Vec<i16> = (0..16_000)
        .map(|i| ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / 16_000.0).sin() * 8_000.0) as i16)
        .collect();

    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            bitrate_bps: Some(24_000),
            ..EncoderConfig::default()
        },
        ..WriterConfig::default()
    };

    let mut writer = OggOpusWriter::new(Vec::new(), cfg)?;
    writer.write_i16(&pcm)?;
    let ogg_bytes = writer.finish()?;

    let mut reader = OggOpusReader::new(Cursor::new(&ogg_bytes), SampleRate::Hz16000)?;
    let decoded = reader.read_all_i16()?;
    assert_eq!(decoded.len(), pcm.len());
    Ok(())
}
```

### Real-Time Jitter Buffering with FEC & PLC

```rust
use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::{Decoder, EncoderConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig, PopAction};
use oggle_core::ring::PacketFlags;
use oggle_core::stream::StreamEncoder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut enc = StreamEncoder::new(EncoderConfig {
        inband_fec: true,
        packet_loss_perc: 10,
        ..EncoderConfig::default()
    })?;
    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
    let mut pcm_out = vec![0i16; dec.max_frame_len()];

    let frame = [0i16; 320]; // 20 ms @ 16 kHz mono
    for tick in 0..10u64 {
        let now_us = tick * 20_000;
        enc.push_pcm(&frame, |pkt| {
            jb.push(pkt.header.seq, pkt.header.timestamp_48k, pkt.header.flags, pkt.data, now_us);
        })?;
        match jb.pop(now_us) {
            PopAction::Packet { data, .. } => { dec.decode(Some(data), &mut pcm_out)?; }
            PopAction::Fec { next_data, .. } => { dec.decode_fec(next_data, &mut pcm_out[..320])?; }
            PopAction::Plc { .. } | PopAction::Expand => { dec.decode(None, &mut pcm_out[..320])?; }
            PopAction::Buffering => {}
        }
    }
    Ok(())
}
```

### Segment 16 kHz Speech for STT

```rust
use oggle_core::chunker::{Chunker, ChunkerConfig, Segment};
use oggle_core::vad::{SpectralVad, VadMode};

let mut chunker = Chunker::new(SpectralVad::new(VadMode::LowBitrate), ChunkerConfig::default());
let mut on_segment = |seg: Segment<'_>| {
    println!("seg #{}: {} ms ({:?})", seg.id, seg.duration_ms(), seg.reason);
};
chunker.push_frame(&[0i16; 320], &mut on_segment);
chunker.flush(&mut on_segment);
```

### CLI & Examples

```bash
# Run standalone examples
cargo run --example file_roundtrip
cargo run --example jitter_sim
cargo run --example stt_chunker
cargo run --example udp_loopback
cargo run --example ws_loopback

# CLI subcommands
cargo run -p oggle-cli -- encode input.wav output.opus --rate 16000 --bitrate 24000
cargo run -p oggle-cli -- decode output.opus decoded.wav --rate 16000
cargo run -p oggle-cli -- record out.opus --rate 16000 --tone-hz 440 --duration-ms 1000
cargo run -p oggle-cli -- play out.opus --rate 16000 --out-wav played.wav
cargo run -p oggle-cli -- chunk speech.opus --out-dir ./segments --vad spectral
cargo run -p oggle-cli -- bench --transport sim --profile mobile --frames 500 --seed 42
```

## Fuzzing

Fuzz targets live under `fuzz/` and exercise untrusted bytes against the Ogg demuxer, `OpusHead`/`OpusTags`, and TOC parsers:

```bash
# Requires nightly + cargo-fuzz (`cargo install cargo-fuzz`)
cargo +nightly fuzz run demux
cargo +nightly fuzz run opus_head

# Stable deterministic mutation smoke test (runs in regular CI)
cargo test -p oggle-core --test fuzz_smoke
```

## Development & Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Targeted suites
cargo test -p oggle-core --test no_alloc     # zero-allocation hot-path check
cargo test -p oggle-core --test golden       # container & codec golden fixtures
cargo test -p oggle-core --test ogg_oracle   # cross-validation against the `ogg` crate
cargo bench -p oggle-core                    # Criterion microbenchmarks
```

To intentionally regenerate golden fixtures after an intentional container/fixture change:

```bash
UPDATE_GOLDEN=1 cargo test -p oggle-core --test golden
```

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
