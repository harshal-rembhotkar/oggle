//! Length-prefixed packet log transport for deterministic capture and replay.
//!
//! File format:
//! - 8-byte header: `b"OGPL"` + version `1u8` + 3 reserved zero bytes.
//! - Repeated records: `[len: u32 LE][timestamp_us: u64 LE][payload: len bytes]`.

use std::io::{ErrorKind, Read, Write};

use oggle_core::ring::MAX_SLOT_BYTES;

use crate::{Transport, TransportError};

const LOG_HEADER: [u8; 8] = *b"OGPL\x01\x00\x00\x00";

/// Writes timestamped packets to any `std::io::Write`.
#[derive(Debug)]
pub struct FilePacketWriter<W: Write> {
    writer: W,
    header_written: bool,
}

impl<W: Write> FilePacketWriter<W> {
    /// Creates a new packet log writer (writes header lazily on first write or [`write_header`](Self::write_header)).
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            header_written: false,
        }
    }

    /// Writes the 8-byte file header if not already written.
    pub fn write_header(&mut self) -> Result<(), TransportError> {
        if !self.header_written {
            self.writer.write_all(&LOG_HEADER)?;
            self.header_written = true;
        }
        Ok(())
    }

    /// Appends one packet with `timestamp_us`.
    pub fn write_packet(
        &mut self,
        timestamp_us: u64,
        packet: &[u8],
    ) -> Result<usize, TransportError> {
        if packet.len() > MAX_SLOT_BYTES {
            return Err(TransportError::PacketTooLarge {
                len: packet.len(),
                max: MAX_SLOT_BYTES,
            });
        }
        self.write_header()?;
        self.writer
            .write_all(&(packet.len() as u32).to_le_bytes())?;
        self.writer.write_all(&timestamp_us.to_le_bytes())?;
        self.writer.write_all(packet)?;
        Ok(packet.len())
    }

    /// Flushes and returns the underlying writer.
    pub fn into_inner(mut self) -> Result<W, TransportError> {
        self.write_header()?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

/// Reads timestamped packets from any `std::io::Read`.
#[derive(Debug)]
pub struct FilePacketReader<R: Read> {
    reader: R,
    header_checked: bool,
}

impl<R: Read> FilePacketReader<R> {
    /// Creates a reader over a packet log.
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            header_checked: false,
        }
    }

    fn ensure_header(&mut self) -> Result<(), TransportError> {
        if self.header_checked {
            return Ok(());
        }
        let mut hdr = [0u8; 8];
        self.reader.read_exact(&mut hdr).map_err(|e| {
            if e.kind() == ErrorKind::UnexpectedEof {
                TransportError::CorruptFraming("truncated packet log header")
            } else {
                TransportError::Io(e)
            }
        })?;
        if hdr != LOG_HEADER {
            return Err(TransportError::CorruptFraming(
                "invalid packet log magic or version",
            ));
        }
        self.header_checked = true;
        Ok(())
    }

    /// Reads the next `(timestamp_us, len)` packet into `buf`. Returns `Ok(None)` at clean EOF.
    pub fn read_packet(&mut self, buf: &mut [u8]) -> Result<Option<(u64, usize)>, TransportError> {
        self.ensure_header()?;
        let mut rec = [0u8; 12];
        if !read_exact_or_eof(&mut self.reader, &mut rec)? {
            return Ok(None);
        }
        let len = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
        let ts_us = u64::from_le_bytes([
            rec[4], rec[5], rec[6], rec[7], rec[8], rec[9], rec[10], rec[11],
        ]);
        if len > MAX_SLOT_BYTES {
            return Err(TransportError::PacketTooLarge {
                len,
                max: MAX_SLOT_BYTES,
            });
        }
        if len > buf.len() {
            // Skip the oversized record's payload so the stream stays synchronized for
            // subsequent reads.
            skip_exact(&mut self.reader, len)?;
            return Err(TransportError::PacketTooLarge {
                len,
                max: buf.len(),
            });
        }
        self.reader.read_exact(&mut buf[..len]).map_err(|e| {
            if e.kind() == ErrorKind::UnexpectedEof {
                TransportError::CorruptFraming("truncated packet payload")
            } else {
                TransportError::Io(e)
            }
        })?;
        Ok(Some((ts_us, len)))
    }
}

