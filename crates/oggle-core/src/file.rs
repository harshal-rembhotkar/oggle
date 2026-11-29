//! High-level Ogg/Opus file writer and reader (RFC 7845).
//!
//! Handles framing into Opus frames, `OpusHead` / `OpusTags` headers, `pre_skip`
//! (encoder lookahead), 48 kHz granule positions, and end-of-stream trimming.

use std::io::{Read, Write};

use crate::audio::{Channels, FrameDuration, MAX_OPUS_PACKET, SampleRate};
use crate::codec::{CodecError, Decoder, Encoder, EncoderConfig};
use crate::ogg::{DemuxConfig, DemuxStats, Demuxer, Muxer, OggError, PagePolicy};
use crate::opus::{OpusHead, OpusHeadError, OpusTags};

/// Errors from [`OggOpusWriter`] and [`OggOpusReader`].
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// I/O failure on the underlying reader or writer.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Ogg container error.
    #[error("Ogg error: {0}")]
    Ogg(#[from] OggError),
    /// Opus header error.
    #[error("Opus header error: {0}")]
    Header(#[from] OpusHeadError),
    /// Codec error.
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    /// Input PCM slice length was not a multiple of the channel count.
    #[error("PCM length {len} is not a multiple of {channels} channels")]
    UnalignedPcm {
        /// Slice length.
        len: usize,
        /// Channel count.
        channels: usize,
    },
    /// Stream ended before `OpusHead` and `OpusTags` were read.
    #[error("stream ended before Opus headers completed")]
    MissingHeaders,
    /// Mapping family or channel count is not supported (only family 0, mono/stereo).
    #[error("unsupported channel mapping family {family} ({channels} channels)")]
    UnsupportedMapping {
        /// Channel mapping family from `OpusHead`.
        family: u8,
        /// Channel count from `OpusHead`.
        channels: u8,
    },
}

/// Configuration for [`OggOpusWriter`].
#[derive(Clone, Debug)]
pub struct WriterConfig {
    /// Opus encoder settings.
    pub encoder: EncoderConfig,
    /// Ogg logical bitstream serial number.
    pub serial: u32,
    /// Ogg page flush policy.
    pub page_policy: PagePolicy,
    /// Original input sample rate recorded in `OpusHead` (informational; defaults to encoder rate).
    pub input_sample_rate_hz: Option<u32>,
    /// Vendor string for `OpusTags` (defaults to `"oggle"`).
    pub vendor: String,
    /// User comments for `OpusTags` (e.g. `"ENCODER=oggle"`).
    pub comments: Vec<String>,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            encoder: EncoderConfig::default(),
            serial: 1,
            page_policy: PagePolicy::FILE,
            input_sample_rate_hz: None,
            vendor: "oggle".to_owned(),
            comments: Vec::new(),
        }
    }
}

/// Writes PCM audio into an RFC 7845 Ogg/Opus stream.
#[derive(Debug)]
pub struct OggOpusWriter<W: Write> {
    writer: W,
    encoder: Encoder,
    muxer: Muxer,
    channels: usize,
    rate: SampleRate,
    frame_samples: usize,
    frame_ticks_48k: u64,
    pre_skip_48k: u64,
    frame_buf: Vec<i16>,
    frame_fill: usize,
    pkt_buf: [u8; MAX_OPUS_PACKET],
    samples_in_per_ch: u64,
    frames_encoded: u64,
    finished: bool,
}

