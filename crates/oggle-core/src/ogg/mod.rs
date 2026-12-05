//! Ogg container (RFC 3533): page parsing, demuxing and muxing.
//!
//! All types here use preallocated fixed buffers (zero heap allocations after construction),
//! push-based back-pressure, and never panic on malformed input.

pub mod crc;
mod demux;
mod mux;
mod page;

pub use demux::{DemuxConfig, DemuxStats, Demuxer, Packet};
pub use mux::{Muxer, PagePolicy};
pub use page::{
    GRANULE_NONE, HEADER_LEN, MAX_BODY_LEN, MAX_PAGE_LEN, MAX_SEGMENTS, Page, PageFlags,
    PageHeader, PageParse, parse_page,
};

/// Errors produced by the Ogg layer.
#[derive(Debug, thiserror::Error)]
pub enum OggError {
    /// Writing a page to the sink failed.
    #[error("I/O error writing Ogg page: {0}")]
    Io(#[from] std::io::Error),
    /// A packet was submitted after the end-of-stream page was written.
    #[error("packet written after end of stream")]
    StreamEnded,
}
