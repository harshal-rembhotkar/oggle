//! `oggle` CLI: `encode`, `decode`, `record`, `play`, `chunk`, and `bench`.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use oggle_core::audio::{Channels, FrameDuration, SampleRate, f32_to_i16, i16_to_f32};
use oggle_core::chunker::{Chunker, ChunkerConfig, Segment, SegmentReason};
use oggle_core::clock::{Clock, VirtualClock};
use oggle_core::codec::{Decoder, EncoderConfig};
use oggle_core::file::{OggOpusReader, OggOpusWriter, WriterConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig, PopAction};
use oggle_core::metrics::{LatencySummary, PipelineMetrics};
use oggle_core::ogg::PagePolicy;
use oggle_core::packet::{decode_wire_packet, encode_wire_packet};
use oggle_core::resample::Resampler;
use oggle_core::ring::MAX_SLOT_BYTES;
use oggle_core::sim::{NetProfile, NetworkSim};
use oggle_core::stream::StreamEncoder;
use oggle_core::vad::{EnergyVad, SpectralVad, Vad, VadMode};
use oggle_transport::memory::MemoryTransport;
use oggle_transport::udp::UdpTransport;
use oggle_transport::ws::WsTransport;
use oggle_transport::{Transport, TransportError};

#[derive(Parser)]
#[command(name = "oggle", version, about = "Real-time Ogg/Opus voice pipeline")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum VadKind {
    Spectral,
    Energy,
}

#[derive(Clone, Copy, ValueEnum)]
enum BenchTransport {
    Sim,
    Memory,
    Udp,
    Ws,
}

#[derive(Clone, Copy, ValueEnum)]
enum SimProfileKind {
    Clean,
    Mobile,
}

#[derive(Subcommand)]
enum Command {
    /// Encode a WAV file to Ogg/Opus.
    Encode {
        input: PathBuf,
        output: PathBuf,
        #[arg(long)]
        rate: Option<u32>,
        #[arg(long, default_value_t = 24_000)]
        bitrate: u32,
        #[arg(long)]
        streaming: bool,
    },
    /// Decode an Ogg/Opus file to a 16-bit PCM WAV file.
    Decode {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value_t = 48_000)]
        rate: u32,
    },
    /// Record raw s16le PCM from stdin (or a synthetic test tone via --tone-hz) into Ogg/Opus.
    Record {
        /// Output Ogg/Opus file path.
        output: PathBuf,
        /// Sample rate in Hz (8000, 12000, 16000, 24000, 48000).
        #[arg(long, default_value_t = 16_000)]
        rate: u32,
        /// Channel count (1 or 2).
        #[arg(long, default_value_t = 1)]
        channels: usize,
        /// Target bitrate in bits/sec.
        #[arg(long, default_value_t = 24_000)]
        bitrate: u32,
        /// Maximum duration to record in milliseconds (required when using --tone-hz).
        #[arg(long)]
        duration_ms: Option<u64>,
        /// Generate a synthetic sine tone at this frequency (Hz) instead of reading stdin.
        #[arg(long)]
        tone_hz: Option<f64>,
    },
    /// Play (decode) an Ogg/Opus file to raw s16le PCM on stdout (or --out-wav).
    Play {
        /// Input Ogg/Opus file path.
        input: PathBuf,
        /// Output sample rate in Hz.
        #[arg(long, default_value_t = 16_000)]
        rate: u32,
        /// Optional WAV file destination instead of writing raw s16le PCM to stdout.
        #[arg(long)]
        out_wav: Option<PathBuf>,
        /// Pace output in real time (20 ms per frame).
        #[arg(long)]
        realtime: bool,
    },
    /// Segment an Ogg/Opus or WAV file into speech chunks for STT (WAV files + JSON manifest).
    Chunk {
        /// Input `.opus`/`.ogg` or `.wav` file.
        input: PathBuf,
        /// Directory to write `seg_XXXX.wav` files (omit to print manifest only).
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// VAD backend.
        #[arg(long, value_enum, default_value_t = VadKind::Spectral)]
        vad: VadKind,
        /// Maximum segment length in milliseconds before forced quiet-frame split.
        #[arg(long, default_value_t = 15_000)]
        max_ms: u32,
        /// Minimum segment length in milliseconds.
        #[arg(long, default_value_t = 240)]
        min_ms: u32,
        /// Trailing silence in milliseconds to endpoint a segment.
        #[arg(long, default_value_t = 400)]
        endpoint_ms: u32,
        /// Leading pre-roll in milliseconds.
        #[arg(long, default_value_t = 200)]
        pre_roll_ms: u32,
    },
    /// Run an end-to-end streaming benchmark and report p50/p95/p99 latency metrics.
    Bench {
        /// Transport mode.
        #[arg(long, value_enum, default_value_t = BenchTransport::Sim)]
        transport: BenchTransport,
        /// Number of 20 ms frames to stream.
        #[arg(long, default_value_t = 500)]
        frames: u32,
        /// PRNG seed for simulated network impairments.
        #[arg(long, default_value_t = 42)]
        seed: u64,
        /// Network profile for `--transport sim`.
        #[arg(long, value_enum, default_value_t = SimProfileKind::Mobile)]
        profile: SimProfileKind,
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
        Command::Record {
            output,
            rate,
            channels,
            bitrate,
            duration_ms,
            tone_hz,
        } => cmd_record(&output, rate, channels, bitrate, duration_ms, tone_hz),
        Command::Play {
            input,
            rate,
            out_wav,
            realtime,
        } => cmd_play(&input, rate, out_wav.as_deref(), realtime),
        Command::Chunk {
            input,
            out_dir,
            vad,
            max_ms,
            min_ms,
            endpoint_ms,
            pre_roll_ms,
        } => cmd_chunk(
            &input,
            out_dir.as_deref(),
            vad,
            max_ms,
            min_ms,
            endpoint_ms,
            pre_roll_ms,
        ),
        Command::Bench {
            transport,
            frames,
            seed,
            profile,
        } => cmd_bench(transport, frames, seed, profile),
    }
}

