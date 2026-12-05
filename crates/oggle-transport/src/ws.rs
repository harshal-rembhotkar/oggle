//! Synchronous, zero-dependency RFC 6455 binary WebSocket transport over `TcpStream`.
//!
//! Supports both client (`connect`) and server (`accept`) handshakes, binary frames
//! (opcode `0x2`), RFC 6455 client masking, ping/pong, and clean close handling.
//! Preallocates framing buffers so steady-state `send` / `recv` do not allocate.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oggle_core::ring::MAX_SLOT_BYTES;
use oggle_core::rng::SimRng;

use crate::{Transport, TransportError};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OP_CONT: u8 = 0x0;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;
const MAX_CONTROL_PAYLOAD: usize = 125;

static CONN_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_ws_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x5753_0001);
    let seq = CONN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    nanos ^ seq.rotate_left(17) ^ pid.rotate_left(33)
}

/// Binary WebSocket transport over TCP.
#[derive(Debug)]
pub struct WsTransport {
    stream: TcpStream,
    is_client: bool,
    rng: SimRng,
    tx_buf: Box<[u8]>,
    rx_buf: Box<[u8]>,
    rx_pos: usize,
    rx_end: usize,
    closed: bool,
}

impl WsTransport {
    /// Connects to a WebSocket server at `addr` with HTTP request target `path` (e.g. `"/ws"`).
    pub fn connect<A: ToSocketAddrs>(addr: A, path: &str) -> Result<Self, TransportError> {
        if !path.starts_with('/')
            || path
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7F || b == b'\r' || b == b'\n')
        {
            return Err(TransportError::CorruptFraming(
                "invalid WebSocket request path",
            ));
        }
        let mut stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let mut nonce_rng = SimRng::new(next_ws_seed());
        let mut nonce = [0u8; 16];
        nonce_rng.fill_bytes(&mut nonce);
        let key = base64_encode(&nonce);
        let expected_accept = ws_accept_key(&key);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let (hdr, leftover) = read_http_headers(&mut stream)?;
        if !hdr.starts_with("HTTP/1.1 101") {
            return Err(TransportError::CorruptFraming(
                "WebSocket handshake rejected",
            ));
        }
        let accept = find_header(&hdr, "sec-websocket-accept").ok_or(
            TransportError::CorruptFraming("missing Sec-WebSocket-Accept"),
        )?;
        if accept != expected_accept {
            return Err(TransportError::CorruptFraming(
                "invalid Sec-WebSocket-Accept",
            ));
        }

