//! Opus-in-Ogg encapsulation (RFC 7845): identification/comment headers and TOC helpers.

mod head;
mod toc;

pub use head::{OpusHead, OpusHeadError, OpusTags};
pub use toc::{TocError, packet_may_have_fec, packet_samples_48k};
