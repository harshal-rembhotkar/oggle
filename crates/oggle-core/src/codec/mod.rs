//! Codec layer. [`opus`] wraps libopus; it is the only module with `unsafe` code.

pub mod opus;

pub use opus::{Application, CodecError, Decoder, Encoder, EncoderConfig};
