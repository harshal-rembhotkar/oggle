#![no_main]

use libfuzzer_sys::fuzz_target;
use oggle_core::opus::{OpusHead, OpusTags, packet_samples_48k};

fuzz_target!(|data: &[u8]| {
    let _ = OpusHead::parse(data);
    let _ = OpusTags::parse(data);
    let _ = packet_samples_48k(data);
});