fn cmd_encode(
    input: &Path,
    output: &Path,
    rate: Option<u32>,
    bitrate: u32,
    streaming: bool,
) -> Result<()> {
    let (samples_i16, in_rate, channels) = read_wav_i16(input)?;
    let target_rate = match rate {
        Some(hz) => parse_rate(hz)?,
        None => SampleRate::from_hz(in_rate).unwrap_or(SampleRate::Hz48000),
    };
    let pcm = if in_rate != target_rate.hz() {
        resample_i16(&samples_i16, in_rate, target_rate.hz(), channels.count())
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
        input_sample_rate_hz: Some(in_rate),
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

fn cmd_decode(input: &Path, output: &Path, rate_hz: u32) -> Result<()> {
    let rate = parse_rate(rate_hz)?;
    let file = File::open(input).with_context(|| format!("failed to open {}", input.display()))?;
    let mut reader = OggOpusReader::new(BufReader::new(file), rate)?;
    let pcm = reader.read_all_i16()?;
    let ch = reader.channels().count();
    write_wav_i16(output, &pcm, rate.hz(), ch as u16)?;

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

fn cmd_record(
    output: &Path,
    rate_hz: u32,
    channels_n: usize,
    bitrate: u32,
    duration_ms: Option<u64>,
    tone_hz: Option<f64>,
) -> Result<()> {
    let rate = parse_rate(rate_hz)?;
    let channels = Channels::from_count(channels_n)
        .with_context(|| format!("unsupported channel count {channels_n} (use 1 or 2)"))?;
    let file =
        File::create(output).with_context(|| format!("failed to create {}", output.display()))?;
    let cfg = WriterConfig {
        encoder: EncoderConfig {
            sample_rate: rate,
            channels,
            bitrate_bps: Some(bitrate),
            ..EncoderConfig::default()
        },
        page_policy: PagePolicy::STREAMING,
        input_sample_rate_hz: Some(rate.hz()),
        ..WriterConfig::default()
    };
    let mut writer = OggOpusWriter::new(BufWriter::new(file), cfg)?;
    let frame_samples = FrameDuration::Ms20.samples(rate);
    let max_samples_per_ch = duration_ms.map(|ms| (ms * u64::from(rate.hz())) / 1000);
    let mut total_per_ch = 0u64;

    if let Some(freq) = tone_hz {
        if !freq.is_finite() || freq <= 0.0 {
            bail!("--tone-hz must be a finite positive frequency");
        }
        let target = max_samples_per_ch.unwrap_or(u64::from(rate.hz()));
        let mut buf = vec![0i16; frame_samples * channels.count()];
        while total_per_ch < target {
            let n = (target - total_per_ch).min(frame_samples as u64) as usize;
            for i in 0..n {
                let s_idx = total_per_ch + i as u64;
                let v = ((2.0 * std::f64::consts::PI * freq * s_idx as f64 / f64::from(rate.hz()))
                    .sin()
                    * 10_000.0) as i16;
                for c in 0..channels.count() {
                    buf[i * channels.count() + c] = v;
                }
            }
            writer.write_i16(&buf[..n * channels.count()])?;
            total_per_ch += n as u64;
        }
    } else {
        let mut stdin = io::stdin().lock();
        let sample_frame_bytes = channels.count() * 2;
        let frame_bytes = frame_samples * sample_frame_bytes;
        let mut raw = vec![0u8; frame_bytes];
        let mut pending = 0usize;
        let mut pcm = vec![0i16; frame_samples * channels.count()];
        loop {
            if let Some(limit) = max_samples_per_ch
                && total_per_ch >= limit
            {
                break;
            }
            let n_bytes = stdin.read(&mut raw[pending..])?;
            if n_bytes == 0 {
                break;
            }
            let total_bytes = pending + n_bytes;
            let usable = (total_bytes / sample_frame_bytes) * sample_frame_bytes;
            let mut frames_avail = usable / sample_frame_bytes;
            if let Some(limit) = max_samples_per_ch {
                frames_avail = frames_avail.min((limit - total_per_ch) as usize);
            }
            let samples = frames_avail * channels.count();
            for (i, sample) in pcm[..samples].iter_mut().enumerate() {
                *sample = i16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]);
            }
            if samples > 0 {
                writer.write_i16(&pcm[..samples])?;
                total_per_ch += frames_avail as u64;
            }
            pending = total_bytes - usable;
            if pending > 0 {
                raw.copy_within(usable..total_bytes, 0);
            }
        }
    }

    writer.finish()?;
    eprintln!(
        "recorded {:.2}s ({} Hz, {} ch) -> {}",
        total_per_ch as f64 / f64::from(rate.hz()),
        rate.hz(),
        channels.count(),
        output.display()
    );
    Ok(())
}

fn cmd_play(input: &Path, rate_hz: u32, out_wav: Option<&Path>, realtime: bool) -> Result<()> {
    let rate = parse_rate(rate_hz)?;
    let file = File::open(input).with_context(|| format!("failed to open {}", input.display()))?;
    let mut reader = OggOpusReader::new(BufReader::new(file), rate)?;
    let ch = reader.channels().count();
    let frame_len = FrameDuration::Ms20.samples(rate) * ch;
    let mut buf = vec![0i16; frame_len];
    let mut total_samples = 0usize;

    if let Some(wav_path) = out_wav {
        let mut all = Vec::new();
        loop {
            let n = reader.read_i16(&mut buf)?;
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
            if realtime {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        total_samples = all.len();
        write_wav_i16(wav_path, &all, rate.hz(), ch as u16)?;
    } else {
        let mut stdout = BufWriter::new(io::stdout().lock());
        let mut raw = vec![0u8; frame_len * 2];
        loop {
            let n = reader.read_i16(&mut buf)?;
            if n == 0 {
                break;
            }
            for (i, &s) in buf[..n].iter().enumerate() {
                raw[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
            }
            stdout.write_all(&raw[..n * 2])?;
            total_samples += n;
            if realtime {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        stdout.flush()?;
    }

    eprintln!(
        "played {:.2}s ({} Hz, {} ch, {} PLC)",
        (total_samples / ch) as f64 / f64::from(rate.hz()),
        rate.hz(),
        ch,
        reader.plc_frames()
    );
    Ok(())
}

fn cmd_chunk(
    input: &Path,
    out_dir: Option<&Path>,
    vad_kind: VadKind,
    max_ms: u32,
    min_ms: u32,
    endpoint_ms: u32,
    pre_roll_ms: u32,
) -> Result<()> {
    let mono_16k = load_mono_16k(input)?;
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create output directory {}", dir.display()))?;
    }
    let cfg = ChunkerConfig {
        min_segment_ms: min_ms,
        max_segment_ms: max_ms,
        endpoint_silence_ms: endpoint_ms,
        pre_roll_ms,
        ..ChunkerConfig::default()
    };

    let mut manifest = Vec::new();
    match vad_kind {
        VadKind::Spectral => run_chunker(
            SpectralVad::new(VadMode::LowBitrate),
            cfg,
            &mono_16k,
            out_dir,
            &mut manifest,
        )?,
        VadKind::Energy => {
            run_chunker(EnergyVad::default(), cfg, &mono_16k, out_dir, &mut manifest)?
        }
    }

    println!("[");
    for (i, line) in manifest.iter().enumerate() {
        let comma = if i + 1 < manifest.len() { "," } else { "" };
        println!("  {line}{comma}");
    }
    println!("]");
    Ok(())
}

fn run_chunker<V: Vad>(
    vad: V,
    cfg: ChunkerConfig,
    mono_16k: &[i16],
    out_dir: Option<&Path>,
    manifest: &mut Vec<String>,
) -> Result<()> {
    let mut chunker = Chunker::new(vad, cfg);
    let mut err: Option<anyhow::Error> = None;
    let mut on_seg = |seg: Segment<'_>| {
        if err.is_some() {
            return;
        }
        let reason = match seg.reason {
            SegmentReason::Endpoint => "endpoint",
            SegmentReason::MaxLength => "max_length",
            SegmentReason::Flush => "flush",
        };
        let file_field = if let Some(dir) = out_dir {
            let p = dir.join(format!("seg_{:04}.wav", seg.id));
            if let Err(e) = write_wav_i16(&p, seg.samples_16k, 16_000, 1) {
                err = Some(e);
                return;
            }
            format!(", \"file\": \"{}\"", escape_json_str(&p.to_string_lossy()))
        } else {
            String::new()
        };
        manifest.push(format!(
            "{{\"id\": {}, \"start_ms\": {}, \"end_ms\": {}, \"duration_ms\": {}, \"samples\": {}, \"reason\": \"{}\"{}}}",
            seg.id,
            seg.start_48k / 48,
            seg.end_48k / 48,
            seg.duration_ms(),
            seg.samples_16k.len(),
            reason,
            file_field
        ));
    };
    chunker.push_samples(mono_16k, &mut on_seg);
    chunker.flush(&mut on_seg);
    if let Some(e) = err {
        return Err(e);
    }
    eprintln!(
        "chunked {:.2}s -> {} segments ({} endpoints, {} max-len splits)",
        mono_16k.len() as f64 / 16_000.0,
        chunker.stats().segments_emitted,
        chunker.stats().endpoints,
        chunker.stats().max_length_splits,
    );
    Ok(())
}

fn cmd_bench(
    transport: BenchTransport,
    frames: u32,
    seed: u64,
    profile_kind: SimProfileKind,
) -> Result<()> {
    let mut metrics = PipelineMetrics::default();
    match transport {
        BenchTransport::Sim => {
            let profile = match profile_kind {
                SimProfileKind::Clean => NetProfile::clean(),
                SimProfileKind::Mobile => NetProfile::choppy_mobile(),
            };
            bench_sim(frames, seed, profile, &mut metrics)?;
        }
        BenchTransport::Memory => {
            let (a, b) = MemoryTransport::pair(64);
            bench_live_transport("memory", frames, a, b, &mut metrics)?;
        }
        BenchTransport::Udp => {
            let s1 = UdpSocket::bind("127.0.0.1:0")?;
            let s2 = UdpSocket::bind("127.0.0.1:0")?;
            let a_addr = s1.local_addr()?;
            let b_addr = s2.local_addr()?;
            drop(s1);
            drop(s2);
            let a = UdpTransport::connect(a_addr, b_addr)?;
            let b = UdpTransport::connect(b_addr, a_addr)?;
            bench_live_transport("udp", frames, a, b, &mut metrics)?;
        }
        BenchTransport::Ws => {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let srv_handle = std::thread::spawn(move || -> Result<WsTransport> {
                let (tcp, _) = listener.accept()?;
                Ok(WsTransport::accept(tcp)?)
            });
            let client = WsTransport::connect(addr, "/bench")?;
            let server = srv_handle
                .join()
                .map_err(|_| anyhow::anyhow!("ws server thread panicked"))??;
            bench_live_transport("ws", frames, client, server, &mut metrics)?;
        }
    }

    print_latency("encode", metrics.encode.summary());
    print_latency("decode", metrics.decode.summary());
    print_latency("end_to_end", metrics.end_to_end.summary());
    Ok(())
}

fn bench_sim(
    frames: u32,
    seed: u64,
    profile: NetProfile,
    metrics: &mut PipelineMetrics,
) -> Result<()> {
    let mut clock = VirtualClock::new(0);
    let mut sim = NetworkSim::new(seed, profile);
    let mut enc = StreamEncoder::new(EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        inband_fec: true,
        packet_loss_perc: 10,
        ..EncoderConfig::default()
    })?;
    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
    let mut chunker = Chunker::new(
        SpectralVad::new(VadMode::LowBitrate),
        ChunkerConfig::default(),
    );
    let mut pcm_scratch = vec![0i16; dec.max_frame_len()];
    let mut send_times = vec![0u64; frames as usize];

    for tick in 0..(frames + 20) {
        let now = clock.now_us();
        if tick < frames {
            let frame_pcm = synth_speech_frame(tick as usize);
            send_times[tick as usize] = now;
            let t0 = Instant::now();
            enc.push_pcm(&frame_pcm, |pkt| {
                sim.send(
                    now,
                    pkt.header.seq,
                    pkt.header.timestamp_48k,
                    pkt.header.flags,
                    pkt.data,
                );
            })?;
            metrics.encode.record_us(t0.elapsed().as_micros() as u64);
        }
        sim.deliver(now, |p| {
            jb.push(p.seq, p.timestamp_48k, p.flags, &p.payload, p.deliver_at_us);
        });
        let t_dec = Instant::now();
        let produced = match jb.pop(now) {
            PopAction::Buffering => 0,
            PopAction::Packet { seq, data, .. } => {
                if (seq as usize) < send_times.len() {
                    metrics
                        .end_to_end
                        .record_us(now.saturating_sub(send_times[seq as usize]));
                }
                dec.decode(Some(data), &mut pcm_scratch)?
            }
            PopAction::Fec { next_data, .. } => {
                dec.decode_fec(next_data, &mut pcm_scratch[..320])?
            }
            PopAction::Plc { .. } | PopAction::Expand => {
                dec.decode(None, &mut pcm_scratch[..320])?
            }
        };
        if produced > 0 {
            metrics.decode.record_us(t_dec.elapsed().as_micros() as u64);
            chunker.push_samples(&pcm_scratch[..produced], |_| {});
        }
        clock.advance_us(20_000);
    }
    chunker.flush(|_| {});
    let jst = jb.stats();
    println!(
        "sim(seed={seed}): sent={} played={} plc={} fec={} dup={} late={} target_depth={}f segments={}",
        sim.stats().sent,
        jst.played,
        jst.plc_frames,
        jst.fec_frames,
        jst.duplicates,
        jst.late,
        jst.target_depth_frames,
        chunker.stats().segments_emitted
    );
    Ok(())
}

fn bench_live_transport<T1: Transport, T2: Transport>(
    label: &str,
    frames: u32,
    mut tx: T1,
    mut rx: T2,
    metrics: &mut PipelineMetrics,
) -> Result<()> {
    let mut enc = StreamEncoder::new(EncoderConfig::default())?;
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
    let mut wire = [0u8; MAX_SLOT_BYTES];
    let mut recv_buf = [0u8; MAX_SLOT_BYTES];
    let mut pcm_scratch = vec![0i16; dec.max_frame_len()];
    let mut decoded_count = 0u32;

    for i in 0..frames {
        let frame_pcm = synth_speech_frame(i as usize);
        let t_start = Instant::now();
        let mut wire_len = 0usize;
        enc.push_pcm(&frame_pcm, |pkt| {
            wire_len = encode_wire_packet(pkt.header, pkt.data, &mut wire).unwrap_or(0);
        })?;
        metrics
            .encode
            .record_us(t_start.elapsed().as_micros() as u64);

        loop {
            match tx.send(&wire[..wire_len]) {
                Ok(_) => break,
                Err(TransportError::WouldBlock) => std::thread::yield_now(),
                Err(e) => return Err(e.into()),
            }
        }
        let n = loop {
            match rx.recv(&mut recv_buf) {
                Ok(Some(n)) => break n,
                Ok(None) => std::thread::yield_now(),
                Err(e) => return Err(e.into()),
            }
        };
        let t_dec = Instant::now();
        let (_hdr, payload) = decode_wire_packet(&recv_buf[..n])?;
        let _ = dec.decode(Some(payload), &mut pcm_scratch)?;
        metrics.decode.record_us(t_dec.elapsed().as_micros() as u64);
        metrics
            .end_to_end
            .record_us(t_start.elapsed().as_micros() as u64);
        decoded_count += 1;
    }
    println!("transport({label}): frames={decoded_count}");
    Ok(())
}

fn print_latency(name: &str, s: LatencySummary) {
    println!(
        "{name:10}: count={:4} min={:6}us p50={:6}us p95={:6}us p99={:6}us max={:6}us mean={:.1}us",
        s.count, s.min_us, s.p50_us, s.p95_us, s.p99_us, s.max_us, s.mean_us
    );
}

fn synth_speech_frame(frame_idx: usize) -> [i16; 320] {
    // Alternates 40 frames (800 ms) of voiced tone and 25 frames (500 ms) of silence.
    let active = (frame_idx % 65) < 40;
    let mut f = [0i16; 320];
    if active {
        for (i, s) in f.iter_mut().enumerate() {
            let t = (frame_idx * 320 + i) as f64 / 16_000.0;
            let v = 0.5 * (2.0 * std::f64::consts::PI * 300.0 * t).sin()
                + 0.3 * (2.0 * std::f64::consts::PI * 800.0 * t).sin();
            *s = (v * 7000.0) as i16;
        }
    }
    f
}

fn load_mono_16k(path: &Path) -> Result<Vec<i16>> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "wav" {
        let (pcm, rate, channels) = read_wav_i16(path)?;
        let mono = downmix_mono(&pcm, channels.count());
        if rate != 16_000 {
            Ok(resample_i16(&mono, rate, 16_000, 1))
        } else {
            Ok(mono)
        }
    } else {
        let file =
            File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
        let mut reader = OggOpusReader::new(BufReader::new(file), SampleRate::Hz16000)?;
        let pcm = reader.read_all_i16()?;
        Ok(downmix_mono(&pcm, reader.channels().count()))
    }
}

fn downmix_mono(pcm: &[i16], channels: usize) -> Vec<i16> {
    if channels <= 1 {
        return pcm.to_vec();
    }
    pcm.chunks_exact(channels)
        .map(|c| {
            let sum: i32 = c.iter().map(|&s| i32::from(s)).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

fn read_wav_i16(path: &Path) -> Result<(Vec<i16>, u32, Channels)> {
    let mut wav = hound::WavReader::open(path)
        .with_context(|| format!("failed to open WAV {}", path.display()))?;
    let spec = wav.spec();
    if spec.sample_rate == 0 {
        bail!("invalid WAV sample rate 0 Hz");
    }
    let channels = Channels::from_count(spec.channels as usize)
        .with_context(|| format!("unsupported channel count {}", spec.channels))?;
    let samples = match (spec.sample_format, spec.bits_per_sample) {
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
    Ok((samples, spec.sample_rate, channels))
}

fn write_wav_i16(path: &Path, pcm: &[i16], rate_hz: u32, channels: u16) -> Result<()> {
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate_hz,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(path, spec)
        .with_context(|| format!("failed to create WAV {}", path.display()))?;
    for &s in pcm {
        wav.write_sample(s)?;
    }
    wav.finalize()?;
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

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_string_escaping_handles_backslashes_quotes_and_controls() {
        assert_eq!(
            escape_json_str(r#"C:\dir\"seg_0000".wav"#),
            r#"C:\\dir\\\"seg_0000\".wav"#
        );
        assert_eq!(escape_json_str("a\nb\t\x01"), "a\\nb\\t\\u0001");
    }
}
