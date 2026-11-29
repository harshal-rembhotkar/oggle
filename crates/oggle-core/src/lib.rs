//! # oggle-core
//!
//! Pure, deterministic building blocks for a real-time voice pipeline:
//!
//! - [`ogg`]: zero-copy Ogg page parsing, a push-based [`ogg::Demuxer`] and an [`ogg::Muxer`].
//! - [`opus`]: `OpusHead` / `OpusTags` (RFC 7845) and TOC helpers.
//! - [`codec`]: allocation-free (per frame) wrappers over libopus.
//! - [`resample`]: rational polyphase resampler for 8/12/16/24/48 kHz (and 44.1 kHz input).
//! - [`file`]: Ogg/Opus file writer and reader with pre-skip, granule and end trimming.
//! - [`ring`]: lock-free SPSC ring buffers for samples and fixed-size packet slots.
//! - [`packet`]: compact 16-byte wire framing for datagram / UDP / memory transports.
//! - [`stream`]: frame-at-a-time [`stream::StreamEncoder`] and [`stream::StreamDecoder`].
//! - [`clock`], [`rng`]: virtual time and seeded randomness for replayable simulations.
//!
//! The crate never reads the wall clock, spawns threads, or performs I/O except through
//! `std::io::Read`/`Write` values the caller passes in. Per-frame APIs do not allocate;
//! see `tests/no_alloc.rs`.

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
