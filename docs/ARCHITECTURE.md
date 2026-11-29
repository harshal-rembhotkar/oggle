# Architecture

> Status: milestones 1 through 6 implemented (full Ogg/Opus codec, resampling, SPSC
> streaming, adaptive jitter buffer + seeded network sim, trait-based VAD, STT chunker,
> latency histograms, memory/file/UDP/WebSocket transports, and CLI). Sections marked
> *(later)* describe optional follow-on extensions.

## Goals

1. Low-latency voice transport: 20 ms Opus frames, Ogg framing, 8/16/48 kHz.
2. Robust receive side: adaptive jitter buffer, reordering, PLC, duplicate/late handling.
3. STT front-end: VAD (hangover + pre-roll) and a chunker that emits speech segments.
4. Real-time safe: no allocation, locks, or blocking on the audio path.
5. Deterministic core: every network scenario replays bit-exactly from a seed.

## Crate layout

```
oggle/
├── crates/
│   ├── oggle-core/        pure, deterministic library (no threads, no wall clock, no sockets)
│   │   └── src/
│   │       ├── audio.rs       SampleRate, Channels, FrameDuration, frame/sample math
│   │       ├── clock.rs       Clock trait + VirtualClock (µs ticks)
│   │       ├── rng.rs         SimRng (SplitMix64) for seeded scenarios
│   │       ├── ogg/           crc, page parser/writer, Muxer, Demuxer
│   │       ├── opus/          OpusHead / OpusTags (RFC 7845), TOC helpers
│   │       ├── codec/         Encoder / Decoder over libopus (only `unsafe` in the repo)
│   │       ├── resample.rs    rational polyphase windowed-sinc resampler
│   │       ├── file.rs        OggOpusWriter / OggOpusReader (granule, pre-skip, end trim)
│   │       ├── ring.rs        lock-free SPSC ring buffers for samples and PacketSlots
│   │       ├── packet.rs      16-byte wire header for raw Opus datagrams
│   │       ├── stream.rs      StreamEncoder / StreamDecoder (frame-at-a-time + gap PLC/FEC)
│   │       ├── jitter.rs      adaptive jitter buffer (reorder, dedup, late drop, FEC/PLC/Expand)
│   │       ├── sim.rs         seeded network simulator (delay, jitter, Gilbert–Elliott loss, reorder, dup)
│   │       ├── vad/           Vad trait, VadGate (hangover + pre-roll), EnergyVad, SpectralVad
│   │       ├── chunker.rs     STT speech segmenter (endpointing, quiet-frame max-length splits)
│   │       └── metrics.rs     fixed-bucket HDR-style latency histograms (p50/p95/p99)
│   ├── oggle-transport/   Transport trait; MemoryTransport, FileTransport, UdpTransport, WsTransport
│   ├── oggle-vad-silero/  (later) Silero VAD via ONNX Runtime, implements core's Vad trait
│   └── oggle-cli/         `oggle` binary: encode, decode, record, play, chunk, bench
├── fuzz/                  cargo-fuzz targets (excluded from the workspace)
└── docs/
```

`oggle-core` depends only on `opusic-sys` (libopus) and `thiserror`. Everything that
touches the OS — audio devices, sockets, threads, wall-clock time — lives in
`oggle-transport` or `oggle-cli`.

## Data flow

```mermaid
flowchart LR
    subgraph Sender
        MIC["Mic / WAV"] --> RS1["Resampler to 8/16/48k"]
        RS1 --> FR["20 ms framer"]
        FR --> ENC["Opus Encoder"]
        ENC --> MUX["Ogg Muxer"]
    end
    MUX --> TX["Transport (file, mem, UDP, WS)"]
    TX --> DEMUX
    subgraph Receiver
        DEMUX["Ogg Demuxer"] --> JB["Jitter Buffer (reorder, dedup, late drop)"]
        JB --> DEC["Opus Decoder + PLC/FEC"]
        DEC --> RS2["Resampler to 16k"]
        RS2 --> VAD["VAD (hangover, pre-roll)"]
        VAD --> CH["Chunker (endpointing, max len)"]
        CH --> STT["STT segments"]
        DEC --> SPK["Speaker / WAV"]
    end
```

Over UDP the Ogg layer is optional: packets travel as raw Opus with a small header
(sequence number, timestamp in 48 kHz samples). Ogg is used for files and for
WebSocket streams where a self-describing container is useful.

## Milestone 1 components (implemented)

### Ogg (`ogg/`)

- **CRC** (`crc.rs`): CRC-32, poly `0x04C11DB7`, init 0, no reflection, no final XOR;
  table built in a `const fn`.
- **Page** (`page.rs`): `parse_page(&[u8]) -> PageParse` is zero-copy and never panics.
  It returns `Page` (header + segment table + body slices), `NeedMore(n)`, or
  `Skip(n)` (bad capture pattern/version/CRC → resync by scanning for `OggS`).
- **Demuxer** (`demux.rs`): push-based. `feed(&[u8]) -> usize` copies into a fixed
  buffer (2 × max page size) and returns how much it accepted (back-pressure);
  `next_packet() -> Result<Option<Packet<'_>>>` yields packets. A packet that fits inside
  one page is returned as a slice of the page buffer (zero copy); packets spanning pages
  are assembled into a preallocated buffer capped by `max_packet_size`. It locks onto
  the first BOS serial (other logical streams are skipped), detects page-sequence gaps,
  drops the partial packet they break, and reports them in `DemuxStats`.
- **Muxer** (`mux.rs`): `write_packet(data, granule_48k, end_of_stream, &mut impl Write)`.
  Packets are laced into a page buffered in fixed arrays; packets larger than a page are
  continued across pages. Pages flush when full, when `PagePolicy` says so
  (`max_packets` / `max_duration_48k`, giving a latency bound for streaming), on
  `flush()`, and always after header packets (RFC 7845 §3 requires OpusHead and OpusTags
  each to start/end their own page).

