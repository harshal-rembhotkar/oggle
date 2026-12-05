//! Compact wire framing for raw Opus packets over UDP / datagram transports.
//!
//! Layout (16 bytes, network / big-endian byte order):
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |     'O'       |     'G'       |  Ver  | Flags |   Reserved    |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                        Sequence Number                        |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                  Timestamp (48 kHz ticks, hi)                 |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                  Timestamp (48 kHz ticks, lo)                 |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                        Opus payload ...                       |
//! ```
//!
//! Zero-copy and allocation-free; never panics on untrusted input.

use crate::ring::PacketFlags;

/// Wire header magic bytes.
pub const WIRE_MAGIC: [u8; 2] = *b"OG";
/// Wire protocol version.
pub const WIRE_VERSION: u8 = 1;
/// Fixed header length in bytes.
pub const WIRE_HEADER_LEN: usize = 16;

/// Errors encoding or decoding a wire packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PacketError {
    /// Buffer is shorter than [`WIRE_HEADER_LEN`].
    #[error("wire packet truncated ({0} bytes)")]
    Truncated(usize),
    /// Wrong magic prefix.
    #[error("invalid wire packet magic")]
    BadMagic,
    /// Unsupported protocol version.
    #[error("unsupported wire packet version {0}")]
    UnsupportedVersion(u8),
    /// Destination buffer too small for header + payload.
    #[error("destination buffer too small (need {need}, got {have})")]
    BufferTooSmall {
        /// Required length.
        need: usize,
        /// Available length.
        have: usize,
    },
}

/// Decoded wire packet header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketHeader {
    /// Monotonic packet sequence number.
    pub seq: u32,
    /// Presentation timestamp in 48 kHz samples.
    pub timestamp_48k: u64,
    /// Flags (EOS, DTX, FEC).
    pub flags: PacketFlags,
}

/// Encodes `header` + `payload` into `out`; returns total bytes written.
pub fn encode_wire_packet(
    header: PacketHeader,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, PacketError> {
    let Some(need) = WIRE_HEADER_LEN.checked_add(payload.len()) else {
        return Err(PacketError::BufferTooSmall {
            need: usize::MAX,
            have: out.len(),
        });
    };
    if out.len() < need {
        return Err(PacketError::BufferTooSmall {
            need,
            have: out.len(),
        });
    }
    out[0..2].copy_from_slice(&WIRE_MAGIC);
    out[2] = (WIRE_VERSION << 4) | (header.flags.0 & 0x0F);
    out[3] = 0;
    out[4..8].copy_from_slice(&header.seq.to_be_bytes());
    out[8..16].copy_from_slice(&header.timestamp_48k.to_be_bytes());
    out[16..need].copy_from_slice(payload);
    Ok(need)
}

/// Decodes a wire packet zero-copy, returning `(header, payload_slice)`.
pub fn decode_wire_packet(buf: &[u8]) -> Result<(PacketHeader, &[u8]), PacketError> {
    if buf.len() < WIRE_HEADER_LEN {
        return Err(PacketError::Truncated(buf.len()));
    }
    if buf[0..2] != WIRE_MAGIC {
        return Err(PacketError::BadMagic);
    }
    let version = buf[2] >> 4;
    if version != WIRE_VERSION {
        return Err(PacketError::UnsupportedVersion(version));
    }
    let flags = PacketFlags(buf[2] & 0x0F);
    let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let timestamp_48k = u64::from_be_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    Ok((
        PacketHeader {
            seq,
            timestamp_48k,
            flags,
        },
        &buf[WIRE_HEADER_LEN..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_packet_roundtrip() {
        let hdr = PacketHeader {
            seq: 12_345,
            timestamp_48k: 960 * 12_345,
            flags: PacketFlags(PacketFlags::FEC | PacketFlags::EOS),
        };
        let payload = b"opus-frame-bytes";
        let mut buf = [0u8; 64];
        let n = encode_wire_packet(hdr, payload, &mut buf).unwrap();
        assert_eq!(n, WIRE_HEADER_LEN + payload.len());
        let (got_hdr, got_payload) = decode_wire_packet(&buf[..n]).unwrap();
        assert_eq!(got_hdr, hdr);
        assert_eq!(got_payload, payload);
    }

    #[test]
    fn wire_packet_validation() {
        assert_eq!(
            decode_wire_packet(&[0; 15]),
            Err(PacketError::Truncated(15))
        );
        let mut bad = [0u8; 20];
        assert_eq!(decode_wire_packet(&bad), Err(PacketError::BadMagic));
        bad[0..2].copy_from_slice(&WIRE_MAGIC);
        bad[2] = 2 << 4;
        assert_eq!(
            decode_wire_packet(&bad),
            Err(PacketError::UnsupportedVersion(2))
        );
        let mut small = [0u8; 10];
        assert!(matches!(
            encode_wire_packet(
                PacketHeader {
                    seq: 0,
                    timestamp_48k: 0,
                    flags: PacketFlags::default(),
                },
                b"abc",
                &mut small,
            ),
            Err(PacketError::BufferTooSmall { need: 19, have: 10 })
        ));
    }
}
