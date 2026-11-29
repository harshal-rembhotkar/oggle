# Design decisions (ADR log)

Format: context → decision → consequences. Append new entries; supersede rather than edit.

## ADR-001: libopus via `opusic-sys` (bundled, CMake)

**Context.** We need a production Opus codec. Options considered:
`opus`/`audiopus_sys` (system lib or CMake), `opusic-sys` (bundled libopus 1.6, CMake,
prebuilt bindings), `unsafe-libopus` (c2rust transpile of libopus 1.3.1, no C toolchain),
pure-Rust reimplementations (immature).

**Decision.** Use `opusic-sys` with its default `bundled` feature and write our own thin
safe wrapper (`codec/opus.rs`).

**Why not `unsafe-libopus`?** It would avoid CMake, but the transpiled code replaced
libopus' stack `VARDECL`/`ALLOC` scratch arrays with heap `Vec`s inside encode/decode,
which violates the no-allocation rule on the audio path; it is also ~20% slower and
frozen at 1.3.1.

**Consequences.** Building needs CMake ≥ 3.16 and a C compiler (`CMAKE=` env var
supported). libopus uses runtime CPU detection/SIMD, so encoded bytes can differ across
CPUs — see ADR-004. Our own wrapper keeps `unsafe` in one file and lets us swap the
backend later.

## ADR-002: Our own Ogg implementation

**Context.** The `ogg` crate exists and is solid, but its reader allocates a `Vec` per
packet and its API is pull-based over `Read`.

**Decision.** Implement Ogg page parsing, demuxing, and muxing in `oggle-core::ogg`:
push-based, zero-copy where possible, fixed buffers, explicit caps on packet size.
The `ogg` crate is a **dev-dependency only**, used as an independent oracle in
cross-validation tests.

**Consequences.** More code to own, so the demuxer gets a fuzz target, a mutation smoke
test on stable, and golden files.

## ADR-003: Granule positions and timing are always 48 kHz

Per RFC 7845 granule positions count 48 kHz samples regardless of the input/decoder
rate. Internally all timestamps (`*_48k`) use the same unit, so 8/16 kHz streams convert
with exact integer factors (6, 3). Pre-skip is the encoder lookahead converted to 48 kHz.

## ADR-004: Golden tests are split into container goldens and codec goldens

**Context.** Ogg framing is fully deterministic; libopus output depends on CPU SIMD paths.

**Decision.**
- *Container goldens* — Ogg streams built from synthetic payloads — are compared
  byte-for-byte (portable).
- *Codec goldens* — real `.opus` files committed once — are checked by decoding and
  asserting header fields, packet/granule layout, exact output length, and SNR against
  the known synthetic source, not by comparing re-encoded bytes. Within one process we
  do assert encoder determinism (same input → same bytes).

`UPDATE_GOLDEN=1` regenerates files; regeneration must be explained in the commit.

## ADR-005: Push-based demuxer with back-pressure

`Demuxer::feed` accepts as many bytes as fit and returns the count. Callers loop
`feed → next_packet*`. This works identically for files, WebSocket messages, and
fuzz inputs, and never grows memory with input size.

## ADR-006: 20 ms frames as the fixed unit

20 ms is the Opus sweet spot for voice (quality vs. overhead vs. latency) and the frame
size of most VADs (WebRTC VAD supports 10/20/30 ms; Silero accepts 32 ms at 16 kHz, which
the M4 adapter will handle by re-framing). `FrameDuration` is an enum so 10/40/60 ms can
be enabled later, but M1–M3 test only 20 ms.

## ADR-007: Deterministic core, virtual clock, seeded RNG

`oggle-core` takes time as arguments/`Clock` and randomness from `SimRng` (SplitMix64,
no external crate, stable across versions). This makes jitter/loss scenarios replayable
from a single `u64` and keeps the core testable without threads or sleeps.

## ADR-008: Resampler — in-house polyphase windowed-sinc

**Context.** `rubato` is good but its API allocates per call in some modes, and we only
need fixed rational ratios between 8/16/48 kHz.

**Decision.** A small polyphase FIR resampler (Kaiser-windowed sinc, taps precomputed at
construction, f32). Deterministic and allocation-free in `process`.

**Consequences.** Quality target is "voice/STT grade" (≥ 60 dB stopband), not mastering
grade. Swap for `rubato` behind the same API if arbitrary ratios are needed.

## ADR-009: No-allocation rule enforced by a counting allocator test

