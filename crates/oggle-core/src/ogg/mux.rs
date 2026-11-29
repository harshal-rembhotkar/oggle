//! Ogg muxer: packets in, pages out.

use std::io::Write;

use super::OggError;
use super::page::{GRANULE_NONE, MAX_BODY_LEN, MAX_PAGE_LEN, MAX_SEGMENTS, PageFlags, write_page};

/// When to close a page in addition to "page full".
///
/// Smaller pages lower streaming latency at the cost of ~27+ bytes of overhead each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PagePolicy {
    /// Flush after this many packets have completed on the page (0 = no limit).
    pub max_packets: usize,
    /// Flush once the page spans this many 48 kHz ticks of granule time (0 = no limit).
    pub max_duration_48k: u64,
}

impl PagePolicy {
    /// One packet per page: lowest latency, for live streaming.
    pub const STREAMING: Self = Self {
        max_packets: 1,
        max_duration_48k: 0,
    };
    /// About one second of audio per page: compact files.
    pub const FILE: Self = Self {
        max_packets: 0,
        max_duration_48k: 48_000,
    };
}

impl Default for PagePolicy {
    fn default() -> Self {
        Self::FILE
    }
}

/// Ogg muxer for one logical stream. All buffers are fixed at construction.
#[derive(Debug)]
pub struct Muxer {
    serial: u32,
    policy: PagePolicy,
    sequence: u32,
    lacing: [u8; MAX_SEGMENTS],
    nsegs: usize,
    body: Vec<u8>,
    page_buf: Vec<u8>,
    /// Granule of the last packet completed on the current page.
    page_granule: u64,
    /// Granule at the end of the previous page (start of the current one).
    prev_page_granule: u64,
    packets_on_page: usize,
    /// The current page begins with the continuation of a packet.
    continued: bool,
    bos_pending: bool,
    eos_written: bool,
}

impl Muxer {
    /// Creates a muxer for logical stream `serial`.
    pub fn new(serial: u32, policy: PagePolicy) -> Self {
        Self {
            serial,
            policy,
            sequence: 0,
            lacing: [0; MAX_SEGMENTS],
            nsegs: 0,
            body: Vec::with_capacity(MAX_BODY_LEN),
            page_buf: Vec::with_capacity(MAX_PAGE_LEN),
            page_granule: GRANULE_NONE,
            prev_page_granule: 0,
            packets_on_page: 0,
            continued: false,
            bos_pending: true,
            eos_written: false,
        }
    }

    /// Stream serial number.
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// Number of pages written so far.
    pub fn pages_written(&self) -> u32 {
        self.sequence
    }

    /// Changes the page policy (takes effect at the next packet).
    pub fn set_policy(&mut self, policy: PagePolicy) {
        self.policy = policy;
    }

    /// Writes a header packet on its own page(s) as RFC 7845 §3 requires
    /// (flushes any pending page first and the header's last page after).
    pub fn write_header_packet<W: Write>(
        &mut self,
        data: &[u8],
        w: &mut W,
    ) -> Result<(), OggError> {
        self.flush(w)?;
        self.push(data, 0, w)?;
        self.flush(w)
    }

    /// Appends a packet ending at `granule` (48 kHz ticks for Opus).
    ///
    /// If `end_of_stream` is set the final page is written immediately with the EOS flag.
    /// Pages are written to `w` as they fill; nothing allocates.
    pub fn write_packet<W: Write>(
        &mut self,
        data: &[u8],
        granule: u64,
        end_of_stream: bool,
        w: &mut W,
    ) -> Result<(), OggError> {
        self.push(data, granule, w)?;
        if end_of_stream {
            return self
                .write_current(PageFlags::EOS, w)
                .map(|()| self.eos_written = true);
        }
        let p = self.policy;
        let by_count = p.max_packets != 0 && self.packets_on_page >= p.max_packets;
        let by_time = p.max_duration_48k != 0
            && self.page_granule != GRANULE_NONE
            && self.page_granule.saturating_sub(self.prev_page_granule) >= p.max_duration_48k;
        if by_count || by_time {
            self.flush(w)?;
        }
        Ok(())
    }

    /// Writes the current page if it holds any segments.
    pub fn flush<W: Write>(&mut self, w: &mut W) -> Result<(), OggError> {
        if self.nsegs == 0 {
            return Ok(());
        }
        self.write_current(0, w)
    }

    /// Ends the stream: writes pending data with the EOS flag (or an empty EOS page).
    /// Does nothing if EOS was already written.
    pub fn finish<W: Write>(&mut self, w: &mut W) -> Result<(), OggError> {
        if self.eos_written {
            return Ok(());
        }
        if self.page_granule == GRANULE_NONE && self.nsegs == 0 {
            self.page_granule = self.prev_page_granule;
        }
        self.write_current(PageFlags::EOS, w)?;
        self.eos_written = true;
        Ok(())
    }

