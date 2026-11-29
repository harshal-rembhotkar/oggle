//! Non-blocking UDP datagram transport implementing [`Transport`].
//!
//! Zero heap allocations on [`Transport::send`] and [`Transport::recv`].

use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};

use crate::{Transport, TransportError};

/// Connected non-blocking UDP transport.
#[derive(Debug)]
pub struct UdpTransport {
    socket: UdpSocket,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}

impl UdpTransport {
    /// Binds to `local` and connects the socket to `peer` in non-blocking mode.
    pub fn connect<A: ToSocketAddrs, B: ToSocketAddrs>(
        local: A,
        peer: B,
    ) -> Result<Self, TransportError> {
        let socket = UdpSocket::bind(local)?;
        socket.connect(peer)?;
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;
        let peer_addr = socket.peer_addr()?;
        Ok(Self {
            socket,
            local_addr,
            peer_addr,
        })
    }

    /// Local bound socket address (useful when binding to port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Connected remote peer address.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
}

impl Transport for UdpTransport {
    fn send(&mut self, packet: &[u8]) -> Result<usize, TransportError> {
        match self.socket.send(packet) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err(TransportError::WouldBlock),
            Err(e) => Err(TransportError::Io(e)),
        }
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransportError> {
        match self.socket.recv(buf) {
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => Err(TransportError::Closed),
            Err(e) => Err(TransportError::Io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_loopback_roundtrip() {
        let a_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a_addr = a_sock.local_addr().unwrap();
        let b_addr = b_sock.local_addr().unwrap();
        drop(a_sock);
        drop(b_sock);

        let mut a = UdpTransport::connect(a_addr, b_addr).unwrap();
        let mut b = UdpTransport::connect(b_addr, a_addr).unwrap();
        assert_eq!(a.send(b"hello-udp").unwrap(), 9);

        let mut buf = [0u8; 64];
        let mut got = None;
        for _ in 0..50 {
            if let Some(n) = b.recv(&mut buf).unwrap() {
                got = Some(buf[..n].to_vec());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(got, Some(b"hello-udp".to_vec()));
    }
}
