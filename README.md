# oggle

A real-time voice streaming pipeline in Rust: RFC 7845 Ogg/Opus codec, polyphase resampling, lock-free SPSC streaming, adaptive jitter buffering with PLC/FEC, trait-based VAD, an STT speech chunker, pluggable transports, CLI tooling, and latency metrics.

## Use Cases

- **Real-Time Voice AI & STT Front-Ends**: Stream 20 ms Opus audio over WebSocket/UDP, decode with PLC/FEC, run VAD (`SpectralVad`/`EnergyVad`, or plug in Silero ONNX via `Vad`), and emit cleanly endpointed 16 kHz speech segments with pre-roll and quiet-frame max-length splitting ready for Whisper, Deepgram, or custom ASR engines.
- **Low-Latency VoIP / Walkie-Talkie / Game Voice**: Encode/decode 8/16/48 kHz voice with zero hot-path heap allocations or locks (`spsc_ring`), absorbing mobile/Wi-Fi jitter, reordering, duplication, and burst packet loss via the adaptive `JitterBuffer`.
- **Telephony & Audio Gateway Transcoding**: Resample between 8 kHz telephony, 16 kHz wideband STT, 44.1 kHz, and 48 kHz fullband Opus with zero phase offset, or convert between WAV and RFC 7845 Ogg/Opus files/streams (`OggOpusWriter`/`OggOpusReader` and `oggle encode`/`decode`).
- **Offline / Batch Audio Segmentation**: Split long `.opus`/`.ogg`/`.wav` recordings into utterance-level WAV clips plus a JSON timestamp manifest using `oggle chunk`.
- **Deterministic Network QA & Regression Testing**: Replay exact delay, jitter, Gilbert–Elliott burst loss, reorder, and duplication scenarios from a single `u64` seed using `VirtualClock` + `NetworkSim` (or capture/replay packet logs via `FileTransport`) and track p50/p95/p99 latency regressions.
- **Embedded / Edge Voice Pipelines**: Preallocated, lock-free audio path with minimal dependencies (`oggle-core` depends only on `opusic-sys` and `thiserror`) suitable for resource-constrained Linux edge devices and audio callbacks.

## Features

- **Codec & Container (`oggle-core`)**
  - Libopus bindings (`opusic-sys`, bundled libopus 1.6) with 20 ms frames, PLC, and in-band FEC.
  - Pure-Rust, push-based Ogg muxer/demuxer with zero-copy page parsing, resynchronization, sequence-gap detection, and RFC 7845 `OpusHead`/`OpusTags`, `pre_skip`, and end-granule trimming.
  - Rational polyphase Kaiser-windowed sinc resampler (8 / 12 / 16 / 24 / 48 kHz and 44.1 kHz input) with zero phase offset.
- **Real-Time Streaming**
  - Cache-line-padded lock-free SPSC ring buffers (`spsc_ring`) for samples and in-place fixed-size `PacketSlot`s.
  - Compact 16-byte wire framing (`"OG"`, version/flags, `seq: u32`, `timestamp_48k: u64`).
  - `StreamEncoder` and `StreamDecoder` with bounded PLC burst and in-band FEC recovery.
- **Adaptive Jitter Buffer & Network Simulator**
  - Fixed-memory sequence-indexed `JitterBuffer`: reordering, duplicate & late rejection, RFC 3550 EWMA + 64-sample p95 adaptive target depth, `PopAction::Expand` / shrink drops, and FEC/PLC signaling.
  - Pure, deterministic `VirtualClock` + `SimRng` (SplitMix64) `NetworkSim` supporting base delay, jitter, Gilbert–Elliott burst loss, reordering, and duplication — any scenario replays bit-exactly from a `u64` seed.
- **VAD & STT Chunker**
  - `Vad` trait + `VadGate` (onset confirmation, hysteresis, hangover, and fixed pre-roll ring).
  - `EnergyVad` (adaptive noise-floor RMS + ZCR) and WebRTC-style 6-band RBJ biquad `SpectralVad` (4 `VadMode` levels), ready for future ONNX/Silero backends implementing `Vad`.
  - `Chunker`: continuous 16 kHz mono stream → borrowed `Segment<'_>` slices with pre-roll, endpointing, short-blip filtering, and forced max-length splits at the quietest frame in a look-back window.
- **Transports (`oggle-transport`)**
  - Non-allocating `Transport` trait with `MemoryTransport` (SPSC pair), `FileTransport` (timestamped length-prefixed packet log), `UdpTransport` (non-blocking UDP), and zero-dependency RFC 6455 binary `WsTransport`.
