//! Pluggable packet transports for the `oggle` streaming pipeline.
//!
//! - [`Transport`]: non-allocating `send` / `recv` trait.
//! - [`memory::MemoryTransport`]: bidirectional lock-free in-memory pair for tests and pipelines.
//! - [`mod@file`]: length-prefixed packet log writer/reader for deterministic capture & replay.
//! - [`udp::UdpTransport`]: non-blocking UDP datagram transport.
//! - [`ws::WsTransport`]: synchronous RFC 6455 binary WebSocket transport over TCP.

pub mod file;
pub mod memory;
pub mod udp;
pub mod ws;

/// Transport errors.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Outbound queue / channel is full (back-pressure).
    #[error("transport send queue full")]
    WouldBlock,
    /// Peer closed the connection or file reached EOF.
    #[error("transport closed")]
    Closed,
    /// Packet exceeds transport maximum size or caller receive buffer.
    #[error("packet of {len} bytes exceeds limit of {max}")]
    PacketTooLarge {
        /// Actual packet length.
        len: usize,
        /// Allowed or buffer length.
        max: usize,
    },
    /// Corrupt or unrecognized framing in a file transport.
    #[error("corrupt transport framing: {0}")]
    CorruptFraming(&'static str),
}

/// Datagram-oriented packet transport.
///
/// Implementations write received bytes into caller-provided buffers so hot-path
/// transports (`MemoryEndpoint`, UDP) perform zero heap allocations.
pub trait Transport {
    /// Sends one packet; returns bytes sent.
    fn send(&mut self, packet: &[u8]) -> Result<usize, TransportError>;

    /// Polls for the next packet into `buf`.
    ///
    /// Returns:
    /// - `Ok(Some(n))` when a packet of `n` bytes was written into `buf[..n]`;
    /// - `Ok(None)` when no packet is currently available;
    /// - `Err(TransportError::Closed)` when the peer closed or the stream ended.
    fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransportError>;
}
