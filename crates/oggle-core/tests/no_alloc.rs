//! Enforces the real-time rule: zero heap allocations on the audio hot path (ADR-009).
//!
//! Register every new per-frame / per-packet API here.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use oggle_core::audio::{Channels, FrameDuration, MAX_OPUS_PACKET, SampleRate};
use oggle_core::chunker::{Chunker, ChunkerConfig};
use oggle_core::codec::{Decoder, Encoder, EncoderConfig};
use oggle_core::jitter::{JitterBuffer, JitterConfig};
use oggle_core::metrics::LatencyHistogram;
use oggle_core::ogg::{DemuxConfig, Demuxer, Muxer, PagePolicy, crc, parse_page};
use oggle_core::opus::packet_samples_48k;
use oggle_core::packet::{decode_wire_packet, encode_wire_packet};
use oggle_core::resample::Resampler;
use oggle_core::ring::{MAX_SLOT_BYTES, PacketFlags, PacketSlot, spsc_ring};
use oggle_core::stream::{StreamDecoder, StreamDecoderConfig, StreamEncoder};
use oggle_core::vad::{EnergyVad, SpectralVad, Vad, VadGate, VadGateConfig, VadMode};

struct CountingAlloc;

static ARMED: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: delegates to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: delegates to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ARMED.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: delegates to System allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn assert_no_alloc<F: FnOnce()>(label: &str, f: F) {
    ALLOCS.store(0, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    f();
    ARMED.store(false, Ordering::SeqCst);
    let count = ALLOCS.load(Ordering::SeqCst);
    assert_eq!(
        count, 0,
        "{label} performed {count} heap allocation(s) on the hot path"
    );
}

/// Fixed-capacity slice sink so `Muxer::write_packet` writes without allocating.
struct FixedSink<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FixedSink<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }
    fn reset(&mut self) {
        self.len = 0;
    }
    fn written(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Write for FixedSink<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
        self.len += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn hot_path_performs_zero_allocations() {
    // --- Construction (allocations allowed here) ---
    let mut enc = Encoder::new(EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        ..EncoderConfig::default()
    })
    .unwrap();
    let mut dec = Decoder::new(SampleRate::Hz16000, Channels::Mono).unwrap();
    let mut mux = Muxer::new(1, PagePolicy::STREAMING);
    let mut demux = Demuxer::new(DemuxConfig::default());
    let mut resampler = Resampler::new(48_000, 16_000, 1);

    let pcm_16k = [1000i16; FrameDuration::Ms20.samples(SampleRate::Hz16000)];
    let pcm_16k_f32 = [0.1f32; FrameDuration::Ms20.samples(SampleRate::Hz16000)];
    let pcm_48k_f32 = [0.1f32; FrameDuration::Ms20.samples(SampleRate::Hz48000)];
    let mut pkt_buf = [0u8; MAX_OPUS_PACKET];
    let mut dec_out = vec![0i16; dec.max_frame_len()];
    let mut dec_out_f32 = vec![0.0f32; dec.max_frame_len()];
    let mut resamp_out = [0.0f32; 960];
    let mut sink_storage = vec![0u8; 256 * 1024];
    let big_payload = vec![0xABu8; 70_000]; // spans 2 pages -> exercises demux assembly buffer

    // --- Hot path (zero allocations allowed) ---
    assert_no_alloc("codec + ogg + resample steady state", || {
        let mut sink = FixedSink::new(&mut sink_storage);

        for i in 1..=20u64 {
            // Resampler
            let (ci, _co) = resampler.process(&pcm_48k_f32, &mut resamp_out);
            assert_eq!(ci, pcm_48k_f32.len());

            // Opus encode (i16 and f32)
            let pkt_len = enc.encode(&pcm_16k, &mut pkt_buf).unwrap();
            let _ = enc.encode_f32(&pcm_16k_f32, &mut pkt_buf).unwrap();

            // TOC inspection & CRC
            assert_eq!(packet_samples_48k(&pkt_buf[..pkt_len]), Ok(960));
            let _ = crc::checksum(&pkt_buf[..pkt_len]);

            // Ogg mux
            sink.reset();
            mux.write_packet(&pkt_buf[..pkt_len], i * 960, false, &mut sink)
                .unwrap();

            // Zero-copy page parse
            let page_bytes = sink.written();
            let _ = parse_page(page_bytes);

            // Push-based demux (single-page zero-copy path)
            let fed = demux.feed(page_bytes);
            assert_eq!(fed, page_bytes.len());
            let pkt = demux.next_packet().unwrap();

            // Opus decode (i16, f32, and PLC)
            let n = dec.decode(Some(pkt.data), &mut dec_out).unwrap();
            assert_eq!(n, pcm_16k.len());
            let n_f = dec.decode_f32(Some(pkt.data), &mut dec_out_f32).unwrap();
            assert_eq!(n_f, pcm_16k.len());
            let n_plc = dec.decode(None, &mut dec_out[..pcm_16k.len()]).unwrap();
            assert_eq!(n_plc, pcm_16k.len());
        }

        // Multi-page packet assembly in Demuxer (uses preallocated `asm` buffer)
        sink.reset();
        mux.write_packet(&big_payload, 99_000, false, &mut sink)
            .unwrap();
        let page_bytes = sink.written();
        let mut off = 0;
        let mut got_big = false;
        while off < page_bytes.len() {
            off += demux.feed(&page_bytes[off..]);
            while let Some(p) = demux.next_packet() {
                if p.data.len() == big_payload.len() {
                    got_big = true;
                }
            }
        }
        assert!(got_big);

        // Resampler flush
        let _ = resampler.flush(&mut resamp_out);
    });
}

