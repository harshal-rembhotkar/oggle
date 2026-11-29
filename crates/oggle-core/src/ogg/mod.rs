//! Ogg container (RFC 3533): page parsing, demuxing and muxing.
//!
//! All types here are allocation-free after construction and never panic on malformed
//! input. See `docs/ARCHITECTURE.md` and ADR-002/ADR-005.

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
    /// A packet is larger than the muxer's configured maximum.
    #[error("packet of {len} bytes exceeds the maximum of {max}")]
    PacketTooLarge {
        /// Packet length.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
}
