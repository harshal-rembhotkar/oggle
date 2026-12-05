# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-05

### Added

- **`oggle-core`**:
  - RFC 3533 Ogg CRC-32, zero-copy resynchronizing page parser, push-based `Demuxer` with back-pressure and size caps, and `Muxer` with configurable `PagePolicy` (`FILE` / `STREAMING`).
  - RFC 7845 `OpusHead` / `OpusTags` parsing & serialization and RFC 6716 TOC duration / LBRR FEC inspection.
  - Safe, per-frame allocation-free `Encoder` and `Decoder` wrappers over bundled `libopus` (`opusic-sys`) with PLC and in-band FEC support.
  - Zero-phase-offset rational polyphase Kaiser-windowed sinc `Resampler` (`new` and fallible `try_new`).
  - High-level `OggOpusWriter` and `OggOpusReader` with `pre_skip`, granule resync, end-of-stream trimming, output gain, and PLC across page gaps.
  - Lock-free, cache-line-padded SPSC ring buffer (`spsc_ring`) with in-place `PacketSlot` closures.
  - Compact 16-byte big-endian `"OG"` wire packet framing (`encode_wire_packet` / `decode_wire_packet`) and `StreamEncoder` / `StreamDecoder`.
  - Adaptive `JitterBuffer` (RFC 3550 EWMA + 64-sample p95 depth estimation, reordering, deduplication, late rejection, `PopAction::Expand` / shrink, FEC/PLC) and seeded `NetworkSim` (delay, jitter, Gilbert–Elliott burst loss, reorder, duplication).
  - Trait-based `Vad`, `VadGate` (onset confirmation, hysteresis, hangover, pre-roll ring, `is_speech`), `EnergyVad`, 6-band RBJ biquad `SpectralVad`, and STT `Chunker` (quietest-frame look-back max-length splitting, `in_speech`).
  - Fixed-bucket HDR-style `LatencyHistogram` (O(1) zero-alloc recording, p50/p95/p99) and `PipelineMetrics`.
  - Counting-allocator zero-allocation hot-path tests, golden fixtures, `ogg` crate oracle tests, Criterion benchmarks, and `cargo-fuzz` targets (`demux`, `opus_head`).
- **`oggle-transport`**:
  - Non-allocating slice-based `Transport` trait.
  - `MemoryTransport` (lock-free SPSC bidirectional pair), `FilePacketWriter`/`FilePacketReader`/`FileTransport` (`"OGPL"` timestamped logs), non-blocking `UdpTransport`, and zero-dependency RFC 6455 binary `WsTransport` (client & server).
- **`oggle-cli`**:
  - `oggle` binary with `encode`, `decode`, `record`, `play`, `chunk`, and `bench` subcommands.
- **Examples & CI**:
  - Runnable examples (`file_roundtrip`, `jitter_sim`, `stt_chunker`, `udp_loopback`, `ws_loopback`) and GitHub Actions CI workflow.