- **Observability & CLI (`oggle-cli`)**
  - Fixed-bucket HDR-style `LatencyHistogram` (O(1), allocation-free `record_us`, p50/p95/p99/max).
  - `oggle` CLI: `encode`, `decode`, `record`, `play`, `chunk`, and `bench`.

## Real-Time Guarantees

Per-frame and per-packet hot paths (`encode`, `decode`, `resample`, Ogg `Muxer`/`Demuxer`, SPSC rings, wire framing, `JitterBuffer`, `Vad`/`VadGate`, `Chunker`, `LatencyHistogram`) perform **zero heap allocations and zero locks** after construction. This is continuously enforced by a counting global-allocator test suite in [crates/oggle-core/tests/no_alloc.rs](crates/oggle-core/tests/no_alloc.rs).

## Pipeline Overview

```
Mic / WAV ─► Resampler ─► 20 ms Framer ─► Opus Encoder ─► Ogg Muxer / Wire Framing
                                                                  │
                                                Transport (Memory / File / UDP / WebSocket)
                                                                  │
STT Segments ◄─ Chunker ◄─ VAD (hangover, pre-roll) ◄─ Resampler ◄─ Opus Decoder (+PLC/FEC) ◄─ Jitter Buffer
```

## Workspace Layout

```
oggle/
├── crates/
│   ├── oggle-core/        Pure, deterministic core (Ogg, Opus, resample, rings, stream, jitter, sim, VAD, chunker, metrics)
│   ├── oggle-transport/   Transport trait + Memory, File log, UDP, and RFC 6455 WebSocket implementations
│   └── oggle-cli/         `oggle` CLI binary
├── examples/              Standalone runnable examples (`oggle-examples`)
├── fuzz/                  `cargo-fuzz` targets for the Ogg demuxer and Opus header parsers
└── docs/                  Architecture, roadmap, and ADR decision log
```

## Prerequisites

- Rust 1.85+ (Rust 2024 edition)
- CMake ≥ 3.16 and a C compiler (to build bundled `libopus` via `opusic-sys`)

If `cmake` is not on your `PATH`, pass `CMAKE=/path/to/cmake` to Cargo commands.

## Build, Test & Benchmark

```bash
# Build workspace
cargo build --workspace

# Run all unit, integration, golden, oracle, jitter-sim, fuzz-smoke, and no-alloc tests
cargo test --workspace

# Golden Ogg/Opus tests only
cargo test -p oggle-core --test golden

# Lint and format check
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check

# Criterion microbenchmarks (HTML reports in target/criterion/)
cargo bench -p oggle-core

# Coverage-guided fuzzing (requires nightly + cargo-fuzz)
cargo +nightly fuzz run demux
cargo +nightly fuzz run opus_head
```

## CLI Usage

```bash
# WAV <-> Ogg/Opus conversion (auto-resamples when needed)
cargo run -p oggle-cli -- encode input.wav output.opus --rate 16000 --bitrate 24000
cargo run -p oggle-cli -- decode output.opus decoded.wav --rate 16000

# Record raw s16le PCM from stdin (or a synthetic test tone) into Ogg/Opus
cargo run -p oggle-cli -- record out.opus --rate 16000 --tone-hz 440 --duration-ms 1000

# Decode to raw s16le PCM on stdout (pipeable to aplay/paplay) or to a WAV file
cargo run -p oggle-cli -- play out.opus --rate 16000 --out-wav played.wav

# Segment speech for STT (writes seg_XXXX.wav files + JSON manifest on stdout)
cargo run -p oggle-cli -- chunk speech.opus --out-dir ./segments --vad spectral --max-ms 15000

# End-to-end streaming benchmark with p50/p95/p99 latency reporting
cargo run -p oggle-cli -- bench --transport sim --profile mobile --frames 500 --seed 42
cargo run -p oggle-cli -- bench --transport udp --frames 500
cargo run -p oggle-cli -- bench --transport ws --frames 500
```

## Examples

Run any example directly from the repository root (see [examples/README.md](examples/README.md)):

```bash
cargo run --example file_roundtrip
cargo run --example jitter_sim
cargo run --example stt_chunker
cargo run --example udp_loopback
cargo run --example ws_loopback
```

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — module boundaries, data flow, and real-time threading model
- [docs/ROADMAP.md](docs/ROADMAP.md) — milestone status and planned extensions (Silero ONNX VAD, optional `cpal` device backend, DRED)
- [docs/DECISIONS.md](docs/DECISIONS.md) — architecture decision records (ADR-001 through ADR-015)
- [CLAUDE.md](CLAUDE.md) / [AGENTS.md](AGENTS.md) — coding conventions and hot-path rules

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
