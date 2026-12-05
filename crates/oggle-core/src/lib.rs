//! # oggle-core
//!
//! Pure, deterministic, real-time-safe building blocks for an Ogg/Opus voice streaming
//! pipeline.
//!
//! ## Modules
//!
//! - [`audio`]: sample rates (8/12/16/24/48 kHz), channel layouts, 20 ms frame math, and PCM conversion.
//! - [`ogg`]: zero-copy RFC 3533 page parsing with resynchronization, push-based [`ogg::Demuxer`], and [`ogg::Muxer`].
//! - [`opus`]: RFC 7845 `OpusHead` / `OpusTags` serialization and TOC duration/FEC inspection.
//! - [`codec`]: per-frame allocation-free [`codec::Encoder`] / [`codec::Decoder`] wrappers over bundled `libopus`.
//! - [`resample`]: zero-phase-offset rational polyphase Kaiser-windowed sinc [`resample::Resampler`].
//! - [`mod@file`]: high-level [`file::OggOpusWriter`] and [`file::OggOpusReader`] with `pre_skip`, granule resync, end-trimming, and PLC.
//! - [`ring`]: lock-free, cache-line-padded SPSC ring buffers for PCM samples and fixed-size [`ring::PacketSlot`]s.
//! - [`packet`]: compact 16-byte big-endian wire framing (`"OG"`) for raw Opus datagrams.
//! - [`stream`]: frame-at-a-time [`stream::StreamEncoder`] and [`stream::StreamDecoder`] with bounded PLC and in-band FEC.
//! - [`jitter`]: adaptive [`jitter::JitterBuffer`] with RFC 3550 EWMA + sliding-window p95 delay estimation, reordering, deduplication, and expand/shrink control.
//! - [`sim`]: deterministic virtual-time [`sim::NetworkSim`] modeling delay, jitter, Gilbert–Elliott burst loss, reordering, and duplication.
//! - [`vad`]: trait-based [`vad::Vad`], [`vad::VadGate`] (onset confirmation, hysteresis, hangover, pre-roll ring), [`vad::EnergyVad`], and 6-band biquad [`vad::SpectralVad`].
//! - [`chunker`]: STT speech [`chunker::Chunker`] with pre-roll, endpointing, blip rejection, and quietest-frame look-back max-length splitting.
//! - [`metrics`]: O(1) fixed-bucket HDR-style [`metrics::LatencyHistogram`] (p50/p95/p99 across 0 µs .. 16.7 s).
//! - [`clock`], [`rng`]: [`clock::Clock`] trait, [`clock::VirtualClock`], and SplitMix64 [`rng::SimRng`].
//!
//! ## Architecture & Guarantees
//!
//! - **Pure & deterministic:** `oggle-core` never reads the wall clock, spawns threads, or
//!   opens sockets. Time is supplied via `now_us: u64` or [`clock::Clock`], and randomness via
//!   seeded [`rng::SimRng`], so network simulations replay bit-exactly from a single `u64` seed.
//! - **Real-time safe hot path:** Per-frame and per-packet operations preallocate at
//!   construction and perform zero heap allocations, locks, or blocking I/O (verified by the
//!   counting-allocator integration test in `tests/no_alloc.rs`).
//! - **48 kHz reference clock:** Per RFC 7845, all granule positions and internal timestamps
//!   (`*_48k`) are expressed in 48 kHz ticks regardless of codec sample rate.
//! - **Confined `unsafe`:** `unsafe` code is restricted exclusively to the `libopus` FFI
//!   boundary ([`codec::opus`]) and the lock-free SPSC ring buffer ([`ring`]).

pub mod audio;
pub mod chunker;
pub mod clock;
pub mod codec;
pub mod file;
pub mod jitter;
pub mod metrics;
pub mod ogg;
pub mod opus;
pub mod packet;
pub mod resample;
pub mod ring;
pub mod rng;
pub mod sim;
pub mod stream;
pub mod vad;

pub use audio::{Channels, FrameDuration, SampleRate};
