//! Bidirectional lock-free in-memory transport backed by SPSC [`PacketSlot`] rings.

use oggle_core::ring::{Consumer, MAX_SLOT_BYTES, PacketSlot, Producer, spsc_ring};

use crate::{Transport, TransportError};

/// Factory for connected in-memory endpoints.
#[derive(Debug)]
pub struct MemoryTransport;

impl MemoryTransport {
    /// Creates a bidirectional pair `(a, b)` where `a.send` delivers to `b.recv` and vice
    /// versa. Each direction holds at least `capacity` packets (rounded to a power of two).
    pub fn pair(capacity: usize) -> (MemoryEndpoint, MemoryEndpoint) {
        let (a_tx, b_rx) = spsc_ring::<PacketSlot>(capacity);
        let (b_tx, a_rx) = spsc_ring::<PacketSlot>(capacity);
        (
            MemoryEndpoint { tx: a_tx, rx: a_rx },
            MemoryEndpoint { tx: b_tx, rx: b_rx },
        )
    }
}

/// One end of a [`MemoryTransport`] pair. Can be moved across threads.
#[derive(Debug)]
pub struct MemoryEndpoint {
    tx: Producer<PacketSlot>,
    rx: Consumer<PacketSlot>,
}

impl Transport for MemoryEndpoint {
    fn send(&mut self, packet: &[u8]) -> Result<usize, TransportError> {
        if packet.len() > MAX_SLOT_BYTES {
            return Err(TransportError::PacketTooLarge {
                len: packet.len(),
                max: MAX_SLOT_BYTES,
            });
        }
        if self.tx.is_disconnected() {
            return Err(TransportError::Closed);
        }
        let ok = self.tx.try_push_with(|slot| {
            let _ = slot.set_payload(packet);
        });
        if ok {
            Ok(packet.len())
        } else {
            Err(TransportError::WouldBlock)
        }
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransportError> {
        let mut too_large = None;
        let res = self.rx.try_pop_with(|slot| {
            let data = slot.payload();
            if data.len() > buf.len() {
                too_large = Some((data.len(), buf.len()));
                0
            } else {
                buf[..data.len()].copy_from_slice(data);
                data.len()
            }
        });
        if let Some((len, max)) = too_large {
            return Err(TransportError::PacketTooLarge { len, max });
        }
        match res {
            Some(n) => Ok(Some(n)),
            None if self.rx.is_disconnected() => Err(TransportError::Closed),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_pair_bidirectional_and_close() {
        let (mut a, mut b) = MemoryTransport::pair(4);
        assert_eq!(a.send(b"ping").unwrap(), 4);
        assert_eq!(b.send(b"pong").unwrap(), 4);

        let mut buf = [0u8; 32];
        assert_eq!(b.recv(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"ping");
        assert_eq!(a.recv(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"pong");
        assert_eq!(a.recv(&mut buf).unwrap(), None);

        drop(b);
        assert!(matches!(a.recv(&mut buf), Err(TransportError::Closed)));
        assert!(matches!(a.send(b"late"), Err(TransportError::Closed)));
    }
}
