//! Example: Resample 48 kHz audio to 16 kHz, encode to an RFC 7845 Ogg/Opus stream,
//! decode back, and verify exact sample count and SNR.
//!
//! Run: `cargo run --example file_roundtrip`

use std::io::Cursor;

use oggle_core::audio::{Channels, SampleRate, f32_to_i16};
use oggle_core::codec::{Application, EncoderConfig};
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};
use oggle_core::resample::Resampler;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Synthesize 1 second of 48 kHz mono 440 Hz tone.
    let src_48k: Vec<f32> = (0..48_000)
        .map(|i| (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin() as f32 * 0.4)
        .collect();

    // 2. Resample 48 kHz -> 16 kHz with the allocation-free polyphase resampler.
    let mut resampler = Resampler::new(48_000, 16_000, 1);
    let mut pcm_16k_f32 = Vec::with_capacity(resampler.output_len(src_48k.len() as u64) as usize);
    let mut scratch = [0.0f32; 1024];
    let mut pos = 0;
    while pos < src_48k.len() {
        let (ci, co) = resampler.process(&src_48k[pos..], &mut scratch);
        pos += ci;
        pcm_16k_f32.extend_from_slice(&scratch[..co]);
    }
    loop {
        let co = resampler.flush(&mut scratch);
        if co == 0 {
            break;
        }
        pcm_16k_f32.extend_from_slice(&scratch[..co]);
    }
    let mut pcm_16k = vec![0i16; pcm_16k_f32.len()];
    f32_to_i16(&pcm_16k_f32, &mut pcm_16k);

    // 3. Encode into an in-memory Ogg/Opus stream.
    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: SampleRate::Hz16000,
            channels: Channels::Mono,
            application: Application::Audio,
            bitrate_bps: Some(32_000),
            ..EncoderConfig::default()
        },
        vendor: "oggle-example".to_owned(),
        comments: vec!["TITLE=440Hz Tone".to_owned()],
        ..WriterConfig::default()
    };
    let mut writer = OggOpusWriter::new(Vec::new(), cfg)?;
    writer.write_i16(&pcm_16k)?;
    let ogg_bytes = writer.finish()?;

    // 4. Decode back at 16 kHz (pre_skip & end-granule trimming applied automatically).
    let mut reader = OggOpusReader::new(Cursor::new(&ogg_bytes), SampleRate::Hz16000)?;
    let decoded = reader.read_all_i16()?;

    // 5. Compute steady-state SNR (skipping 40 ms codec warm-up).
    let skip = 640;
    let sig: f64 = pcm_16k[skip..]
        .iter()
        .map(|&s| f64::from(s) * f64::from(s))
        .sum();
    let err: f64 = pcm_16k[skip..]
        .iter()
        .zip(&decoded[skip..])
        .map(|(&a, &b)| {
            let d = f64::from(a) - f64::from(b);
            d * d
        })
        .sum();
    let snr_db = 10.0 * (sig / err.max(1e-12)).log10();

    println!(
        "encoded {} samples -> {} Ogg/Opus bytes ({} pages, pre_skip={} ticks)",
        pcm_16k.len(),
        ogg_bytes.len(),
        reader.demux_stats().pages,
        reader.head().pre_skip
    );
    println!(
        "decoded {} samples (exact match: {}), SNR = {:.1} dB",
        decoded.len(),
        decoded.len() == pcm_16k.len(),
        snr_db
    );
    Ok(())
}
