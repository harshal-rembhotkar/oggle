//! Cross-validation of `oggle-core::ogg` against the independent `ogg` crate.

use std::io::Cursor;

use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};
use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy};

#[test]
fn our_muxer_is_read_identically_by_ogg_crate() {
    let payloads: Vec<Vec<u8>> = [0usize, 1, 19, 255, 256, 600, 70_000, 42]
        .iter()
        .enumerate()
        .map(|(i, &len)| (0..len).map(|j| ((i * 53 + j * 13) & 0xFF) as u8).collect())
        .collect();

    let mut mux = Muxer::new(0x1234_5678, PagePolicy::FILE);
    let mut bytes = Vec::new();
    mux.write_header_packet(&payloads[0], &mut bytes).unwrap();
    mux.write_header_packet(&payloads[1], &mut bytes).unwrap();
    for (idx, p) in payloads[2..].iter().enumerate() {
        let granule = (idx as u64 + 1) * 960;
        let eos = idx + 2 == payloads.len() - 1;
        mux.write_packet(p, granule, eos, &mut bytes).unwrap();
    }

    let mut reader = PacketReader::new(Cursor::new(bytes));
    let mut got = Vec::new();
    while let Some(pkt) = reader.read_packet().unwrap() {
        assert_eq!(pkt.stream_serial(), 0x1234_5678);
        let absgp = pkt.absgp_page();
        let last = pkt.last_in_stream();
        got.push((pkt.data, absgp, last));
    }
    assert_eq!(got.len(), payloads.len());
    for (g, expected) in got.iter().zip(&payloads) {
        assert_eq!(&g.0, expected);
    }
    assert!(got.last().unwrap().2);
    assert_eq!(got.last().unwrap().1, 6 * 960);
}

#[test]
fn our_demuxer_reads_ogg_crate_output_identically() {
    let payloads: Vec<Vec<u8>> = [19usize, 50, 0, 255, 256, 80_000, 12]
        .iter()
        .enumerate()
        .map(|(i, &len)| (0..len).map(|j| ((i * 17 + j * 7) & 0xFF) as u8).collect())
        .collect();

    let mut bytes = Vec::new();
    {
        let mut pw = PacketWriter::new(&mut bytes);
        for (i, p) in payloads.iter().enumerate() {
            let end = if i == 0 || i == 1 {
                PacketWriteEndInfo::EndPage
            } else if i == payloads.len() - 1 {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            let absgp = if i < 2 { 0 } else { (i as u64 - 1) * 960 };
            pw.write_packet(p.clone(), 0xDEAD_BEEF, end, absgp).unwrap();
        }
    }

    let mut demux = Demuxer::new(DemuxConfig::default());
    let mut got = Vec::new();
    let mut off = 0;
    while off < bytes.len() {
        off += demux.feed(&bytes[off..]);
        while let Some(p) = demux.next_packet() {
            assert_eq!(p.serial, 0xDEAD_BEEF);
            got.push((p.data.to_vec(), p.bos, p.eos, p.granule));
        }
    }
    assert_eq!(got.len(), payloads.len());
    for (g, expected) in got.iter().zip(&payloads) {
        assert_eq!(&g.0, expected);
    }
    assert!(got[0].1);
    assert!(got.last().unwrap().2);
    assert_eq!(got.last().unwrap().3, Some(5 * 960));
    assert_eq!(demux.stats().bytes_skipped, 0);
}
