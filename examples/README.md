# `oggle` Examples

All examples run directly from the repository root with Cargo:

```bash
cargo run --example file_roundtrip
cargo run --example jitter_sim
cargo run --example stt_chunker
cargo run --example udp_loopback
cargo run --example ws_loopback
```

If `cmake` is not on your `PATH`, pass `CMAKE=/path/to/cmake` (needed to build bundled libopus).

| Example | Demonstrates |
|---|---|
| `file_roundtrip` | Synthesizing 48 kHz audio, resampling to 16 kHz, writing & reading an RFC 7845 Ogg/Opus stream (`pre_skip`, end-granule trimming, SNR check) |
| `jitter_sim` | Deterministic `VirtualClock` + `NetworkSim` (choppy mobile profile) → `JitterBuffer` (reordering, adaptive expand, PLC/FEC) → `Decoder` + p50/p95/p99 `LatencyHistogram` |
| `stt_chunker` | Continuous 16 kHz stream with pauses and a long utterance → `SpectralVad` + `Chunker` (pre-roll, hangover endpointing, quiet-frame max-length split) |
| `udp_loopback` | Two-thread real-time pipeline over loopback `UdpTransport` + 16-byte wire framing (`StreamEncoder` → UDP → `StreamDecoder`) |
| `ws_loopback` | Loopback RFC 6455 binary `WsTransport` (server + client threads) streaming Opus frames with end-to-end latency measurement |