    fn push<W: Write>(&mut self, data: &[u8], granule: u64, w: &mut W) -> Result<(), OggError> {
        if self.eos_written {
            return Err(OggError::StreamEnded);
        }
        let mut rest = data;
        loop {
            if self.nsegs == MAX_SEGMENTS {
                // Page full in the middle of this packet: it continues on the next page.
                self.write_current(0, w)?;
                self.continued = true;
            }
            let n = rest.len().min(255);
            self.lacing[self.nsegs] = n as u8;
            self.nsegs += 1;
            self.body.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if n < 255 {
                break;
            }
        }
        self.page_granule = granule;
        self.packets_on_page += 1;
        Ok(())
    }

    fn write_current<W: Write>(&mut self, extra_flags: u8, w: &mut W) -> Result<(), OggError> {
        let mut flags = extra_flags;
        if self.continued {
            flags |= PageFlags::CONTINUED;
        }
        if self.bos_pending {
            flags |= PageFlags::BOS;
        }
        // If the page is being written mid-packet (full), no packet ended on it unless one
        // completed earlier; `page_granule` tracks only completed packets on this page.
        let granule = self.page_granule;
        write_page(
            &mut self.page_buf,
            flags,
            granule,
            self.serial,
            self.sequence,
            &self.lacing[..self.nsegs],
            &self.body,
        );
        w.write_all(&self.page_buf)?;
        self.sequence = self.sequence.wrapping_add(1);
        self.bos_pending = false;
        self.continued = false;
        self.nsegs = 0;
        self.body.clear();
        if granule != GRANULE_NONE {
            self.prev_page_granule = granule;
        }
        self.page_granule = GRANULE_NONE;
        self.packets_on_page = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DemuxConfig, Demuxer};
    use super::*;

    fn demux_all(bytes: &[u8]) -> Vec<(Vec<u8>, Option<u64>, bool)> {
        let mut d = Demuxer::new(DemuxConfig::default());
        let mut out = Vec::new();
        let mut off = 0;
        while off < bytes.len() {
            off += d.feed(&bytes[off..]);
            while let Some(p) = d.next_packet() {
                out.push((p.data.to_vec(), p.granule, p.eos));
            }
        }
        out
    }

    #[test]
    fn roundtrip_various_sizes() {
        let sizes = [0usize, 1, 254, 255, 256, 510, 65_025, 65_026, 200_000, 3];
        let mut m = Muxer::new(42, PagePolicy::FILE);
        let mut out = Vec::new();
        let mut packets = Vec::new();
        for (i, &s) in sizes.iter().enumerate() {
            let p: Vec<u8> = (0..s).map(|j| (i * 31 + j) as u8).collect();
            let eos = i == sizes.len() - 1;
            m.write_packet(&p, (i as u64 + 1) * 960, eos, &mut out)
                .unwrap();
            packets.push(p);
        }
        let got = demux_all(&out);
        assert_eq!(got.len(), packets.len());
        for (g, p) in got.iter().zip(&packets) {
            assert_eq!(&g.0, p);
        }
        assert!(got.last().unwrap().2, "last packet carries EOS");
        assert_eq!(got.last().unwrap().1, Some(sizes.len() as u64 * 960));
        assert!(m.write_packet(b"x", 0, false, &mut out).is_err());
    }

    #[test]
    fn streaming_policy_one_packet_per_page() {
        let mut m = Muxer::new(1, PagePolicy::STREAMING);
        let mut out = Vec::new();
        m.write_header_packet(b"head", &mut out).unwrap();
        for i in 1..=5u64 {
            m.write_packet(&[i as u8; 40], i * 960, false, &mut out)
                .unwrap();
        }
        assert_eq!(m.pages_written(), 6);
        m.finish(&mut out).unwrap();
        assert_eq!(m.pages_written(), 7);
        let got = demux_all(&out);
        assert_eq!(got.len(), 6);
        assert!(got.iter().skip(1).all(|g| g.1.is_some()));
    }

    #[test]
    fn duration_policy_flushes_about_every_second() {
        let mut m = Muxer::new(1, PagePolicy::FILE);
        let mut out = Vec::new();
        for i in 1..=150u64 {
            m.write_packet(&[0u8; 60], i * 960, false, &mut out)
                .unwrap();
        }
        // 150 packets * 20 ms = 3 s -> 3 pages flushed by duration.
        assert_eq!(m.pages_written(), 3);
    }
}
