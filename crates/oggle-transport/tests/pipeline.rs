//! End-to-end streaming over `MemoryTransport` and `FilePacketWriter`/`FilePacketReader`.

use std::io::Cursor;

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::EncoderConfig;
use oggle_core::packet::{decode_wire_packet, encode_wire_packet};
use oggle_core::ring::MAX_SLOT_BYTES;
use oggle_core::stream::{StreamDecoder, StreamDecoderConfig, StreamEncoder};
use oggle_transport::file::{FilePacketReader, FilePacketWriter};
use oggle_transport::memory::MemoryTransport;
use oggle_transport::{Transport, TransportError};

fn sine(n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / 16_000.0).sin() * 9000.0) as i16)
        .collect()
}

#[test]
fn stream_over_memory_transport_across_threads() {
    let (mut tx_ep, mut rx_ep) = MemoryTransport::pair(16);
    let input = sine(320 * 20);

    let sender = std::thread::spawn(move || {
        let mut enc = StreamEncoder::new(EncoderConfig {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            ..EncoderConfig::default()
        })
        .unwrap();
        let mut wire = [0u8; MAX_SLOT_BYTES];
        enc.push_pcm(&input, |pkt| {
            let n = encode_wire_packet(pkt.header, pkt.data, &mut wire).unwrap();
            loop {
                match tx_ep.send(&wire[..n]) {
                    Ok(_) => break,
                    Err(TransportError::WouldBlock) => std::thread::yield_now(),
                    Err(e) => panic!("unexpected send error: {e}"),
                }
            }
        })
        .unwrap();
    });

    let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
    let mut recv_buf = [0u8; MAX_SLOT_BYTES];
    let mut decoded = Vec::new();
    loop {
        match rx_ep.recv(&mut recv_buf) {
            Ok(Some(n)) => {
                let (hdr, payload) = decode_wire_packet(&recv_buf[..n]).unwrap();
                dec.decode_with_gap(hdr.seq, payload, |pcm| decoded.extend_from_slice(pcm))
                    .unwrap();
            }
            Ok(None) => std::thread::yield_now(),
            Err(TransportError::Closed) => break,
            Err(e) => panic!("unexpected recv error: {e}"),
        }
    }

    sender.join().unwrap();
    assert_eq!(dec.stats().packets_decoded, 20);
    assert_eq!(decoded.len(), 320 * 20);
}

#[test]
fn stream_record_and_replay_via_file_packet_log() {
    let input = sine(320 * 10);
    let mut enc = StreamEncoder::new(EncoderConfig::default()).unwrap();
    let mut log_writer = FilePacketWriter::new(Vec::new());
    let mut wire = [0u8; MAX_SLOT_BYTES];

    enc.push_pcm(&input, |pkt| {
        let n = encode_wire_packet(pkt.header, pkt.data, &mut wire).unwrap();
        let ts_us = pkt.header.timestamp_48k * 1_000 / 48;
        log_writer.write_packet(ts_us, &wire[..n]).unwrap();
    })
    .unwrap();
    let log_bytes = log_writer.into_inner().unwrap();

    let mut log_reader = FilePacketReader::new(Cursor::new(log_bytes));
    let mut dec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
    let mut decoded = Vec::new();
    let mut last_ts = None;
    while let Some((ts_us, n)) = log_reader.read_packet(&mut wire).unwrap() {
        if let Some(prev) = last_ts {
            assert_eq!(ts_us - prev, 20_000);
        }
        last_ts = Some(ts_us);
        let (hdr, payload) = decode_wire_packet(&wire[..n]).unwrap();
        dec.decode_with_gap(hdr.seq, payload, |pcm| decoded.extend_from_slice(pcm))
            .unwrap();
    }
    assert_eq!(dec.stats().packets_decoded, 10);
    assert_eq!(decoded.len(), 320 * 10);
}