impl<W: Write> OggOpusWriter<W> {
    /// Creates a writer and immediately emits the `OpusHead` and `OpusTags` header pages.
    pub fn new(mut writer: W, cfg: WriterConfig) -> Result<Self, FileError> {
        let encoder = Encoder::new(cfg.encoder)?;
        let mut muxer = Muxer::new(cfg.serial, cfg.page_policy);
        let rate = cfg.encoder.sample_rate;
        let channels = cfg.encoder.channels.count();
        let pre_skip = encoder.pre_skip_48k();
        let head = OpusHead::new(
            channels as u8,
            pre_skip,
            cfg.input_sample_rate_hz.unwrap_or_else(|| rate.hz()),
        );
        let tags = OpusTags {
            vendor: cfg.vendor,
            comments: cfg.comments,
        };
        muxer.write_header_packet(&head.to_bytes(), &mut writer)?;
        muxer.write_header_packet(&tags.to_bytes(), &mut writer)?;
        let frame_len = encoder.frame_len();
        Ok(Self {
            writer,
            encoder,
            muxer,
            channels,
            rate,
            frame_samples: frame_len / channels,
            frame_ticks_48k: cfg.encoder.frame.ticks_48k(),
            pre_skip_48k: u64::from(pre_skip),
            frame_buf: vec![0i16; frame_len],
            frame_fill: 0,
            pkt_buf: [0u8; MAX_OPUS_PACKET],
            samples_in_per_ch: 0,
            frames_encoded: 0,
            finished: false,
        })
    }

    /// Encoder lookahead written as `OpusHead::pre_skip` (48 kHz ticks).
    pub fn pre_skip_48k(&self) -> u16 {
        self.pre_skip_48k as u16
    }

    /// Writes interleaved `i16` PCM samples.
    pub fn write_i16(&mut self, pcm: &[i16]) -> Result<(), FileError> {
        if self.finished {
            return Err(OggError::StreamEnded.into());
        }
        if pcm.len() % self.channels != 0 {
            return Err(FileError::UnalignedPcm {
                len: pcm.len(),
                channels: self.channels,
            });
        }
        self.samples_in_per_ch += (pcm.len() / self.channels) as u64;
        let mut off = 0;
        let frame_len = self.frame_buf.len();
        while off < pcm.len() {
            let take = (frame_len - self.frame_fill).min(pcm.len() - off);
            self.frame_buf[self.frame_fill..self.frame_fill + take]
                .copy_from_slice(&pcm[off..off + take]);
            self.frame_fill += take;
            off += take;
            if self.frame_fill == frame_len {
                self.encode_current(None, false)?;
            }
        }
        Ok(())
    }

    /// Flushes encoder lookahead, pads the final frame, writes the EOS page with the
    /// exact end-trimming granule position, and returns the underlying writer.
    pub fn finish(mut self) -> Result<W, FileError> {
        if !self.finished {
            self.finish_inner()?;
        }
        Ok(self.writer)
    }

    fn finish_inner(&mut self) -> Result<(), FileError> {
        let lookahead = u64::from(self.encoder.lookahead());
        let total_to_feed = self.samples_in_per_ch + lookahead;
        let frames_needed = total_to_feed.div_ceil(self.frame_samples as u64).max(1);
        let target_granule = self.pre_skip_48k + self.rate.to_48k(self.samples_in_per_ch);

        if self.frames_encoded >= frames_needed {
            self.muxer.finish(&mut self.writer)?;
        } else {
            while self.frames_encoded < frames_needed {
                self.frame_buf[self.frame_fill..].fill(0);
                self.frame_fill = self.frame_buf.len();
                let is_last = self.frames_encoded + 1 == frames_needed;
                let granule = is_last.then_some(target_granule);
                self.encode_current(granule, is_last)?;
            }
        }
        self.writer.flush()?;
        self.finished = true;
        Ok(())
    }

    fn encode_current(
        &mut self,
        granule_override: Option<u64>,
        eos: bool,
    ) -> Result<(), FileError> {
        let n = self.encoder.encode(&self.frame_buf, &mut self.pkt_buf)?;
        self.frames_encoded += 1;
        self.frame_fill = 0;
        let granule = granule_override.unwrap_or(self.frames_encoded * self.frame_ticks_48k);
        self.muxer
            .write_packet(&self.pkt_buf[..n], granule, eos, &mut self.writer)?;
        Ok(())
    }
}

