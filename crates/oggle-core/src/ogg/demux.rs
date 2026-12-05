//! Push-based Ogg demuxer with explicit back-pressure and fixed memory footprint.
//!
//! Callers loop [`Demuxer::feed`] followed by draining [`Demuxer::next_packet`], which works
//! identically for files, byte streams, WebSocket frames, and fuzz inputs without growing
//! memory with input size.

use super::page::{
    GRANULE_NONE, HEADER_LEN, MAX_PAGE_LEN, MAX_SEGMENTS, PageHeader, PageParse, parse_page,
};

/// Demuxer configuration.
#[derive(Clone, Debug)]
pub struct DemuxConfig {
    /// Largest packet that will be assembled; bigger packets are dropped and counted.
    /// Allocated once at construction.
    pub max_packet_size: usize,
    /// Only accept this serial. `None` locks onto the first stream seen.
    pub serial: Option<u32>,
}

impl Default for DemuxConfig {
    fn default() -> Self {
        Self {
            max_packet_size: 256 * 1024,
            serial: None,
        }
    }
}

/// Counters describing what the demuxer saw and repaired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DemuxStats {
    /// Valid pages of the selected stream.
    pub pages: u64,
    /// Packets returned.
    pub packets: u64,
    /// Bytes discarded while searching for a capture pattern or after a CRC failure.
    pub bytes_skipped: u64,
    /// Number of resynchronization events (runs of skipped bytes).
    pub resyncs: u64,
    /// Page sequence discontinuities.
    pub sequence_gaps: u64,
    /// Estimated number of missing pages across all gaps.
    pub pages_lost: u64,
    /// Partial packets discarded because their continuation was lost.
    pub partial_packets_dropped: u64,
    /// Packets dropped for exceeding `max_packet_size`.
    pub oversized_packets: u64,
    /// Valid pages belonging to other logical streams.
    pub foreign_pages: u64,
}

/// A demuxed packet. Borrows the demuxer until the next call.
#[derive(Clone, Copy, Debug)]
pub struct Packet<'a> {
    /// Packet payload.
    pub data: &'a [u8],
    /// Granule position of the page, present only on the last packet that ends on it
    /// (and only if the page carries a valid granule).
    pub granule: Option<u64>,
    /// This is the last packet that ends on its page.
    pub last_on_page: bool,
    /// Serial number of the logical stream.
    pub serial: u32,
    /// Sequence number of the page on which this packet ends.
    pub page_sequence: u32,
    /// Zero-based packet index within the logical stream.
    pub packet_no: u64,
    /// First packet of a beginning-of-stream page.
    pub bos: bool,
    /// Last packet of an end-of-stream page.
    pub eos: bool,
    /// One or more pages were lost (or corrupted) right before this packet.
    pub after_gap: bool,
}

#[derive(Clone, Copy, Debug)]
struct CurPage {
    /// Page length in bytes; the page occupies `buf[start..start + len]`.
    len: usize,
    header: PageHeader,
    nsegs: usize,
    /// Next lacing value to examine.
    seg_idx: usize,
    /// Offset of the next unread body byte, relative to the body start.
    body_pos: usize,
    /// Index of the last lacing value < 255 (the last packet ending here), if any.
    last_end_seg: Option<usize>,
    /// The page's leading continuation must be discarded (its head was lost).
    skip_leading: bool,
    /// No packet has been returned from this page yet.
    first_packet: bool,
}

/// Push-based Ogg demuxer with fixed memory.
///
/// ```text
/// loop { n = demux.feed(&bytes[off..]); off += n; while let Some(p) = demux.next_packet() { .. } }
/// ```
///
/// Packets contained in one page are returned zero-copy; packets spanning pages are
/// assembled into a preallocated buffer. Neither path allocates after construction.
#[derive(Debug)]
pub struct Demuxer {
    cfg: DemuxConfig,
    buf: Box<[u8]>,
    start: usize,
    end: usize,
    eof: bool,
    page: Option<CurPage>,
    asm: Vec<u8>,
    asm_active: bool,
    asm_discard: bool,
    serial: Option<u32>,
    expected_seq: Option<u32>,
    pending_gap: bool,
    in_skip_run: bool,
    eos_seen: bool,
    eos_granule: Option<u64>,
    packet_no: u64,
    stats: DemuxStats,
}