### Opus (`opus/`, `codec/`)

- `OpusHead`/`OpusTags` parse/serialize (RFC 7845 §5). Channel-mapping family 0
  (mono/stereo) is supported; others are parsed but rejected by the decoder.
- `codec::Encoder` / `codec::Decoder` wrap libopus. They encode/decode exactly one
  frame into caller-provided buffers. `Decoder::decode(None, ..)` runs PLC;
  `decode_fec` decodes the in-band FEC of the next packet. Construction allocates
  (libopus state); per-frame calls do not.

### Resampler (`resample.rs`)

Rational polyphase windowed-sinc (Kaiser window) for any pair of 8/16/48 kHz
(and in general any `L/M`). Filter taps and history are allocated at construction;
`process(input, output) -> (consumed, produced)` is allocation-free and deterministic.
Opus itself can encode/decode natively at 8/16/48 kHz, so the resampler is only used
when the capture/playback/STT rate differs from the codec rate.

### File round-trip (`file.rs`)

- `OggOpusWriter<W: Write>`: accepts arbitrary-length interleaved PCM, frames it into
  20 ms frames (internal fixed frame buffer), encodes, and muxes. It writes OpusHead
  with `pre_skip = encoder lookahead` (in 48 kHz units), OpusTags, then audio pages.
  Granule = `pre_skip + samples_so_far_48k`. `finish()` pads the last frame with silence
  and sets the final granule to `pre_skip + total_input_48k`, so decoders trim the padding.
- `OggOpusReader<R: Read>`: demuxes, validates headers, decodes at the requested output
  rate, drops `pre_skip` samples, applies end trimming from the final granule, applies
  OpusHead output gain, and exposes PLC for missing pages (sequence gaps).

Granule positions are always in 48 kHz units regardless of encoder/decoder rate.

## Real-time model (implemented in M2)

```
audio callback thread ──► SPSC sample ring ──► StreamEncoder ──► SPSC PacketSlot / Transport
transport rx thread   ──► SPSC PacketSlot  ──► (M3: jitter buf) ──► StreamDecoder ──► SPSC ring ──► audio callback
```

- `ring::spsc_ring<T>` is fixed-capacity (power of two), lock-free, cache-line padded,
  and supports in-place `try_push_with` / `try_pop_with` for `PacketSlot`s (~4 KiB) as
  well as `push_slice` / `pop_slice` for `i16`/`f32` samples.
- `packet.rs` provides a 16-byte wire header (`"OG"`, version/flags, `seq: u32`,
  `timestamp_48k: u64`) for datagram transports.
- `stream.rs` provides `StreamEncoder` (arbitrary PCM chunks → 20 ms packets) and
  `StreamDecoder` (in-order decode, late/dup drop, bounded PLC + in-band FEC on gaps).
- `oggle-transport` defines `Transport` (`send`/`recv` into caller slices) with
  `MemoryTransport` (bidirectional SPSC pair) and `FileTransport` (length-prefixed
  timestamped packet log).

## Determinism (M3–M6)

`oggle-core` never reads the wall clock. Components that need time take `now_us: u64`
arguments or a `&dyn Clock`. Tests use `VirtualClock` and `SimRng::new(seed)`;
`sim::NetworkSim` applies delay/jitter/Gilbert–Elliott burst loss/reorder/duplication to
packets on the virtual timeline, so a failing seed replays bit-exactly.

### Jitter buffer (`jitter.rs`)

Seq-indexed power-of-two slot array (fixed memory, zero hot-path allocs). Tracks RFC 3550
EWMA jitter and a 64-sample sliding window (p95) to adapt `target_depth_frames`:
- Reorders out-of-order arrivals, drops duplicates and late packets.
- Expands delay transparently on underruns via `PopAction::Expand` (holds `playout_seq`
  while inserting a concealed frame) and shrinks excess backlog via `adaptive_drops`.
- Recovers single-frame losses via `PopAction::Fec` when `seq + 1` is buffered and carries
  a SILK/Hybrid TOC, falling back to `PopAction::Plc`.

### VAD (`vad/`) and Chunker (`chunker.rs`)

- `Vad` trait (`speech_probability(&mut self, frame_16k) -> f32`) implemented by
  `EnergyVad` (adaptive noise-floor RMS + ZCR) and `SpectralVad` (WebRTC-style 6-band
  RBJ biquad bandpass filterbank spanning 80–4000 Hz with 4 aggressiveness modes).
- `VadGate<V>` adds onset confirmation, hysteresis, hangover, and a preallocated pre-roll
  circular buffer.
- `Chunker<V>` segments 16 kHz mono audio into `Segment<'_>` slices with pre-roll,
  trailing-silence endpointing, minimum-length blip filtering, and max-length forced splits
  that pick the quietest frame (minimum RMS) in a look-back window and preserve the post-cut
  tail seamlessly.

### Metrics (`metrics.rs`) and Transports (`oggle-transport`)

- `LatencyHistogram`: 1536 fixed buckets (24 log2 octaves × 64 linear sub-buckets), O(1)
  allocation-free `record_us`, ≤ 1.6% error across 0 µs .. 16.7 s for p50/p95/p99.
- `oggle-transport`: `MemoryTransport` (SPSC rings), `FileTransport` (timestamped length-prefixed
  packet log), `UdpTransport` (non-blocking connected UDP), and `WsTransport` (zero-dependency
  RFC 6455 binary WebSocket over TCP).

## Error handling

Library errors are typed (`OggError`, `OpusHeadError`, `CodecError`, `FileError`).
Malformed input never panics; the demuxer resynchronizes and counts what it skipped.
