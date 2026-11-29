//! Opus packet TOC parsing (RFC 6716 §3.1): packet duration without decoding.

/// TOC parsing errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TocError {
    /// Empty packet (only valid as a DTX/lost marker, which has no duration).
    #[error("empty packet")]
    Empty,
    /// Code-3 packet without its frame-count byte, or with zero frames.
    #[error("malformed frame count")]
    BadFrameCount,
    /// Packet longer than 120 ms.
    #[error("packet exceeds 120 ms")]
    TooLong,
}

/// Duration of one frame in 48 kHz samples for a TOC config number (0..=31).
const fn frame_samples_48k(config: u8) -> u32 {
    match config {
        // SILK-only NB/MB/WB: 10, 20, 40, 60 ms
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize],
        // Hybrid SWB/FB: 10, 20 ms
        12..=15 => [480, 960][(config & 1) as usize],
        // CELT-only: 2.5, 5, 10, 20 ms
        _ => [120, 240, 480, 960][(config & 3) as usize],
    }
}

/// Returns `true` if the packet's TOC config is SILK or Hybrid (`0..=15`), which are the
/// only Opus modes that can carry in-band LBRR FEC (RFC 6716 §3.1).
#[inline]
pub fn packet_may_have_fec(packet: &[u8]) -> bool {
    packet.first().is_some_and(|&toc| (toc >> 3) <= 15)
}

/// Total duration of an Opus packet in 48 kHz samples, from its TOC byte(s).
pub fn packet_samples_48k(packet: &[u8]) -> Result<u32, TocError> {
    let toc = *packet.first().ok_or(TocError::Empty)?;
    let per_frame = frame_samples_48k(toc >> 3);
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            let c = *packet.get(1).ok_or(TocError::BadFrameCount)?;
            let n = u32::from(c & 0x3F);
            if n == 0 {
                return Err(TocError::BadFrameCount);
            }
            n
        }
    };
    let total = per_frame * frames;
    if total > 5760 {
        return Err(TocError::TooLong);
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        // config 1 (SILK NB 20 ms), code 0
        assert_eq!(packet_samples_48k(&[1 << 3]), Ok(960));
        // config 31 (CELT FB 20 ms), code 1 -> 2 frames
        assert_eq!(packet_samples_48k(&[(31 << 3) | 1]), Ok(1920));
        // config 16 (CELT 2.5 ms), code 3 with 48 frames = 120 ms
        assert_eq!(packet_samples_48k(&[(16 << 3) | 3, 48]), Ok(5760));
        // config 3 (SILK 60 ms), code 3 with 3 frames = 180 ms -> too long
        assert_eq!(
            packet_samples_48k(&[(3 << 3) | 3, 3]),
            Err(TocError::TooLong)
        );
        assert_eq!(packet_samples_48k(&[]), Err(TocError::Empty));
        assert_eq!(packet_samples_48k(&[3]), Err(TocError::BadFrameCount));
        assert_eq!(packet_samples_48k(&[3, 0]), Err(TocError::BadFrameCount));
    }
}