impl Demuxer {
    /// Creates a demuxer; allocates its page buffer and packet assembly buffer.
    pub fn new(cfg: DemuxConfig) -> Self {
        let max = cfg.max_packet_size;
        Self {
            serial: cfg.serial,
            cfg,
            buf: vec![0u8; 2 * MAX_PAGE_LEN].into_boxed_slice(),
            start: 0,
            end: 0,
            eof: false,
            page: None,
            asm: Vec::with_capacity(max),
            asm_active: false,
            asm_discard: false,
            expected_seq: None,
            pending_gap: false,
            in_skip_run: false,
            eos_seen: false,
            eos_granule: None,
            packet_no: 0,
            stats: DemuxStats::default(),
        }
    }

    /// Copies as much of `data` as fits into the internal buffer and returns the count.
    ///
    /// When this returns less than `data.len()`, drain packets with
    /// [`next_packet`](Self::next_packet) and feed the rest.
    pub fn feed(&mut self, data: &[u8]) -> usize {
        if self.start > 0 && self.buf.len() - self.end < data.len() {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        let n = data.len().min(self.buf.len() - self.end);
        self.buf[self.end..self.end + n].copy_from_slice(&data[..n]);
        self.end += n;
        n
    }

    /// Signals that no more input will arrive. Remaining bytes that look like the start
    /// of a page but can never complete are then skipped instead of awaited.
    pub fn finish_input(&mut self) {
        self.eof = true;
    }

    /// Bytes buffered but not yet consumed.
    pub fn buffered(&self) -> usize {
        self.end - self.start
    }

    /// Counters.
    pub fn stats(&self) -> DemuxStats {
        self.stats
    }

    /// Serial number of the stream currently being demuxed.
    pub fn serial(&self) -> Option<u32> {
        self.serial
    }

    /// Returns `true` if the current (or most recent) logical stream has reached an EOS
    /// page (including an empty EOS page carrying zero packets).
    pub fn eos_seen(&self) -> bool {
        self.eos_seen
    }

    /// Granule position of the most recent EOS page, if any and not [`GRANULE_NONE`].
    pub fn eos_granule(&self) -> Option<u64> {
        self.eos_granule
    }

    /// Clears all buffered data and stream state (e.g. after a seek), keeping buffers.
    pub fn reset(&mut self) {
        self.start = 0;
        self.end = 0;
        self.eof = false;
        self.page = None;
        self.asm.clear();
        self.asm_active = false;
        self.asm_discard = false;
        self.serial = self.cfg.serial;
        self.expected_seq = None;
        self.pending_gap = false;
        self.in_skip_run = false;
        self.eos_seen = false;
        self.eos_granule = None;
        self.packet_no = 0;
    }

    /// Returns the next complete packet, or `None` if more input is needed.
    pub fn next_packet(&mut self) -> Option<Packet<'_>> {
        loop {
            let Some(mut cur) = self.page else {
                if !self.load_page() {
                    return None;
                }
                continue;
            };

            if cur.seg_idx >= cur.nsegs {
                self.release_page(&cur);
                continue;
            }

            let body_base = self.start + HEADER_LEN + cur.nsegs;
            let table_base = self.start + HEADER_LEN;
            let span_start = cur.body_pos;
            let mut span_len = 0usize;
            let mut ended_at = None;
            while cur.seg_idx < cur.nsegs {
                let lace = self.buf[table_base + cur.seg_idx] as usize;
                span_len += lace;
                cur.seg_idx += 1;
                if lace < 255 {
                    ended_at = Some(cur.seg_idx - 1);
                    break;
                }
            }
            cur.body_pos += span_len;
            let abs = body_base + span_start..body_base + span_start + span_len;

            let Some(end_seg) = ended_at else {
                // Packet continues on the next page.
                if cur.skip_leading {
                    // Head of this packet was lost; the whole page is a fragment.
                } else {
                    self.append_partial(abs);
                }
                self.release_page(&cur);
                continue;
            };

            if cur.skip_leading {
                cur.skip_leading = false;
                self.page = Some(cur);
                continue;
            }

            let first_packet = cur.first_packet;
            cur.first_packet = false;
            let last = Some(end_seg) == cur.last_end_seg;
            let header = cur.header;
            if cur.seg_idx >= cur.nsegs {
                self.release_page(&cur);
            } else {
                self.page = Some(cur);
            }

            let data_range = if self.asm_active {
                self.append_partial(abs);
                self.asm_active = false;
                if self.asm_discard {
                    self.asm_discard = false;
                    continue;
                }
                None
            } else if span_len > self.cfg.max_packet_size {
                self.stats.oversized_packets += 1;
                continue;
            } else {
                Some(abs)
            };

            self.stats.packets += 1;
            let packet_no = self.packet_no;
            self.packet_no += 1;
            let granule = (last && header.granule != GRANULE_NONE).then_some(header.granule);
            let after_gap = std::mem::take(&mut self.pending_gap);
            let data: &[u8] = match data_range {
                Some(r) => &self.buf[r],
                None => &self.asm,
            };
            return Some(Packet {
                data,
                granule,
                last_on_page: last,
                serial: header.serial,
                page_sequence: header.sequence,
                packet_no,
                bos: header.flags.bos() && first_packet,
                eos: header.flags.eos() && last,
                after_gap,
            });
        }
    }

