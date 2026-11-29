#![no_main]

use libfuzzer_sys::fuzz_target;
use oggle_core::ogg::{DemuxConfig, Demuxer};
use oggle_core::opus::{OpusHead, OpusTags, packet_samples_48k};

fuzz_target!(|data: &[u8]| {
    let mut demux = Demuxer::new(DemuxConfig {
        max_packet_size: 16 * 1024,
        serial: None,
    });
    let mut off = 0;
    while off < data.len() {
        let n = demux.feed(&data[off..]);
        off += n;
        while let Some(pkt) = demux.next_packet() {
            let _ = OpusHead::parse(pkt.data);
            let _ = OpusTags::parse(pkt.data);
            let _ = packet_samples_48k(pkt.data);
        }
        if n == 0 {
            break;
        }
    }
    demux.finish_input();
    while demux.next_packet().is_some() {}
});