        stream.set_nonblocking(true)?;
        Ok(Self::from_upgraded(stream, true, &leftover))
    }

    /// Accepts an incoming TCP connection and completes the server WebSocket handshake.
    pub fn accept(mut stream: TcpStream) -> Result<Self, TransportError> {
        stream.set_nodelay(true)?;
        let (hdr, leftover) = read_http_headers(&mut stream)?;
        if !hdr.starts_with("GET ") {
            return Err(TransportError::CorruptFraming(
                "WebSocket handshake must use GET",
            ));
        }
        let key = find_header(&hdr, "sec-websocket-key")
            .ok_or(TransportError::CorruptFraming("missing Sec-WebSocket-Key"))?;
        let accept = ws_accept_key(key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes())?;
        stream.flush()?;

        stream.set_nonblocking(true)?;
        Ok(Self::from_upgraded(stream, false, &leftover))
    }

    fn from_upgraded(stream: TcpStream, is_client: bool, leftover: &[u8]) -> Self {
        let cap = (MAX_SLOT_BYTES + 64) * 2;
        let mut rx_buf = vec![0u8; cap].into_boxed_slice();
        let n = leftover.len().min(cap);
        rx_buf[..n].copy_from_slice(&leftover[..n]);
        Self {
            stream,
            is_client,
            rng: SimRng::new(next_ws_seed()),
            tx_buf: vec![0u8; MAX_SLOT_BYTES + 16].into_boxed_slice(),
            rx_buf,
            rx_pos: 0,
            rx_end: n,
            closed: false,
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<usize, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        if payload.len() > MAX_SLOT_BYTES {
            return Err(TransportError::PacketTooLarge {
                len: payload.len(),
                max: MAX_SLOT_BYTES,
            });
        }
        let mut pos = 0usize;
        self.tx_buf[pos] = 0x80 | (opcode & 0x0F); // FIN = 1
        pos += 1;
        let mask_bit = if self.is_client { 0x80 } else { 0x00 };
        if payload.len() < 126 {
            self.tx_buf[pos] = mask_bit | (payload.len() as u8);
            pos += 1;
        } else {
            self.tx_buf[pos] = mask_bit | 126;
            pos += 1;
            self.tx_buf[pos..pos + 2].copy_from_slice(&(payload.len() as u16).to_be_bytes());
            pos += 2;
        }
        if self.is_client {
            let mask = (self.rng.next_u64() as u32).to_le_bytes();
            self.tx_buf[pos..pos + 4].copy_from_slice(&mask);
            pos += 4;
            for (i, &b) in payload.iter().enumerate() {
                self.tx_buf[pos + i] = b ^ mask[i & 3];
            }
        } else {
            self.tx_buf[pos..pos + payload.len()].copy_from_slice(payload);
        }
        pos += payload.len();

        let mut written = 0;
        while written < pos {
            match self.stream.write(&self.tx_buf[written..pos]) {
                Ok(0) => {
                    self.closed = true;
                    return Err(TransportError::Closed);
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock && written == 0 => {
                    return Err(TransportError::WouldBlock);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
        Ok(payload.len())
    }

    fn fill_rx(&mut self) -> Result<bool, TransportError> {
        if self.rx_pos > 0 && self.rx_buf.len() - self.rx_end < MAX_SLOT_BYTES {
            self.rx_buf.copy_within(self.rx_pos..self.rx_end, 0);
            self.rx_end -= self.rx_pos;
            self.rx_pos = 0;
        }
        if self.rx_end == self.rx_buf.len() {
            return Ok(false);
        }
        match self.stream.read(&mut self.rx_buf[self.rx_end..]) {
            Ok(0) => {
                self.closed = true;
                Err(TransportError::Closed)
            }
            Ok(n) => {
                self.rx_end += n;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(e) if e.kind() == ErrorKind::Interrupted => Ok(false),
            Err(e) => Err(TransportError::Io(e)),
        }
    }
}

impl Transport for WsTransport {
    fn send(&mut self, packet: &[u8]) -> Result<usize, TransportError> {
        self.send_frame(OP_BINARY, packet)
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransportError> {
        loop {
            if self.closed && self.rx_pos == self.rx_end {
                return Err(TransportError::Closed);
            }
            let avail = self.rx_end - self.rx_pos;
            if avail >= 2 {
                let s = &self.rx_buf[self.rx_pos..self.rx_end];
                let fin = (s[0] & 0x80) != 0;
                let opcode = s[0] & 0x0F;
                if !fin || opcode == OP_CONT {
                    return Err(TransportError::CorruptFraming(
                        "fragmented WebSocket frames are not supported",
                    ));
                }
                let masked = (s[1] & 0x80) != 0;
                let len_code = s[1] & 0x7F;
                let (hdr_len, payload_len) = match len_code {
                    0..=125 => (2usize, len_code as usize),
                    126 => {
                        if avail < 4 {
                            if !self.fill_rx()? {
                                return Ok(None);
                            }
                            continue;
                        }
                        (4, u16::from_be_bytes([s[2], s[3]]) as usize)
                    }
                    _ => {
                        if avail < 10 {
                            if !self.fill_rx()? {
                                return Ok(None);
                            }
                            continue;
                        }
                        let len_u64 =
                            u64::from_be_bytes([s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9]]);
                        // RFC 6455 §5.2: most significant bit of 64-bit length MUST be 0.
                        if (len_u64 >> 63) != 0 {
                            return Err(TransportError::CorruptFraming(
                                "invalid 64-bit WebSocket payload length",
                            ));
                        }
                        if len_u64 > MAX_SLOT_BYTES as u64 {
                            return Err(TransportError::PacketTooLarge {
                                len: usize::try_from(len_u64).unwrap_or(usize::MAX),
                                max: MAX_SLOT_BYTES,
                            });
                        }
                        (10, len_u64 as usize)
                    }
                };
                if payload_len > MAX_SLOT_BYTES {
                    return Err(TransportError::PacketTooLarge {
                        len: payload_len,
                        max: MAX_SLOT_BYTES,
                    });
                }
                if (opcode & 0x08) != 0 && payload_len > MAX_CONTROL_PAYLOAD {
                    return Err(TransportError::CorruptFraming(
                        "WebSocket control frame payload exceeds 125 bytes",
                    ));
                }
                let mask_len = if masked { 4 } else { 0 };
                let total = hdr_len + mask_len + payload_len;
                if avail < total {
                    if !self.fill_rx()? {
                        return Ok(None);
                    }
                    continue;
                }

                let mask = if masked {
                    [s[hdr_len], s[hdr_len + 1], s[hdr_len + 2], s[hdr_len + 3]]
                } else {
                    [0; 4]
                };
                let data_start = self.rx_pos + hdr_len + mask_len;

                match opcode {
                    OP_CLOSE => {
                        self.rx_pos += total;
                        self.closed = true;
                        return Err(TransportError::Closed);
                    }
                    OP_PING => {
                        let mut pong = [0u8; 128];
                        let pn = payload_len.min(pong.len());
                        for (i, dst) in pong[..pn].iter_mut().enumerate() {
                            *dst =
                                self.rx_buf[data_start + i] ^ if masked { mask[i & 3] } else { 0 };
                        }
                        self.rx_pos += total;
                        let _ = self.send_frame(OP_PONG, &pong[..pn]);
                        continue;
                    }
                    OP_PONG => {
                        self.rx_pos += total;
                        continue;
                    }
                    _ => {
                        if payload_len > buf.len() {
                            // Leave frame intact in rx_buf so caller can retry with a larger buffer.
                            return Err(TransportError::PacketTooLarge {
                                len: payload_len,
                                max: buf.len(),
                            });
                        }
                        if masked {
                            for (i, dst) in buf[..payload_len].iter_mut().enumerate() {
                                *dst = self.rx_buf[data_start + i] ^ mask[i & 3];
                            }
                        } else {
                            buf[..payload_len].copy_from_slice(
                                &self.rx_buf[data_start..data_start + payload_len],
                            );
                        }
                        self.rx_pos += total;
                        if self.rx_pos == self.rx_end {
                            self.rx_pos = 0;
                            self.rx_end = 0;
                        }
                        return Ok(Some(payload_len));
                    }
                }
            }

            if !self.fill_rx()? {
                return Ok(None);
            }
        }
    }
}

fn read_http_headers(stream: &mut TcpStream) -> Result<(String, Vec<u8>), TransportError> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 256];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => return Err(TransportError::Closed),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(TransportError::Io(e)),
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_end = pos + 4;
            let hdr = String::from_utf8(buf[..hdr_end].to_vec())
                .map_err(|_| TransportError::CorruptFraming("non-UTF-8 HTTP header"))?;
            let leftover = buf[hdr_end..].to_vec();
            return Ok((hdr, leftover));
        }
        if buf.len() > 8192 {
            return Err(TransportError::CorruptFraming("HTTP header too large"));
        }
    }
}

fn find_header<'a>(headers: &'a str, name_lower: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name_lower)
        {
            return Some(v.trim());
        }
    }
    None
}