/// Reads an RFC 7845 Ogg/Opus stream into interleaved `i16` PCM.
///
/// Applies `OpusHead::pre_skip`, `OpusHead::output_gain_q8`, end-of-stream granule
/// trimming, and packet-loss concealment on page sequence gaps.
#[derive(Debug)]
pub struct OggOpusReader<R: Read> {
    source: PacketSource<R>,
    decoder: Decoder,
    head: OpusHead,
    tags: OpusTags,
    output_rate: SampleRate,
    channels: Channels,
    pcm_buf: Vec<i16>,
    pcm_pos: usize,
    pcm_end: usize,
    decoded_48k: u64,
    pre_skip_remaining_48k: u64,
    plc_frames: u64,
    stream_ended: bool,
}

#[derive(Debug)]
struct PacketSource<R: Read> {
    reader: R,
    demux: Demuxer,
    io_buf: Box<[u8]>,
    io_pos: usize,
    io_end: usize,
    eof: bool,
}

impl<R: Read> PacketSource<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            demux: Demuxer::new(DemuxConfig::default()),
            io_buf: vec![0u8; 8192].into_boxed_slice(),
            io_pos: 0,
            io_end: 0,
            eof: false,
        }
    }

    fn next_packet(&mut self) -> Result<Option<OwnedPacket>, FileError> {
        loop {
            if let Some(p) = self.demux.next_packet() {
                return Ok(Some(OwnedPacket {
                    data: p.data.to_vec(),
                    granule: p.granule,
                    eos: p.eos,
                    after_gap: p.after_gap,
                }));
            }
            if self.io_pos < self.io_end {
                let n = self.demux.feed(&self.io_buf[self.io_pos..self.io_end]);
                self.io_pos += n;
                if n > 0 {
                    continue;
                }
            }
            if self.eof {
                return Ok(None);
            }
            let n = self.reader.read(&mut self.io_buf)?;
            if n == 0 {
                self.eof = true;
                self.demux.finish_input();
            } else {
                self.io_pos = 0;
                self.io_end = n;
            }
        }
    }
}

impl<R: Read> OggOpusReader<R> {
    /// Opens an Ogg/Opus stream, parses `OpusHead` and `OpusTags`, and prepares decoding
    /// at `output_rate`.
    pub fn new(reader: R, output_rate: SampleRate) -> Result<Self, FileError> {
        let mut source = PacketSource::new(reader);

        let head_pkt = source.next_packet()?.ok_or(FileError::MissingHeaders)?;
        let head = OpusHead::parse(&head_pkt.data)?;
        if head.mapping_family != 0 {
            return Err(FileError::UnsupportedMapping {
                family: head.mapping_family,
                channels: head.channels,
            });
        }
        let channels =
            Channels::from_count(head.channels as usize).ok_or(FileError::UnsupportedMapping {
                family: head.mapping_family,
                channels: head.channels,
            })?;

        let tags_pkt = source.next_packet()?.ok_or(FileError::MissingHeaders)?;
        let tags = OpusTags::parse(&tags_pkt.data)?;

        let mut decoder = Decoder::new(output_rate, channels)?;
        if head.output_gain_q8 != 0 {
            decoder.set_gain_q8(head.output_gain_q8)?;
        }
        // Space for one PLC frame (20 ms) + one maximum-size Opus packet (120 ms).
        let plc_len = FrameDuration::Ms20.samples(output_rate) * channels.count();
        let max_len = decoder.max_frame_len();
        let pre_skip_remaining_48k = u64::from(head.pre_skip);
        Ok(Self {
            source,
            decoder,
            head,
            tags,
            output_rate,
            channels,
            pcm_buf: vec![0i16; plc_len + max_len],
            pcm_pos: 0,
            pcm_end: 0,
            decoded_48k: 0,
            pre_skip_remaining_48k,
            plc_frames: 0,
            stream_ended: false,
        })
    }

    /// Parsed `OpusHead`.
    pub fn head(&self) -> &OpusHead {
        &self.head
    }

    /// Parsed `OpusTags`.
    pub fn tags(&self) -> &OpusTags {
        &self.tags
    }

    /// Output sample rate.
    pub fn output_rate(&self) -> SampleRate {
        self.output_rate
    }

