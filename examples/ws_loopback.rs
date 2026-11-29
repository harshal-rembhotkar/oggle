//! Example: Binary WebSocket audio streaming over loopback TCP using `WsTransport`
//! with end-to-end latency measurement via `LatencyHistogram`.
//!
//! Run: `cargo run --example ws_loopback`

use std::net::TcpListener;
use std::time::Instant;

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::{Decoder, EncoderConfig};
use oggle_core::metrics::LatencyHistogram;
use oggle_core::packet::{decode_wire_packet, encode_wire_packet};
use oggle_core::ring::MAX_SLOT_BYTES;
use oggle_core::stream::StreamEncoder;
use oggle_transport::ws::WsTransport;
use oggle_transport::{Transport, TransportError};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const FRAMES: usize = 60;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;

    let server_handle = std::thread::spawn(
        move || -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
            let (tcp, _) = listener.accept()?;
            let mut ws = WsTransport::accept(tcp)?;
            let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
            let mut buf = [0u8; MAX_SLOT_BYTES];
            let mut pcm = vec![0i16; dec.max_frame_len()];
            let mut decoded_frames = 0usize;
            while decoded_frames < FRAMES {
                match ws.recv(&mut buf)? {
                    Some(n) => {
                        let (_hdr, payload) = decode_wire_packet(&buf[..n])?;
                        let _ = dec.decode(Some(payload), &mut pcm)?;
                        // Send a 4-byte ack so the client can measure round-trip latency.
                        ws.send(b"ack!")?;
                        decoded_frames += 1;
                    }
                    None => std::thread::yield_now(),
                }
            }
            Ok(decoded_frames)
        },
    );

    let mut client = WsTransport::connect(addr, "/stream")?;
    let mut enc = StreamEncoder::new(EncoderConfig::default())?;
    let mut wire = [0u8; MAX_SLOT_BYTES];
    let mut ack = [0u8; 16];
    let mut rtt_hist = LatencyHistogram::new();

    for i in 0..FRAMES {
        let frame: Vec<i16> = (0..320)
            .map(|j| {
                let s = i * 320 + j;
                ((2.0 * std::f64::consts::PI * 520.0 * s as f64 / 16_000.0).sin() * 8_000.0) as i16
            })
            .collect();
        let t0 = Instant::now();
        let mut wire_len = 0;
        enc.push_pcm(&frame, |pkt| {
            wire_len = encode_wire_packet(pkt.header, pkt.data, &mut wire).unwrap();
        })?;
        loop {
            match client.send(&wire[..wire_len]) {
                Ok(_) => break,
                Err(TransportError::WouldBlock) => std::thread::yield_now(),
                Err(e) => return Err(e.into()),
            }
        }
        loop {
            match client.recv(&mut ack)? {
                Some(_) => break,
                None => std::thread::yield_now(),
            }
        }
        rtt_hist.record_us(t0.elapsed().as_micros() as u64);
    }

    let decoded = server_handle.join().expect("server panicked").unwrap();
    let s = rtt_hist.summary();
    println!(
        "WebSocket loopback ({addr}): server decoded {decoded} frames | RTT p50={}us p95={}us p99={}us max={}us",
        s.p50_us, s.p95_us, s.p99_us, s.max_us
    );
    Ok(())
}
