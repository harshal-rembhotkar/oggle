//! `oggle` CLI — Milestone 1: `encode` and `decode` (WAV ⇄ Ogg/Opus).

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use oggle_core::audio::{Channels, SampleRate, f32_to_i16, i16_to_f32};
use oggle_core::codec::EncoderConfig;
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};
use oggle_core::ogg::PagePolicy;
use oggle_core::resample::Resampler;

#[derive(Parser)]
#[command(name = "oggle", version, about = "Real-time Ogg/Opus voice pipeline")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Encode a WAV file to Ogg/Opus.
    Encode {
        /// Input WAV path (16-bit PCM or 32-bit float, mono or stereo).
        input: PathBuf,
        /// Output Ogg/Opus path.
        output: PathBuf,
        /// Opus sample rate in Hz (8000, 12000, 16000, 24000, 48000). Defaults to input rate
        /// if supported, otherwise 48000.
        #[arg(long)]
        rate: Option<u32>,
        /// Target bitrate in bits/sec.
        #[arg(long, default_value_t = 24_000)]
        bitrate: u32,
        /// Emit one packet per Ogg page (low-latency streaming layout).
        #[arg(long)]
        streaming: bool,
    },
    /// Decode an Ogg/Opus file to a 16-bit PCM WAV file.
    Decode {
        /// Input Ogg/Opus path.
        input: PathBuf,
        /// Output WAV path.
        output: PathBuf,
        /// Output sample rate in Hz (8000, 12000, 16000, 24000, 48000).
        #[arg(long, default_value_t = 48_000)]
        rate: u32,
    },
}

fn parse_rate(hz: u32) -> Result<SampleRate> {
    SampleRate::from_hz(hz).with_context(|| {
        format!("unsupported Opus sample rate {hz} Hz (use 8000, 12000, 16000, 24000, or 48000)")
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Encode {
            input,
            output,
            rate,
            bitrate,
            streaming,
        } => cmd_encode(&input, &output, rate, bitrate, streaming),
        Command::Decode {
            input,
            output,
            rate,
        } => cmd_decode(&input, &output, rate),
    }
}

fn cmd_encode(
    input: &PathBuf,
    output: &PathBuf,
    rate: Option<u32>,
    bitrate: u32,
    streaming: bool,
) -> Result<()> {
    let mut wav = hound::WavReader::open(input)
        .with_context(|| format!("failed to open WAV {}", input.display()))?;
    let spec = wav.spec();
    let channels = Channels::from_count(spec.channels as usize)
        .with_context(|| format!("unsupported channel count {}", spec.channels))?;
    let target_rate = match rate {
        Some(hz) => parse_rate(hz)?,
        None => SampleRate::from_hz(spec.sample_rate).unwrap_or(SampleRate::Hz48000),
    };

    let samples_i16: Vec<i16> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => wav
            .samples::<i16>()
            .collect::<std::result::Result<_, _>>()
            .context("failed to read 16-bit WAV samples")?,
        (hound::SampleFormat::Float, 32) => {
            let f: Vec<f32> = wav
                .samples::<f32>()
                .collect::<std::result::Result<_, _>>()
                .context("failed to read 32-bit float WAV samples")?;
            let mut out = vec![0i16; f.len()];
            f32_to_i16(&f, &mut out);
            out
        }
        (fmt, bits) => bail!("unsupported WAV format: {fmt:?} {bits}-bit"),
    };

    let pcm = if spec.sample_rate != target_rate.hz() {
        resample_i16(
            &samples_i16,
            spec.sample_rate,
            target_rate.hz(),
            channels.count(),
        )
    } else {
        samples_i16
    };

    let file =
        File::create(output).with_context(|| format!("failed to create {}", output.display()))?;
    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: target_rate,
            channels,
            bitrate_bps: Some(bitrate),
            ..EncoderConfig::default()
        },
        page_policy: if streaming {
            PagePolicy::STREAMING
        } else {
            PagePolicy::FILE
        },
        input_sample_rate_hz: Some(spec.sample_rate),
        ..WriterConfig::default()
    };
    let mut writer = OggOpusWriter::new(BufWriter::new(file), cfg)?;
    writer.write_i16(&pcm)?;
    writer.finish()?;

    let secs = (pcm.len() / channels.count()) as f64 / f64::from(target_rate.hz());
    eprintln!(
        "encoded {:.2}s ({} Hz, {} ch, {} bps) -> {}",
        secs,
        target_rate.hz(),
        channels.count(),
        bitrate,
        output.display()
    );
    Ok(())
}

fn cmd_decode(input: &PathBuf, output: &PathBuf, rate_hz: u32) -> Result<()> {
    let rate = parse_rate(rate_hz)?;
    let file = File::open(input).with_context(|| format!("failed to open {}", input.display()))?;
    let mut reader = OggOpusReader::new(BufReader::new(file), rate)?;
    let pcm = reader.read_all_i16()?;
    let ch = reader.channels().count();

    let spec = hound::WavSpec {
        channels: ch as u16,
        sample_rate: rate.hz(),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(output, spec)
        .with_context(|| format!("failed to create WAV {}", output.display()))?;
    for &s in &pcm {
        wav.write_sample(s)?;
    }
    wav.finalize()?;

    let secs = (pcm.len() / ch) as f64 / f64::from(rate.hz());
    let stats = reader.demux_stats();
    eprintln!(
        "decoded {:.2}s ({} Hz, {} ch, {} pages, {} packets, {} PLC) -> {}",
        secs,
        rate.hz(),
        ch,
        stats.pages,
        stats.packets,
        reader.plc_frames(),
        output.display()
    );
    Ok(())
}

fn resample_i16(input: &[i16], from_hz: u32, to_hz: u32, channels: usize) -> Vec<i16> {
    let mut in_f = vec![0.0f32; input.len()];
    i16_to_f32(input, &mut in_f);
    let mut r = Resampler::new(from_hz, to_hz, channels);
    let mut out_f =
        Vec::with_capacity(r.output_len((input.len() / channels) as u64) as usize * channels);
    let mut buf = vec![0.0f32; 4096 * channels];
    let mut pos = 0;
    while pos < in_f.len() {
        let (ci, co) = r.process(&in_f[pos..], &mut buf);
        pos += ci * channels;
        out_f.extend_from_slice(&buf[..co * channels]);
    }
    loop {
        let co = r.flush(&mut buf);
        if co == 0 {
            break;
        }
        out_f.extend_from_slice(&buf[..co * channels]);
    }
    let mut out_i16 = vec![0i16; out_f.len()];
    f32_to_i16(&out_f, &mut out_i16);
    out_i16
}
