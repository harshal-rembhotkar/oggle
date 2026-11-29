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
        let pop_into = |rx: &mut Consumer<PacketSlot>, buf: &mut [u8]| {
            rx.try_pop_if(|slot| {
                let data = slot.payload();
                if data.len() > buf.len() {
                    return Err(TransportError::PacketTooLarge {
                        len: data.len(),
                        max: buf.len(),
                    });
                }
                buf[..data.len()].copy_from_slice(data);
                Ok(data.len())
            })
        };

        if let Some(n) = pop_into(&mut self.rx, buf)? {
            return Ok(Some(n));
        }
        if self.rx.is_disconnected() {
            // Re-check once after observing disconnect to close the TOCTOU window where
            // the peer pushed a final packet and immediately dropped its endpoint.
            if let Some(n) = pop_into(&mut self.rx, buf)? {
                return Ok(Some(n));
            }
            return Err(TransportError::Closed);
        }
        Ok(None)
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

    #[test]
    fn recv_too_small_preserves_packet() {
        let (mut a, mut b) = MemoryTransport::pair(4);
        a.send(b"hello-world").unwrap();
        let mut tiny = [0u8; 4];
        assert!(matches!(
            b.recv(&mut tiny),
            Err(TransportError::PacketTooLarge { len: 11, max: 4 })
        ));
        let mut big = [0u8; 32];
        assert_eq!(b.recv(&mut big).unwrap(), Some(11));
        assert_eq!(&big[..11], b"hello-world");
    }

    #[test]
    fn disconnect_drains_final_packets_without_loss() {
        for _ in 0..500 {
            let (mut a, mut b) = MemoryTransport::pair(8);
            let t = std::thread::spawn(move || {
                a.send(b"last").unwrap();
                drop(a);
            });
            let mut buf = [0u8; 16];
            let mut got = Vec::new();
            loop {
                match b.recv(&mut buf) {
                    Ok(Some(n)) => got.push(buf[..n].to_vec()),
                    Ok(None) => std::thread::yield_now(),
                    Err(TransportError::Closed) => break,
                    Err(e) => panic!("unexpected: {e}"),
                }
            }
            t.join().unwrap();
            assert_eq!(got, vec![b"last".to_vec()]);
        }
    }
}