#[test]
fn streaming_and_spsc_hot_path_zero_allocations() {
    let mut senc = StreamEncoder::new(EncoderConfig {
        sample_rate: SampleRate::Hz16000,
        channels: Channels::Mono,
        ..EncoderConfig::default()
    })
    .unwrap();
    let mut sdec = StreamDecoder::new(StreamDecoderConfig::default()).unwrap();
    let (mut pkt_tx, mut pkt_rx) = spsc_ring::<PacketSlot>(8);
    let (mut pcm_tx, mut pcm_rx) = spsc_ring::<i16>(2048);

    let pcm_chunk = [500i16; 320];
    let mut wire_buf = [0u8; MAX_SLOT_BYTES];
    let mut out_pcm = [0i16; 640];

    assert_no_alloc("stream encoder/decoder + spsc + wire framing", || {
        for i in 0..20u64 {
            let rep = senc
                .push_pcm_to_ring(&pcm_chunk, i * 20_000, &mut pkt_tx)
                .unwrap();
            assert_eq!(rep.pushed, 1);

            let wire_len = pkt_rx
                .try_pop_with(|slot| {
                    let hdr = oggle_core::packet::PacketHeader {
                        seq: slot.seq,
                        timestamp_48k: slot.timestamp_48k,
                        flags: slot.flags,
                    };
                    encode_wire_packet(hdr, slot.payload(), &mut wire_buf).unwrap()
                })
                .unwrap();

            let (hdr, payload) = decode_wire_packet(&wire_buf[..wire_len]).unwrap();
            let pushed = sdec
                .decode_into_ring(hdr.seq, payload, &mut pcm_tx)
                .unwrap();
            assert_eq!(pushed, 320);

            let popped = pcm_rx.pop_slice(&mut out_pcm[..320]);
            assert_eq!(popped, 320);
        }
    });
}

#[test]
fn jitter_vad_chunker_metrics_zero_allocations() {
    let mut jb = JitterBuffer::new(JitterConfig::default());
    let mut energy = EnergyVad::default();
    let mut spectral = SpectralVad::new(VadMode::LowBitrate);
    let mut gate = VadGate::new(
        SpectralVad::new(VadMode::LowBitrate),
        VadGateConfig::default(),
    );
    let mut chunker = Chunker::new(
        EnergyVad::default(),
        ChunkerConfig {
            max_segment_ms: 400,
            endpoint_silence_ms: 100,
            pre_roll_ms: 60,
            split_lookback_ms: 100,
            ..ChunkerConfig::default()
        },
    );
    let mut hist = LatencyHistogram::new();

    let payload = [0x08u8; 64];
    let silence = [0i16; 320];
    let mut voiced = [0i16; 320];
    for (i, s) in voiced.iter_mut().enumerate() {
        *s = ((i as f32 * 0.25).sin() * 7000.0) as i16;
    }

    assert_no_alloc("jitter + vad + chunker + latency histogram", || {
        let mut segments = 0usize;
        for i in 0..50u32 {
            let now = u64::from(i) * 20_000;
            let _ = jb.push(i, u64::from(i) * 960, PacketFlags::default(), &payload, now);
            let _ = jb.pop(now);

            let frame = if (5..35).contains(&i) {
                &voiced
            } else {
                &silence
            };
            let _ = energy.speech_probability(frame);
            let _ = spectral.speech_probability(frame);
            let _ = gate.process(frame);
            gate.drain_pre_roll(|_| {});

            chunker.push_frame(frame, |_seg| {
                segments += 1;
            });
            hist.record_us(150 + u64::from(i) * 10);
        }
        chunker.flush(|_| {
            segments += 1;
        });
        assert!(segments >= 1);
        assert_eq!(hist.count(), 50);
    });
}