/// Combines a [`FilePacketReader`] and [`FilePacketWriter`] as a [`Transport`].
#[derive(Debug)]
pub struct FileTransport<R: Read, W: Write> {
    reader: FilePacketReader<R>,
    writer: FilePacketWriter<W>,
}

impl<R: Read, W: Write> FileTransport<R, W> {
    /// Creates a file transport reading from `reader` and writing to `writer`.
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: FilePacketReader::new(reader),
            writer: FilePacketWriter::new(writer),
        }
    }
}

impl<R: Read, W: Write> Transport for FileTransport<R, W> {
    fn send(&mut self, packet: &[u8]) -> Result<usize, TransportError> {
        self.writer.write_packet(0, packet)
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransportError> {
        match self.reader.read_packet(buf)? {
            Some((_ts, n)) => Ok(Some(n)),
            None => Err(TransportError::Closed),
        }
    }
}

fn skip_exact<R: Read>(r: &mut R, mut remaining: usize) -> Result<(), TransportError> {
    let mut sink = [0u8; 512];
    while remaining > 0 {
        let take = remaining.min(sink.len());
        r.read_exact(&mut sink[..take]).map_err(|e| {
            if e.kind() == ErrorKind::UnexpectedEof {
                TransportError::CorruptFraming("truncated packet payload")
            } else {
                TransportError::Io(e)
            }
        })?;
        remaining -= take;
    }
    Ok(())
}

/// Reads `buf.len()` bytes; returns `Ok(false)` on clean EOF at byte 0, or `CorruptFraming`
/// on a partial read.
fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool, TransportError> {
    let mut off = 0;
    while off < buf.len() {
        match r.read(&mut buf[off..]) {
            Ok(0) if off == 0 => return Ok(false),
            Ok(0) => return Err(TransportError::CorruptFraming("truncated record header")),
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(TransportError::Io(e)),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn file_packet_log_roundtrip() {
        let mut w = FilePacketWriter::new(Vec::new());
        w.write_packet(1_000, b"pkt-0").unwrap();
        w.write_packet(21_000, b"pkt-1-longer").unwrap();
        let bytes = w.into_inner().unwrap();

        let mut r = FilePacketReader::new(Cursor::new(bytes));
        let mut buf = [0u8; 64];
        assert_eq!(r.read_packet(&mut buf).unwrap(), Some((1_000, 5)));
        assert_eq!(&buf[..5], b"pkt-0");
        assert_eq!(r.read_packet(&mut buf).unwrap(), Some((21_000, 12)));
        assert_eq!(&buf[..12], b"pkt-1-longer");
        assert_eq!(r.read_packet(&mut buf).unwrap(), None);
    }

    #[test]
    fn file_transport_trait_impl() {
        let mut tx_only = FileTransport::new(Cursor::new(Vec::new()), Vec::new());
        tx_only.send(b"hello").unwrap();
        let bytes = tx_only.writer.into_inner().unwrap();

        let mut rx_only = FileTransport::new(Cursor::new(bytes), Vec::new());
        let mut buf = [0u8; 32];
        assert_eq!(rx_only.recv(&mut buf).unwrap(), Some(5));
        assert_eq!(&buf[..5], b"hello");
        assert!(matches!(
            rx_only.recv(&mut buf),
            Err(TransportError::Closed)
        ));
    }

    #[test]
    fn oversized_buffer_stays_in_sync_for_next_packet() {
        let mut w = FilePacketWriter::new(Vec::new());
        w.write_packet(10, b"too-long-payload").unwrap();
        w.write_packet(20, b"ok").unwrap();
        let bytes = w.into_inner().unwrap();

        let mut r = FilePacketReader::new(Cursor::new(bytes));
        let mut small = [0u8; 4];
        assert!(matches!(
            r.read_packet(&mut small),
            Err(TransportError::PacketTooLarge { len: 16, max: 4 })
        ));
        assert_eq!(r.read_packet(&mut small).unwrap(), Some((20, 2)));
        assert_eq!(&small[..2], b"ok");
    }
}
