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

## M2 — Streaming encoder/decoder ✅ (current)

- [x] Lock-free SPSC ring buffers (`spsc_ring` for samples and fixed-size `PacketSlot`s)
- [x] `StreamEncoder`: arbitrary-size PCM pushes → 20 ms packets with seq + 48 kHz timestamp
- [x] `StreamDecoder`: packet-at-a-time decode into a ring, gap → PLC / in-band FEC
- [x] Live Ogg streaming: muxer page policy of 1 packet/page, demuxer fed in arbitrary chunks
- [x] `oggle-transport` crate: `Transport` trait + `MemoryTransport` + `FileTransport` (length-prefixed packet log)
- [x] 16-byte wire header for UDP/datagram packets (magic, version/flags, seq u32, timestamp 48k)
- [x] Zero-allocation tests, multi-threaded SPSC tests, and streaming benchmarks

## M3 — Jitter buffer

- `VirtualClock` driven tests; `NetworkSim` (seeded delay distribution, burst loss via
  Gilbert–Elliott, reordering, duplication)
- Jitter buffer: seq-indexed fixed slot array, reordering, duplicate drop, late drop,
  adaptive target depth (inter-arrival jitter estimate, RFC 3550 style + percentile window),
  time-stretch-free adaptation by inserting/dropping during silence/PLC
- PLC (libopus) and in-band FEC recovery when the next packet is present
- Metrics: loss, late, duplicates, concealed frames, buffer depth
- Scenario tests replayed from seeds; property tests (no reordering leaks, monotonic output)

## M4 — VAD

- `Vad` trait: `process(frame_16k) -> f32 probability` + decision with hangover and pre-roll
- `EnergyVad` (adaptive noise floor), `WebRtcVad` (port or binding)
- `oggle-vad-silero` crate behind a feature: ONNX Runtime, preallocated tensors
- Labeled test clips; frame-level precision/recall thresholds

## M5 — Chunker

- Pre-roll ring, hangover, endpointing (trailing silence ms), min/max segment length,
  forced split at max length on the quietest frame in a look-back window
- Emits `Segment { start_48k, end_48k, samples_16k, reason }` into a preallocated pool
- Deterministic tests with synthetic speech/silence patterns

## M6 — CLI, transports, benchmarks

- `oggle record` / `oggle play` (cpal), `oggle chunk` (file → segments as WAV/JSON),
  `oggle bench` (end-to-end over sim / loopback UDP / WebSocket)
- UDP and WebSocket transports
- Latency metrics: capture timestamp → playout timestamp, p50/p99 histograms
- Criterion benches for jitter buffer, VAD, chunker; CI perf regression gate

## Later

- Silero VAD, DRED (Opus 1.5+ deep redundancy), stereo/multistream, Opus custom modes
