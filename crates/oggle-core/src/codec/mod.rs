//! Codec layer wrapping `libopus` via `opusic-sys`.
//!
//! Alongside [`crate::ring`], [`opus`] is one of the only two modules in `oggle-core`
//! permitted to contain `unsafe` code.

pub mod opus;

pub use opus::{Application, CodecError, Decoder, Encoder, EncoderConfig};