A dedicated integration test binary installs a `#[global_allocator]` that counts
allocations while "armed", then exercises hot-path APIs in steady state and asserts
zero. It sees Rust allocations only; libopus is configured with stack VLAs (its CMake
default `OPUS_VAR_ARRAYS`), so it does not heap-allocate per frame either.

## ADR-010: In-house lock-free SPSC ring buffer with in-place slot closures

**Context.** Passing audio samples (`i16`/`f32`) and fixed-size `PacketSlot`s (~4 KiB)
between threads must be lock-free and allocation-free. Pulling in an external ring-buffer
crate adds dependencies and often requires moving `T` by value on push/pop.

**Decision.** Implement `ring::spsc_ring` directly in `oggle-core` using a power-of-two
`Box<[UnsafeCell<T>]>` and cache-line-padded `AtomicUsize` `read`/`write` indices with
`Acquire`/`Release` ordering. Expose `try_push_with(&mut T)` and `try_pop_with(&T)` so
large `PacketSlot`s are written and read in place without copying 4 KiB on the stack.

**Consequences.** `ring.rs` is the second (and only other) module permitted to contain
`unsafe`, with `// SAFETY:` comments on every block and multi-threaded stress tests.

## ADR-011: Compact 16-byte wire header and synchronous `Transport` trait

**Context.** Raw Opus over UDP/memory/file logs needs sequence numbers, 48 kHz timestamps,
and flags (EOS/DTX/FEC) without Ogg page overhead.

**Decision.** Define a fixed 16-byte big-endian wire header (`packet.rs`: magic `"OG"`,
version/flags, `seq: u32`, `timestamp_48k: u64`) and a synchronous, slice-based
`Transport` trait (`oggle-transport`) whose `recv(&mut [u8]) -> Result<Option<usize>>`
writes into caller buffers with zero allocations.

**Consequences.** Works identically for `MemoryTransport` (SPSC-backed), `FileTransport`
(length-prefixed packet log), and future non-blocking UDP/WebSocket transports.

## ADR-012: Adaptive jitter buffer expansion via explicit `PopAction::Expand`

**Context.** Under sudden jitter spikes, raising `target_depth_frames` alone does not shift
playout latency unless the playout clock slows down relative to sequence numbers.

**Decision.** Emit `PopAction::Expand` during an underrun whenever `current_delay_frames <
target_frames`, inserting one concealed frame without advancing `playout_seq`, and shrink
excess backlog via `adaptive_drops` when `buffered > target_frames + 3`.

**Consequences.** Keeps real/concealed sequence numbers strictly monotonic while allowing
playout delay to absorb 40+ ms jitter spikes and drop back down once the link stabilizes.

## ADR-013: Pure-Rust 6-band biquad `SpectralVad` alongside `EnergyVad`

**Context.** We want a WebRTC-style multi-band VAD in `oggle-core` without adding C FFI
dependencies beyond libopus or allocating FFT buffers.

**Decision.** Implement `SpectralVad` using 6 contiguous 2nd-order RBJ biquad bandpass
filters spanning 80–4000 Hz (zero spectral blind spots) with per-band adaptive noise floors
and 4 WebRTC-style aggressiveness modes (`VadMode`), behind the same `Vad` trait that
`EnergyVad` and a future ONNX `SileroVad` crate implement.

## ADR-014: Quietest-frame look-back splitting in `Chunker`

**Context.** Cutting continuous speech strictly at `max_segment_ms` often slices words in
half, hurting STT accuracy.

**Decision.** Track per-frame RMS alongside the preallocated segment PCM buffer; on
`max_segment_ms`, find the minimum-RMS frame in the trailing `split_lookback_ms` window,
emit up to that frame, and `copy_within` the tail to the front of the buffer. Zero
allocations and zero lost samples.

## ADR-015: Zero-dependency RFC 6455 `WsTransport` and stdio/file CLI `record`/`play`

**Context.** Headless Linux environments often lack ALSA headers (`libasound2-dev`), and
pulling in an async runtime solely for a binary WebSocket transport adds heavy build weight.

**Decision.** Implement synchronous RFC 6455 binary WebSockets directly over `TcpStream`
in `oggle-transport` (fixed I/O buffers, client/server handshake) and wire `oggle record` /
`oggle play` to raw `s16le` stdin/stdout (pipeable to `arecord`/`aplay`), WAV, and synthetic
tones — leaving optional `cpal` device capture as a future Cargo feature.
