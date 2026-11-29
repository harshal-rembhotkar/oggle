//! End-to-end Ogg/Opus file round-trip tests: SNR, exact sample count, alignment,
//! cross-rate decode, determinism, and PLC on dropped pages.

use std::io::Cursor;

use oggle_core::audio::{Channels, SampleRate};
use oggle_core::codec::{Application, EncoderConfig};
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};
use oggle_core::ogg::{PageParse, PagePolicy, parse_page};

fn sine_i16(rate: SampleRate, channels: Channels, frames: usize, freq_hz: f64) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * channels.count());
    for i in 0..frames {
        let phase = 2.0 * std::f64::consts::PI * freq_hz * i as f64 / f64::from(rate.hz());
        let l = (phase.sin() * 12_000.0).round() as i16;
        out.push(l);
        if channels == Channels::Stereo {
            let r = ((phase * 1.5).sin() * 10_000.0).round() as i16;
            out.push(r);
        }
    }
    out
}

fn snr_db(reference: &[i16], decoded: &[i16]) -> f64 {
    assert_eq!(reference.len(), decoded.len());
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

fn encode_bytes(pcm: &[i16], cfg: WriterConfig) -> Vec<u8> {
    let mut w = OggOpusWriter::new(Vec::new(), cfg).unwrap();
    // Feed in odd-sized chunks to exercise internal framing.
    for chunk in pcm.chunks(137 * 2) {
        w.write_i16(chunk).unwrap();
    }
    w.finish().unwrap()
}

#[test]
fn roundtrip_8k_16k_48k_exact_length_and_snr() {
    for rate in [SampleRate::Hz8000, SampleRate::Hz16000, SampleRate::Hz48000] {
        for channels in [Channels::Mono, Channels::Stereo] {
            // Non-frame-multiple length (~0.6 s + 73 samples) exercises pre-skip + end-trim.
            let frames = (rate.hz() as usize * 6 / 10) + 73;
            let input = sine_i16(rate, channels, frames, 440.0);
            let cfg = WriterConfig {
                encoder: EncoderConfig {
                    sample_rate: rate,
                    channels,
                    application: Application::Audio,
                    bitrate_bps: Some(64_000),
                    ..EncoderConfig::default()
                },
                ..WriterConfig::default()
            };
            let bytes = encode_bytes(&input, cfg);

            let mut reader = OggOpusReader::new(Cursor::new(&bytes), rate).unwrap();
            assert_eq!(reader.channels(), channels);
            assert_eq!(reader.head().channels, channels.count() as u8);
            assert!(reader.head().pre_skip > 0);
            let decoded = reader.read_all_i16().unwrap();

            assert_eq!(
                decoded.len(),
                input.len(),
                "exact sample count mismatch for {rate:?} {channels:?}"
            );
            // Skip initial codec convergence transient (40 ms) and end edge (10 ms).
            let skip = (rate.hz() as usize / 25) * channels.count();
            let tail = (rate.hz() as usize / 100) * channels.count();
            let snr = snr_db(
                &input[skip..input.len() - tail],
                &decoded[skip..decoded.len() - tail],
            );
            assert!(
                snr > 20.0,
                "SNR too low for {rate:?} {channels:?}: {snr:.1} dB"
            );
        }
    }
}

#[test]
fn roundtrip_empty_and_tiny_streams() {
    for frames in [0usize, 1, 17, 319, 320, 321] {
        let input = sine_i16(SampleRate::Hz16000, Channels::Mono, frames, 300.0);
        let cfg = WriterConfig::default();
        let mut w = OggOpusWriter::new(Vec::new(), cfg).unwrap();
        w.write_i16(&input).unwrap();
        let bytes = w.finish().unwrap();

        let mut r = OggOpusReader::new(Cursor::new(&bytes), SampleRate::Hz16000).unwrap();
        let out = r.read_all_i16().unwrap();
        assert_eq!(out.len(), input.len(), "frames={frames}");
    }
}

#[test]
fn cross_rate_decode_scales_sample_count() {
    let input = sine_i16(SampleRate::Hz48000, Channels::Mono, 24_000, 500.0); // 0.5 s
    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: SampleRate::Hz48000,
            ..EncoderConfig::default()
        },
        ..WriterConfig::default()
    };
    let bytes = encode_bytes(&input, cfg);

    for out_rate in [SampleRate::Hz8000, SampleRate::Hz16000, SampleRate::Hz48000] {
        let mut r = OggOpusReader::new(Cursor::new(&bytes), out_rate).unwrap();
        let out = r.read_all_i16().unwrap();
        assert_eq!(
            out.len(),
            out_rate.hz() as usize / 2,
            "out_rate={out_rate:?}"
        );
    }
}