fn ws_accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1(&input);
    base64_encode(&digest)
}

/// Minimal FIPS 180-4 SHA-1 used solely for the RFC 6455 `Sec-WebSocket-Accept` handshake.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [
        0x6745_2301u32,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(LUT[((n >> 18) & 63) as usize] as char);
        out.push(LUT[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            LUT[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            LUT[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn rfc6455_accept_vector() {
        // RFC 6455 §1.3 test vector.
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ws_loopback_binary_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut ws = WsTransport::accept(tcp).unwrap();
            let mut buf = [0u8; 512];
            let mut received = Vec::new();
            while received.len() < 2 {
                if let Some(n) = ws.recv(&mut buf).unwrap() {
                    received.push(buf[..n].to_vec());
                    ws.send(&buf[..n]).unwrap();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            received
        });

        let mut client = WsTransport::connect(addr, "/audio").unwrap();
        let msg1 = b"short-frame".to_vec();
        let msg2 = vec![0x5Au8; 300]; // >= 126 bytes -> 16-bit extended length
        client.send(&msg1).unwrap();
        client.send(&msg2).unwrap();

        let mut buf = [0u8; 512];
        let mut echoed = Vec::new();
        while echoed.len() < 2 {
            if let Some(n) = client.recv(&mut buf).unwrap() {
                echoed.push(buf[..n].to_vec());
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let srv_got = server.join().unwrap();
        assert_eq!(srv_got, vec![msg1.clone(), msg2.clone()]);
        assert_eq!(echoed, vec![msg1, msg2]);
    }

    #[test]
    fn rejects_invalid_request_paths() {
        for bad in ["", "no-leading-slash", "/ws\r\nX-Injected: 1", "/a b"] {
            assert!(
                matches!(
                    WsTransport::connect("127.0.0.1:1", bad),
                    Err(TransportError::CorruptFraming(_))
                ),
                "path {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_fragmented_oversized_64bit_and_oversized_control_frames() {
        let send_raw_and_recv = |frame: &[u8]| -> Result<Option<usize>, TransportError> {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let raw = frame.to_vec();
            let srv = std::thread::spawn(move || {
                let (mut tcp, _) = listener.accept().unwrap();
                let (hdr, _) = read_http_headers(&mut tcp).unwrap();
                let key = find_header(&hdr, "sec-websocket-key").unwrap();
                let accept = ws_accept_key(key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                tcp.write_all(resp.as_bytes()).unwrap();
                tcp.write_all(&raw).unwrap();
                tcp.flush().unwrap();
            });
            let mut client = WsTransport::connect(addr, "/test").unwrap();
            let mut buf = [0u8; 64];
            let res = loop {
                match client.recv(&mut buf) {
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(1)),
                    other => break other,
                }
            };
            srv.join().unwrap();
            res
        };

        // FIN=0 fragmented binary frame
        assert!(matches!(
            send_raw_and_recv(&[0x02, 0x02, b'a', b'b']),
            Err(TransportError::CorruptFraming(_))
        ));

        // 64-bit length with upper bits set (0x0000_0001_0000_0000 -> exceeds MAX_SLOT_BYTES)
        let mut big64 = vec![0x82, 127];
        big64.extend_from_slice(&0x0000_0001_0000_0000u64.to_be_bytes());
        assert!(matches!(
            send_raw_and_recv(&big64),
            Err(TransportError::PacketTooLarge { .. })
        ));

        // Control frame (Ping) with extended 16-bit length 126 (> 125 violates RFC 6455 §5.5)
        let mut bad_ping = vec![0x89, 126, 0x00, 126];
        bad_ping.extend_from_slice(&[0u8; 126]);
        assert!(matches!(
            send_raw_and_recv(&bad_ping),
            Err(TransportError::CorruptFraming(_))
        ));
    }
}