    /// Appends a fragment to the assembly buffer, enforcing the size cap.
    fn append_partial(&mut self, range: std::ops::Range<usize>) {
        if !self.asm_active {
            self.asm.clear();
            self.asm_active = true;
            self.asm_discard = false;
        }
        if self.asm_discard {
            return;
        }
        if self.asm.len() + range.len() > self.cfg.max_packet_size {
            self.stats.oversized_packets += 1;
            self.asm_discard = true;
            self.asm.clear();
            return;
        }
        // Within reserved capacity: never reallocates.
        self.asm.extend_from_slice(&self.buf[range]);
    }

    fn release_page(&mut self, cur: &CurPage) {
        if cur.header.flags.eos() {
            self.eos_seen = true;
            self.eos_granule = (cur.header.granule != GRANULE_NONE).then_some(cur.header.granule);
            // Allow a chained stream to follow; keep explicit serial filters.
            self.expected_seq = None;
            self.serial = self.cfg.serial;
        }
        self.start += cur.len;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
        self.page = None;
    }

    fn skip_bytes(&mut self, n: usize) {
        self.start += n;
        self.stats.bytes_skipped += n as u64;
        if !self.in_skip_run {
            self.in_skip_run = true;
            self.stats.resyncs += 1;
        }
    }

    /// Parses the next page into `self.page`. Returns `false` if more input is needed.
    fn load_page(&mut self) -> bool {
        loop {
            let (header, nsegs, len, last_end_seg) =
                match parse_page(&self.buf[self.start..self.end]) {
                    PageParse::NeedMore => {
                        if self.eof && self.start < self.end {
                            self.skip_bytes(1);
                            // Resume scanning from the next plausible capture pattern.
                            continue;
                        }
                        return false;
                    }
                    PageParse::Skip(n) => {
                        self.skip_bytes(n);
                        continue;
                    }
                    PageParse::Page(p, len) => {
                        let last_end_seg = p.segment_table.iter().rposition(|&l| l < 255);
                        (p.header, p.segment_table.len(), len, last_end_seg)
                    }
                };
            debug_assert!(nsegs <= MAX_SEGMENTS);
            self.in_skip_run = false;

            // Stream selection.
            match self.serial {
                Some(s) if s != header.serial => {
                    self.stats.foreign_pages += 1;
                    self.start += len;
                    continue;
                }
                Some(_) => {}
                None => self.serial = Some(header.serial),
            }
            self.stats.pages += 1;

            if header.flags.bos() {
                self.eos_seen = false;
                self.eos_granule = None;
            }

            let mut gap = false;
            if let Some(exp) = self.expected_seq
                && header.sequence != exp
            {
                gap = true;
                self.stats.sequence_gaps += 1;
                let delta = header.sequence.wrapping_sub(exp) as i32;
                if delta > 0 {
                    self.stats.pages_lost += (delta as u64).min(1 << 16);
                }
            }
            // A continued page is only valid right after a page that left a packet open.
            let broken_continuation = header.flags.continued() != self.asm_active;
            if gap || broken_continuation {
                if self.asm_active {
                    self.asm_active = false;
                    self.asm_discard = false;
                    self.stats.partial_packets_dropped += 1;
                }
                if gap || self.expected_seq.is_some() {
                    self.pending_gap = true;
                }
            }
            self.expected_seq = Some(header.sequence.wrapping_add(1));
            let skip_leading = header.flags.continued() && !self.asm_active;

            self.page = Some(CurPage {
                len,
                header,
                nsegs,
                seg_idx: 0,
                body_pos: 0,
                last_end_seg,
                skip_leading,
                first_packet: true,
            });
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::page::{PageFlags, write_page};
    use super::*;

    fn page(flags: u8, granule: u64, seq: u32, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        write_page(&mut v, flags, granule, 1, seq, lacing, body);
        v
    }

    fn collect(d: &mut Demuxer, bytes: &[u8]) -> Vec<(Vec<u8>, Option<u64>, bool)> {
        let mut out = Vec::new();
        let mut off = 0;
        loop {
            off += d.feed(&bytes[off..]);
            while let Some(p) = d.next_packet() {
                out.push((p.data.to_vec(), p.granule, p.after_gap));
            }
            if off == bytes.len() {
                d.finish_input();
                while let Some(p) = d.next_packet() {
                    out.push((p.data.to_vec(), p.granule, p.after_gap));
                }
                return out;
            }
        }
    }

    #[test]
    fn packets_across_pages() {
        let body = vec![7u8; 300];
        let mut bytes = page(PageFlags::BOS, GRANULE_NONE, 0, &[255], &body[..255]);
        let mut tail = body[255..].to_vec();
        tail.extend_from_slice(b"xy");
        bytes.extend(page(PageFlags::CONTINUED, 99, 1, &[45, 2], &tail));
        let mut d = Demuxer::new(DemuxConfig::default());
        let got = collect(&mut d, &bytes);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, body);
        assert_eq!(got[0].1, None);
        assert_eq!(got[1].0, b"xy");
        assert_eq!(got[1].1, Some(99));
    }

    #[test]
    fn gap_drops_partial_and_flags_next() {
        let mut bytes = page(PageFlags::BOS, 10, 0, &[1], b"a");
        bytes.extend(page(0, GRANULE_NONE, 1, &[255], &[1u8; 255]));
        // page 2 (continuation) lost; page 3 continues -> its leading fragment is dropped
        bytes.extend(page(PageFlags::CONTINUED, 30, 3, &[10, 1], &[2u8; 11]));
        let mut d = Demuxer::new(DemuxConfig::default());
        let got = collect(&mut d, &bytes);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, vec![2u8]);
        assert!(got[1].2, "after_gap must be set");
        let s = d.stats();
        assert_eq!(s.sequence_gaps, 1);
        assert_eq!(s.pages_lost, 1);
        assert_eq!(s.partial_packets_dropped, 1);
    }