#[test]
fn encoder_is_deterministic_within_process() {
    let input = sine_i16(SampleRate::Hz16000, Channels::Mono, 8_000, 440.0);
    let a = encode_bytes(&input, WriterConfig::default());
    let b = encode_bytes(&input, WriterConfig::default());
    assert_eq!(a, b);
}

#[test]
fn dropped_page_triggers_plc_without_error() {
    let input = sine_i16(SampleRate::Hz16000, Channels::Mono, 16_000, 440.0); // 1 s = 50 frames
    let cfg = WriterConfig {
        page_policy: PagePolicy::STREAMING,
        ..WriterConfig::default()
    };
    let bytes = encode_bytes(&input, cfg);

    // Split into pages and drop page #10 (an audio page in the middle).
    let mut off = 0;
    let mut pages = Vec::new();
    while off < bytes.len() {
        match parse_page(&bytes[off..]) {
            PageParse::Page(_, len) => {
                pages.push(&bytes[off..off + len]);
                off += len;
            }
            other => panic!("unexpected parse result: {other:?}"),
        }
    }
    assert!(pages.len() > 20);
    let mut damaged = Vec::new();
    for (i, p) in pages.iter().enumerate() {
        if i != 10 {
            damaged.extend_from_slice(p);
        }
    }

    let mut r = OggOpusReader::new(Cursor::new(&damaged), SampleRate::Hz16000).unwrap();
    let out = r.read_all_i16().unwrap();
    assert_eq!(r.demux_stats().sequence_gaps, 1);
    assert_eq!(r.plc_frames(), 1);
    assert_eq!(out.len(), input.len());
}

#[test]
fn dropped_multipacket_page_still_end_trims_accurately() {
    // 3.5 s + 73 samples with PagePolicy::FILE (~1 s/page -> 4 audio pages + 2 headers).
    let rate = SampleRate::Hz16000;
    let frames = 16_000 * 3 + 8_073;
    let input = sine_i16(rate, Channels::Mono, frames, 440.0);
    let bytes = encode_bytes(&input, WriterConfig::default());

    let mut off = 0;
    let mut pages = Vec::new();
    while off < bytes.len() {
        match parse_page(&bytes[off..]) {
            PageParse::Page(_, len) => {
                pages.push(&bytes[off..off + len]);
                off += len;
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(pages.len() >= 6, "expected headers + >=4 audio pages");
    // Drop the second audio page (index 3; 50 packets = 1 s). Page 4 resyncs `decoded_48k`
    // to its granule, so the final EOS page (page 5) still applies its exact end trim.
    let mut damaged = Vec::new();
    for (i, p) in pages.iter().enumerate() {
        if i != 3 {
            damaged.extend_from_slice(p);
        }
    }

    let mut r = OggOpusReader::new(Cursor::new(&damaged), rate).unwrap();
    let out = r.read_all_i16().unwrap();
    assert_eq!(r.demux_stats().sequence_gaps, 1);
    assert_eq!(r.plc_frames(), 1);
    let expected = frames - 16_000 + 320;
    assert_eq!(out.len(), expected);
}
