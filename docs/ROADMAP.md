# Roadmap

Each milestone ends with: tests green, clippy clean, docs updated, a short entry here.

## M1 — Ogg/Opus file round-trip ✅

- [x] Workspace, CLAUDE.md / AGENTS.md / docs
- [x] Ogg CRC, zero-copy page parser with resync
- [x] Push-based Ogg demuxer (multi-page packets, sequence-gap detection, stream locking, size caps)
- [x] Ogg muxer (lacing, continued packets, page flush policy, header pages)
- [x] OpusHead / OpusTags (RFC 7845)
- [x] libopus Encoder / Decoder wrappers (20 ms frames, PLC entry point, FEC entry point)
- [x] Polyphase resampler for 8/16/48 kHz
- [x] `OggOpusWriter` / `OggOpusReader` with pre-skip, granule positions, end trimming
- [x] `oggle encode` / `oggle decode` CLI (WAV ⇄ Ogg/Opus)
- [x] Tests: unit, round-trip SNR + alignment at 8/16/48 kHz, golden Ogg files,
      cross-check against the independent `ogg` crate, mutation smoke tests,
      no-allocation test, cargo-fuzz targets
- [x] Criterion benches: CRC, mux, demux, encode, decode, resample

## M2 — Streaming encoder/decoder ✅

- [x] Lock-free SPSC ring buffers (`spsc_ring` for samples and fixed-size `PacketSlot`s)
- [x] `StreamEncoder`: arbitrary-size PCM pushes → 20 ms packets with seq + 48 kHz timestamp
- [x] `StreamDecoder`: packet-at-a-time decode into a ring, gap → PLC / in-band FEC
- [x] Live Ogg streaming: muxer page policy of 1 packet/page, demuxer fed in arbitrary chunks
- [x] `oggle-transport` crate: `Transport` trait + `MemoryTransport` + `FileTransport` (length-prefixed packet log)
- [x] 16-byte wire header for UDP/datagram packets (magic, version/flags, seq u32, timestamp 48k)
- [x] Zero-allocation tests, multi-threaded SPSC tests, and streaming benchmarks

## M3 — Jitter buffer ✅

- [x] `VirtualClock`-driven `NetworkSim` (base delay, jitter, Gilbert–Elliott burst loss, reordering, duplication)
- [x] `JitterBuffer`: seq-indexed fixed slot array, reordering, duplicate drop, late drop,
      adaptive target depth (RFC 3550 EWMA + 64-sample p95 window), `PopAction::Expand` and shrink drops
- [x] PLC and in-band FEC recovery when `seq + 1` is buffered
- [x] Metrics: pushed, stored, played, duplicates, late, overflow drops, PLC, FEC, adaptive expands/drops, depth
- [x] Deterministic seeded replay & monotonic-sequence property tests (`tests/jitter_sim.rs`)

## M4 — VAD ✅

- [x] `Vad` trait (`speech_probability(frame_16k) -> f32`) + `VadGate` with hysteresis, onset confirmation, hangover, and fixed pre-roll ring
- [x] `EnergyVad` (adaptive noise floor + ZCR) and `SpectralVad` (WebRTC-style 6-band biquad bandpass detector with 4 modes)
- [x] Labeled synthetic speech/noise precision & recall tests (>95% precision and recall)

## M5 — Chunker ✅

- [x] `Chunker<V>`: pre-roll, hangover endpointing, min-segment blip rejection, max-length forced split at quietest look-back frame (seamless tail carry-over)
- [x] Emits borrowed `Segment { id, start_48k, end_48k, samples_16k, reason }` with zero hot-path allocations
- [x] Deterministic unit tests for endpointing, pre-roll, and quiet-frame splitting

## M6 — CLI, transports, benchmarks ✅

- [x] `oggle record`, `oggle play`, `oggle chunk` (WAVs + JSON manifest), `oggle bench` (sim / memory / loopback UDP / loopback WebSocket)
- [x] `UdpTransport` (non-blocking UDP) and `WsTransport` (synchronous RFC 6455 binary WebSocket)
- [x] `LatencyHistogram` & `PipelineMetrics`: fixed-bucket HDR-style p50/p95/p99 end-to-end latency
- [x] Criterion benches for jitter buffer, VAD, chunker, and latency histogram; all hot-path APIs verified zero-allocation in `tests/no_alloc.rs`

## Later

- `oggle-vad-silero` (Silero VAD via ONNX Runtime implementing `Vad`)
- Optional `cpal` live audio device backend for `record`/`play` behind a Cargo feature
- DRED (Opus 1.5+ deep redundancy), multistream/surround, Opus custom modes
