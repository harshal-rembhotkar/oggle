//! Zero-copy Ogg page parser with resynchronization.

use super::crc;

/// Capture pattern that starts every page.
pub const CAPTURE: [u8; 4] = *b"OggS";
/// Fixed page header length (before the segment table).
pub const HEADER_LEN: usize = 27;
/// Maximum number of lacing values in a page.
pub const MAX_SEGMENTS: usize = 255;
/// Maximum page body length.
pub const MAX_BODY_LEN: usize = 255 * 255;
/// Maximum total page length.
pub const MAX_PAGE_LEN: usize = HEADER_LEN + MAX_SEGMENTS + MAX_BODY_LEN;
/// Granule position meaning "no packet finishes on this page" (-1 as `i64`).
pub const GRANULE_NONE: u64 = u64::MAX;

const CRC_OFFSET: usize = 22;

/// Page header flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PageFlags(pub u8);

impl PageFlags {
    /// First segment continues a packet from the previous page.
    pub const CONTINUED: u8 = 0x01;
    /// Beginning of a logical stream.
    pub const BOS: u8 = 0x02;
    /// End of a logical stream.
    pub const EOS: u8 = 0x04;

    /// Page starts with a continued packet.
    pub const fn continued(self) -> bool {
        self.0 & Self::CONTINUED != 0
    }
    /// Beginning-of-stream page.
    pub const fn bos(self) -> bool {
        self.0 & Self::BOS != 0
    }
    /// End-of-stream page.
    pub const fn eos(self) -> bool {
        self.0 & Self::EOS != 0
    }
}

/// Decoded fixed header of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageHeader {
    /// Header flags.
    pub flags: PageFlags,
    /// Granule position ([`GRANULE_NONE`] if no packet ends on this page).
    pub granule: u64,
    /// Logical bitstream serial number.
    pub serial: u32,
    /// Page sequence number.
    pub sequence: u32,
    /// CRC stored in the page (already verified).
    pub crc: u32,
}

/// A borrowed, CRC-verified page.
#[derive(Clone, Copy, Debug)]
pub struct Page<'a> {
    /// Fixed header.
    pub header: PageHeader,
    /// Lacing values.
    pub segment_table: &'a [u8],
    /// Page body (concatenated segments).
    pub body: &'a [u8],
}

/// Result of [`parse_page`].
#[derive(Debug)]
pub enum PageParse<'a> {
    /// A complete valid page and its total length in bytes.
    Page(Page<'a>, usize),
    /// The buffer starts with what may be a valid page, but more bytes are needed.
    NeedMore,
    /// The first `n` bytes cannot start a valid page; discard them and retry.
    Skip(usize),
}

/// Parses one page at the start of `buf`.
///
/// Never panics. On a bad capture pattern, version, or CRC it returns [`PageParse::Skip`]
/// with the distance to the next plausible `OggS`, so callers resynchronize by looping.
pub fn parse_page(buf: &[u8]) -> PageParse<'_> {
    if buf.len() < CAPTURE.len() {
        return if CAPTURE.starts_with(buf) {
            PageParse::NeedMore
        } else {
            PageParse::Skip(next_sync(buf, 1))
        };
    }
    if buf[..4] != CAPTURE {
        return PageParse::Skip(next_sync(buf, 1));
    }
    if buf.len() < HEADER_LEN {
        return PageParse::NeedMore;
    }
    if buf[4] != 0 {
        // Unknown stream structure version.
        return PageParse::Skip(next_sync(buf, 1));
    }
    let nsegs = buf[26] as usize;
    let table_end = HEADER_LEN + nsegs;
    if buf.len() < table_end {
        return PageParse::NeedMore;
    }
    let segment_table = &buf[HEADER_LEN..table_end];
    let body_len: usize = segment_table.iter().map(|&l| l as usize).sum();
    let total = table_end + body_len;
    if buf.len() < total {
        return PageParse::NeedMore;
    }
    let stored_crc = u32::from_le_bytes([buf[22], buf[23], buf[24], buf[25]]);
    let mut c = crc::update(0, &buf[..CRC_OFFSET]);
    c = crc::update(c, &[0; 4]);
    c = crc::update(c, &buf[CRC_OFFSET + 4..total]);
    if c != stored_crc {
        return PageParse::Skip(next_sync(buf, 1));
    }
    let header = PageHeader {
        flags: PageFlags(buf[5]),
        granule: u64::from_le_bytes([
            buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12], buf[13],
        ]),
        serial: u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]),
        sequence: u32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]),
        crc: stored_crc,
    };
    PageParse::Page(
        Page {
            header,
            segment_table,
            body: &buf[table_end..total],
        },
        total,
    )
}

/// Offset of the next position `>= from` that could begin a capture pattern
/// (a full `OggS`, or a prefix of it running into the end of the buffer).
fn next_sync(buf: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < buf.len() {
        if buf[i] == b'O' {
            let rest = &buf[i..];
            let n = rest.len().min(4);
            if rest[..n] == CAPTURE[..n] {
                return i;
            }
        }
        i += 1;
    }
    buf.len()
}

/// Serializes a page into `out` (cleared first) and fills in the CRC.
///
/// `out` should have capacity [`MAX_PAGE_LEN`] so this never reallocates.
pub(crate) fn write_page(
    out: &mut Vec<u8>,
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    segment_table: &[u8],
    body: &[u8],
) {
    debug_assert!(segment_table.len() <= MAX_SEGMENTS);
    out.clear();
    out.extend_from_slice(&CAPTURE);
    out.push(0);
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.push(segment_table.len() as u8);
    out.extend_from_slice(segment_table);
    out.extend_from_slice(body);
    let c = crc::checksum(out);
    out[CRC_OFFSET..CRC_OFFSET + 4].copy_from_slice(&c.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_page() -> Vec<u8> {
        let mut v = Vec::new();
        write_page(&mut v, PageFlags::BOS, 0, 0xABCD, 0, &[3, 0], b"abc");
        v
    }

    #[test]
    fn parses_written_page() {
        let p = sample_page();
        match parse_page(&p) {
            PageParse::Page(page, len) => {
                assert_eq!(len, p.len());
                assert_eq!(page.header.serial, 0xABCD);
                assert!(page.header.flags.bos());
                assert_eq!(page.segment_table, &[3, 0]);
                assert_eq!(page.body, b"abc");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn need_more_for_every_prefix() {
        let p = sample_page();
        for n in 0..p.len() {
            assert!(
                matches!(parse_page(&p[..n]), PageParse::NeedMore),
                "prefix {n}"
            );
        }
    }

    #[test]
    fn corrupt_crc_skips() {
        let mut p = sample_page();
        let last = p.len() - 1;
        p[last] ^= 0xFF;
        assert!(matches!(parse_page(&p), PageParse::Skip(_)));
    }

    #[test]
    fn resync_finds_capture_after_garbage() {
        let mut buf = b"xxOgxOggS".to_vec();
        assert!(matches!(parse_page(&buf), PageParse::Skip(5)));
        buf.truncate(4); // "xxOg": prefix of capture at the end
        assert!(matches!(parse_page(&buf), PageParse::Skip(2)));
        assert!(matches!(parse_page(b"zzz"), PageParse::Skip(3)));
    }
}