    #[test]
    fn oversized_packets_are_dropped() {
        let mut bytes = page(PageFlags::BOS, 1, 0, &[200, 3], &[0u8; 203]);
        bytes.extend(page(0, 2, 1, &[4], b"okok"));
        let mut d = Demuxer::new(DemuxConfig {
            max_packet_size: 100,
            serial: None,
        });
        let got = collect(&mut d, &bytes);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0.len(), 3);
        assert_eq!(d.stats().oversized_packets, 1);
    }

    #[test]
    fn foreign_streams_are_ignored() {
        let mut bytes = page(PageFlags::BOS, 0, 0, &[1], b"a");
        let mut other = Vec::new();
        write_page(&mut other, PageFlags::BOS, 0, 2, 0, &[1], b"b");
        bytes.extend(other);
        bytes.extend(page(0, 5, 1, &[1], b"c"));
        let mut d = Demuxer::new(DemuxConfig::default());
        let got = collect(&mut d, &bytes);
        assert_eq!(
            got.iter().map(|g| g.0.clone()).collect::<Vec<_>>(),
            vec![b"a".to_vec(), b"c".to_vec()]
        );
        assert_eq!(d.stats().foreign_pages, 1);
    }

    #[test]
    fn byte_at_a_time_feeding() {
        let mut bytes = page(PageFlags::BOS, 0, 0, &[3], b"abc");
        bytes.extend(page(0, 7, 1, &[0, 2], b"de"));
        let mut d = Demuxer::new(DemuxConfig::default());
        let mut got = Vec::new();
        for b in &bytes {
            assert_eq!(d.feed(std::slice::from_ref(b)), 1);
            while let Some(p) = d.next_packet() {
                got.push(p.data.to_vec());
            }
        }
        assert_eq!(got, vec![b"abc".to_vec(), vec![], b"de".to_vec()]);
    }

    #[test]
    fn garbage_between_pages_resyncs() {
        let mut bytes = b"garbageOgg".to_vec();
        bytes.extend(page(PageFlags::BOS, 0, 0, &[1], b"a"));
        bytes.extend(b"OggSjunk");
        bytes.extend(page(0, 1, 1, &[1], b"b"));
        bytes.extend(b"Og");
        let mut d = Demuxer::new(DemuxConfig::default());
        let got = collect(&mut d, &bytes);
        assert_eq!(got.len(), 2);
        assert_eq!(d.stats().bytes_skipped, 10 + 8 + 2);
        assert!(!got[1].2);
    }

    #[test]
    fn empty_eos_page_sets_eos_and_serial_persists_during_eos_page() {
        let mut bytes = page(PageFlags::BOS, 0, 0, &[1], b"a");
        bytes.extend(page(PageFlags::EOS, 960, 1, &[1, 1], b"bc"));
        let mut d = Demuxer::new(DemuxConfig::default());
        d.feed(&bytes);
        let _ = d.next_packet().unwrap();
        let p1 = d.next_packet().unwrap();
        assert_eq!(p1.data, b"b");
        assert_eq!(d.serial(), Some(1), "serial stays valid mid EOS page");
        let p2 = d.next_packet().unwrap();
        assert_eq!(p2.data, b"c");
        assert!(p2.eos);
        assert!(d.eos_seen());
        assert_eq!(d.eos_granule(), Some(960));

        // Now test an empty EOS page (like Muxer::finish after streaming flush).
        d.reset();
        assert_eq!(d.next_packet().map(|p| p.packet_no), None);
        let mut bytes2 = page(PageFlags::BOS, 0, 0, &[1], b"x");
        bytes2.extend(page(PageFlags::EOS, 1920, 1, &[], &[]));
        d.feed(&bytes2);
        let p = d.next_packet().unwrap();
        assert_eq!(p.packet_no, 0, "reset must clear packet_no");
        assert!(!p.eos);
        assert!(d.next_packet().is_none());
        assert!(d.eos_seen());
        assert_eq!(d.eos_granule(), Some(1920));
    }

    #[test]
    fn duplicate_page_seq_does_not_inflate_pages_lost() {
        let mut bytes = page(PageFlags::BOS, 0, 0, &[1], b"a");
        bytes.extend(page(0, 960, 1, &[1], b"b"));
        // Duplicate page sequence 1 arrives again (exp == 2, delta == -1).
        bytes.extend(page(0, 960, 1, &[1], b"b"));
        let mut d = Demuxer::new(DemuxConfig::default());
        let _ = collect(&mut d, &bytes);
        assert_eq!(d.stats().sequence_gaps, 1);
        assert_eq!(d.stats().pages_lost, 0);
    }
}