    /// Output channel layout.
    pub fn channels(&self) -> Channels {
        self.channels
    }

    /// Underlying demuxer statistics.
    pub fn demux_stats(&self) -> DemuxStats {
        self.source.demux.stats()
    }

    /// Number of 20 ms PLC frames synthesized due to page gaps.
    pub fn plc_frames(&self) -> u64 {
        self.plc_frames
    }

    /// Reads decoded interleaved `i16` samples into `out`.
    ///
    /// Returns the number of samples written (always a multiple of channel count), or `0`
    /// at end of stream.
    pub fn read_i16(&mut self, out: &mut [i16]) -> Result<usize, FileError> {
        let ch = self.channels.count();
        let usable = (out.len() / ch) * ch;
        if usable == 0 {
            return Ok(0);
        }
        let mut written = 0;
        while written < usable {
            if self.pcm_pos == self.pcm_end && !self.decode_next_packet()? {
                break;
            }
            let avail = self.pcm_end - self.pcm_pos;
            let take = avail.min(usable - written);
            out[written..written + take]
                .copy_from_slice(&self.pcm_buf[self.pcm_pos..self.pcm_pos + take]);
            self.pcm_pos += take;
            written += take;
        }
        Ok(written)
    }

    /// Convenience helper that decodes the entire stream into a `Vec<i16>`.
    pub fn read_all_i16(&mut self) -> Result<Vec<i16>, FileError> {
        let mut all = Vec::new();
        let mut buf = [0i16; 4096];
        loop {
            let n = self.read_i16(&mut buf)?;
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
        }
        Ok(all)
    }

    fn decode_next_packet(&mut self) -> Result<bool, FileError> {
        let ch = self.channels.count();
        loop {
            if self.stream_ended {
                return Ok(false);
            }
            let Some(pkt) = self.source.next_packet()? else {
                self.stream_ended = true;
                return Ok(false);
            };
            let mut produced_per_ch = 0usize;
            if pkt.after_gap {
                let plc_samples = FrameDuration::Ms20.samples(self.output_rate);
                let n = self
                    .decoder
                    .decode(None, &mut self.pcm_buf[..plc_samples * ch])?;
                produced_per_ch += n;
                self.plc_frames += 1;
            }
            let start = produced_per_ch * ch;
            let max = self.decoder.max_frame_len();
            let n = self
                .decoder
                .decode(Some(&pkt.data), &mut self.pcm_buf[start..start + max])?;
            produced_per_ch += n;

            let pkt_48k = self.output_rate.to_48k(produced_per_ch as u64);
            let span_end_48k = self.decoded_48k.saturating_add(pkt_48k);

            // Pre-skip is tracked independently of granule offsets (RFC 7845 §4.2).
            let skip_48k = self.pre_skip_remaining_48k.min(pkt_48k);
            self.pre_skip_remaining_48k -= skip_48k;
            let skip_per_ch = self.output_rate.from_48k(skip_48k) as usize;

            let mut end_per_ch = produced_per_ch;
            if pkt.eos {
                self.stream_ended = true;
                self.decoded_48k = span_end_48k;
                if let Some(g) = pkt.granule
                    && g < span_end_48k
                {
                    let excess_48k = span_end_48k - g;
                    let trim_per_ch = self.output_rate.from_48k(excess_48k) as usize;
                    end_per_ch = end_per_ch.saturating_sub(trim_per_ch);
                }
            } else {
                // Resync to each non-EOS page's granule so end-trimming stays accurate
                // across page-loss gaps and streams with non-zero initial granule offsets.
                self.decoded_48k = pkt.granule.unwrap_or(span_end_48k);
            }

            if end_per_ch > skip_per_ch {
                self.pcm_pos = skip_per_ch * ch;
                self.pcm_end = end_per_ch * ch;
                return Ok(true);
            }
        }
    }
}

struct OwnedPacket {
    data: Vec<u8>,
    granule: Option<u64>,
    eos: bool,
    after_gap: bool,
}
