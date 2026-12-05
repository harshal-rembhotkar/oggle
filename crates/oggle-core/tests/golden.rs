//! Golden Ogg container and Ogg/Opus decode tests.
//!
//! - `container_synthetic.ogg` is compared byte-for-byte (pure Ogg, portable).
//! - `tone_16k_mono.opus` and `tone_48k_stereo.opus` are real Ogg/Opus files verified by
//!   decoding and checking headers, exact sample count, and SNR against the known source.
//!
//! Regenerate deliberately with `UPDATE_GOLDEN=1 cargo test -p oggle-core --test golden`.

use std::io::Cursor;
use std::path::PathBuf;

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::{Application, EncoderConfig};
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};
use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy};

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn update_mode() -> bool {
    std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1" || v == "true")
}

fn build_container_golden() -> Vec<u8> {
    let mut mux = Muxer::new(0x0000_0001, PagePolicy::FILE);
    let mut out = Vec::new();
    mux.write_header_packet(b"SyntheticHead\x01\x00", &mut out)
        .unwrap();
    mux.write_header_packet(b"SyntheticTags\x00", &mut out)
        .unwrap();
    let sizes = [0usize, 10, 255, 256, 700, 17];
    for (i, &sz) in sizes.iter().enumerate() {
        let pkt: Vec<u8> = (0..sz).map(|j| ((i * 37 + j * 11) & 0xFF) as u8).collect();
        let eos = i == sizes.len() - 1;
        mux.write_packet(&pkt, (i as u64 + 1) * 960, eos, &mut out)
            .unwrap();
    }
    out
}

fn tone_i16(rate: SampleRate, channels: Channels, frames: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * channels.count());
    for i in 0..frames {
        let t = i as f64 / f64::from(rate.hz());
        let l = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 10_000.0).round() as i16;
        out.push(l);
        if channels == Channels::Stereo {
            let r = ((2.0 * std::f64::consts::PI * 660.0 * t).sin() * 8_000.0).round() as i16;
            out.push(r);
        }
    }
    out
}

fn snr_db(reference: &[i16], decoded: &[i16]) -> f64 {
    let sig: f64 = reference.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let err: f64 = reference
        .iter()
        .zip(decoded)
        .map(|(&a, &b)| {
            let d = f64::from(a) - f64::from(b);
            d * d
        })
        .sum();
    10.0 * (sig / err.max(1e-12)).log10()
}

fn build_opus_golden(rate: SampleRate, channels: Channels, frames: usize) -> Vec<u8> {
    let pcm = tone_i16(rate, channels, frames);
    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: rate,
            channels,
            application: Application::Audio,
            bitrate_bps: Some(48_000),
            ..EncoderConfig::default()
        },
        serial: 0x0661_E001,
        vendor: "oggle-golden".to_owned(),
        comments: vec!["TITLE=golden-tone".to_owned()],
        ..WriterConfig::default()
    };
    let mut w = OggOpusWriter::new(Vec::new(), cfg).unwrap();
    w.write_i16(&pcm).unwrap();
    w.finish().unwrap()
}

#[test]
fn container_golden_is_byte_exact() {
    let path = golden_dir().join("container_synthetic.ogg");
    let generated = build_container_golden();
    if update_mode() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&path, &generated).unwrap();
        return;
    }
    let committed = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    assert_eq!(generated, committed, "container golden bytes drifted");

    // Also verify it demuxes cleanly with zero skipped bytes.
    let mut d = Demuxer::new(DemuxConfig::default());
    let mut off = 0;
    let mut count = 0;
    while off < committed.len() {
        off += d.feed(&committed[off..]);
        while d.next_packet().is_some() {
            count += 1;
        }
    }
    assert_eq!(count, 8);
    assert_eq!(d.stats().bytes_skipped, 0);
}

#[test]
fn opus_golden_16k_mono_decodes_cleanly() {
    let frames = 8_050; // ~0.503 s
    let path = golden_dir().join("tone_16k_mono.opus");
    if update_mode() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(
            &path,
            build_opus_golden(SampleRate::Hz16000, Channels::Mono, frames),
        )
        .unwrap();
        return;
    }
    let committed = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    let mut r = OggOpusReader::new(Cursor::new(&committed), SampleRate::Hz16000).unwrap();
    assert_eq!(r.head().channels, 1);
    assert_eq!(r.head().input_sample_rate, 16_000);
    assert_eq!(r.tags().vendor, "oggle-golden");
    assert_eq!(r.tags().comments, vec!["TITLE=golden-tone"]);

    let decoded = r.read_all_i16().unwrap();
    let reference = tone_i16(SampleRate::Hz16000, Channels::Mono, frames);
    assert_eq!(decoded.len(), reference.len());
    let snr = snr_db(&reference[640..frames - 160], &decoded[640..frames - 160]);
    assert!(snr > 20.0, "golden 16k mono SNR too low: {snr:.1} dB");
    assert_eq!(r.demux_stats().bytes_skipped, 0);
}

#[test]
fn opus_golden_48k_stereo_decodes_cleanly() {
    let frames = 24_123; // ~0.503 s
    let path = golden_dir().join("tone_48k_stereo.opus");
    if update_mode() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(
            &path,
            build_opus_golden(SampleRate::Hz48000, Channels::Stereo, frames),
        )
        .unwrap();
        return;
    }
    let committed = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
            path.display()
        )
    });
    let mut r = OggOpusReader::new(Cursor::new(&committed), SampleRate::Hz48000).unwrap();
    assert_eq!(r.head().channels, 2);
    assert_eq!(r.head().input_sample_rate, 48_000);
    let decoded = r.read_all_i16().unwrap();
    let reference = tone_i16(SampleRate::Hz48000, Channels::Stereo, frames);
    assert_eq!(decoded.len(), reference.len());
    let skip = 1920 * 2;
    let tail = 480 * 2;
    let snr = snr_db(
        &reference[skip..reference.len() - tail],
        &decoded[skip..decoded.len() - tail],
    );
    assert!(snr > 20.0, "golden 48k stereo SNR too low: {snr:.1} dB");
    assert_eq!(r.demux_stats().bytes_skipped, 0);
}
