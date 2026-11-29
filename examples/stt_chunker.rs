//! Example: Segmenting a continuous 16 kHz mono stream into STT speech chunks using
//! `SpectralVad` + `Chunker` (pre-roll, hangover endpointing, and quiet-frame max-length split).
//!
//! Run: `cargo run --example stt_chunker`

use oggle_core::chunker::{Chunker, ChunkerConfig};
use oggle_core::vad::{SpectralVad, VadMode};

fn voiced_frame(frame_idx: usize, amp: f64) -> [i16; 320] {
    let mut f = [0i16; 320];
    for (i, s) in f.iter_mut().enumerate() {
        let t = (frame_idx * 320 + i) as f64 / 16_000.0;
        let v = 0.5 * (2.0 * std::f64::consts::PI * 300.0 * t).sin()
            + 0.35 * (2.0 * std::f64::consts::PI * 750.0 * t).sin()
            + 0.15 * (2.0 * std::f64::consts::PI * 1400.0 * t).sin();
        *s = (v * amp) as i16;
    }
    f
}

fn main() {
    let cfg = ChunkerConfig {
        min_segment_ms: 200,
        max_segment_ms: 2_000, // short max length to demonstrate quiet-frame splitting
        endpoint_silence_ms: 300,
        pre_roll_ms: 120,
        split_lookback_ms: 500,
        ..ChunkerConfig::default()
    };
    let mut chunker = Chunker::new(SpectralVad::new(VadMode::LowBitrate), cfg);
    let silence = [0i16; 320];

    let mut on_segment = |seg: oggle_core::chunker::Segment<'_>| {
        println!(
            "segment #{}: {:4} ms .. {:4} ms (len={:4} ms, {} samples, reason={:?})",
            seg.id,
            seg.start_48k / 48,
            seg.end_48k / 48,
            seg.duration_ms(),
            seg.samples_16k.len(),
            seg.reason
        );
    };

    // Timeline (20 ms/frame):
    //   0..20   silence (400 ms)
    //  20..60   utterance 1 (800 ms)
    //  60..90   silence (600 ms -> triggers Endpoint)
    //  90..220  long utterance 2 (2600 ms with a brief quiet dip at frame 175 -> MaxLength split)
    // 220..250  trailing silence (600 ms -> triggers Endpoint)
    for f in 0..250usize {
        let frame = if (20..60).contains(&f) {
            voiced_frame(f, 7_500.0)
        } else if (90..220).contains(&f) {
            let amp = if f == 175 { 500.0 } else { 7_500.0 };
            voiced_frame(f, amp)
        } else {
            silence
        };
        chunker.push_frame(&frame, &mut on_segment);
    }
    chunker.flush(&mut on_segment);
    println!("summary: {:?}", chunker.stats());
}
