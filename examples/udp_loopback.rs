//! Example: Two-thread voice streaming over loopback UDP using `StreamEncoder`,
//! 16-byte wire framing, `UdpTransport`, and `StreamDecoder`.
//!
//! Run: `cargo run --example udp_loopback`

use std::net::UdpSocket;

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::EncoderConfig;
use oggle_core::packet::{decode_wire_packet, encode_wire_packet};
use oggle_core::ring::MAX_SLOT_BYTES;
use oggle_core::stream::{StreamDecoder, StreamDecoderConfig, StreamEncoder};
use oggle_transport::udp::UdpTransport;
use oggle_transport::{Transport, TransportError};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Pick two free loopback UDP ports.
    let s1 = UdpSocket::bind("127.0.0.1:0")?;
    let s2 = UdpSocket::bind("127.0.0.1:0")?;
    let tx_addr = s1.local_addr()?;
    let rx_addr = s2.local_addr()?;
    drop(s1);
    drop(s2);

    let mut tx = UdpTransport::connect(tx_addr, rx_addr)?;
    let mut rx = UdpTransport::connect(rx_addr, tx_addr)?;

    const FRAMES: usize = 50; // 1 second of 20 ms frames

    let sender = std::thread::spawn(
        move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let mut enc = StreamEncoder::new(EncoderConfig {
                sample_rate: SampleRate::Hz16000,
                channels: Channels::Mono,
                ..EncoderConfig::default()
            })?;
            let mut wire = [0u8; MAX_SLOT_BYTES];
            for i in 0..FRAMES {
                let pcm: Vec<i16> = (0..320)
                    .map(|j| {
                        let s = i * 320 + j;
                        ((2.0 * std::f64::consts::PI * 440.0 * s as f64 / 16_000.0).sin() * 9_000.0)
                            as i16
                    })
                    .collect();
                enc.push_pcm(&pcm, |pkt| {
                    let n = encode_wire_packet(pkt.header, pkt.data, &mut wire).unwrap();
                    loop {
                        match tx.send(&wire[..n]) {
                            Ok(_) => break,
                            Err(TransportError::WouldBlock) => std::thread::yield_now(),
                            Err(e) => panic!("udp send failed: {e}"),
                        }
                    }
                })?;
            }
            Ok(())
        },
    );

    let mut dec = StreamDecoder::new(StreamDecoderConfig::default())?;
    let mut recv_buf = [0u8; MAX_SLOT_BYTES];
    let mut total_samples = 0usize;
    while dec.stats().packets_decoded < FRAMES as u64 {
        match rx.recv(&mut recv_buf)? {
            Some(n) => {
                let (hdr, payload) = decode_wire_packet(&recv_buf[..n])?;
                total_samples += dec.decode_with_gap(hdr.seq, payload, |_| {})?;
            }
            None => std::thread::yield_now(),
        }
    }

    sender.join().expect("sender thread panicked").unwrap();
    println!(
        "UDP loopback ({tx_addr} -> {rx_addr}): decoded {} packets ({} samples, {} PLC)",
        dec.stats().packets_decoded,
        total_samples,
        dec.stats().plc_frames
    );
    Ok(())
}
