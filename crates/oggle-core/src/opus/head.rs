//! `OpusHead` and `OpusTags` (RFC 7845 §5). Parsing never panics and never allocates
//! more than the input length justifies.

const HEAD_MAGIC: &[u8; 8] = b"OpusHead";
const TAGS_MAGIC: &[u8; 8] = b"OpusTags";

/// Header parsing errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpusHeadError {
    /// Wrong magic signature.
    #[error("missing {0} magic")]
    BadMagic(&'static str),
    /// Header shorter than its fields require.
    #[error("header truncated")]
    Truncated,
    /// Major version is not 0 (version field ≥ 16).
    #[error("unsupported OpusHead version {0}")]
    UnsupportedVersion(u8),
    /// Channel count / mapping table inconsistent.
    #[error("invalid channel mapping: {0}")]
    InvalidMapping(&'static str),
    /// A comment or vendor string is not UTF-8.
    #[error("comment is not valid UTF-8")]
    InvalidUtf8,
}

/// Identification header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusHead {
    /// Encapsulation version (1 for this spec).
    pub version: u8,
    /// Output channel count (1..=255).
    pub channels: u8,
    /// Samples (at 48 kHz) to discard from the decoder output at the start.
    pub pre_skip: u16,
    /// Original input sample rate (informational only).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB.
    pub output_gain_q8: i16,
    /// Channel mapping family.
    pub mapping_family: u8,
    /// Number of Opus streams (family != 0).
    pub stream_count: u8,
    /// Number of coupled (stereo) streams (family != 0).
    pub coupled_count: u8,
    /// Channel mapping table (family != 0; `channels` entries).
    pub mapping: Vec<u8>,
}

impl OpusHead {
    /// A mapping-family-0 header for mono or stereo.
    pub fn new(channels: u8, pre_skip: u16, input_sample_rate: u32) -> Self {
        Self {
            version: 1,
            channels,
            pre_skip,
            input_sample_rate,
            output_gain_q8: 0,
            mapping_family: 0,
            stream_count: 1,
            coupled_count: u8::from(channels == 2),
            mapping: Vec::new(),
        }
    }

    /// Parses an identification header packet.
    pub fn parse(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() < 8 || &data[..8] != HEAD_MAGIC {
            return Err(OpusHeadError::BadMagic("OpusHead"));
        }
        if data.len() < 19 {
            return Err(OpusHeadError::Truncated);
        }
        let version = data[8];
        if version >= 16 {
            return Err(OpusHeadError::UnsupportedVersion(version));
        }
        let channels = data[9];
        if channels == 0 {
            return Err(OpusHeadError::InvalidMapping("zero channels"));
        }
        let pre_skip = u16::from_le_bytes([data[10], data[11]]);
        let input_sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let output_gain_q8 = i16::from_le_bytes([data[16], data[17]]);
        let mapping_family = data[18];
        let (stream_count, coupled_count, mapping) = if mapping_family == 0 {
            if channels > 2 {
                return Err(OpusHeadError::InvalidMapping(
                    "family 0 allows 1-2 channels",
                ));
            }
            (1, u8::from(channels == 2), Vec::new())
        } else {
            let need = 21 + channels as usize;
            if data.len() < need {
                return Err(OpusHeadError::Truncated);
            }
            let streams = data[19];
            let coupled = data[20];
            if streams == 0 {
                return Err(OpusHeadError::InvalidMapping("zero streams"));
            }
            if coupled > streams || streams as usize + coupled as usize > 255 {
                return Err(OpusHeadError::InvalidMapping(
                    "coupled streams exceed total",
                ));
            }
            let mapping = data[21..need].to_vec();
            let total = streams as usize + coupled as usize;
            if mapping.iter().any(|&m| m != 255 && m as usize >= total) {
                return Err(OpusHeadError::InvalidMapping("mapping index out of range"));
            }
            (streams, coupled, mapping)
        };
        Ok(Self {
            version,
            channels,
            pre_skip,
            input_sample_rate,
            output_gain_q8,
            mapping_family,
            stream_count,
            coupled_count,
            mapping,
        })
    }

    /// Serializes to a header packet.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(21 + self.mapping.len());
        v.extend_from_slice(HEAD_MAGIC);
        v.push(self.version);
        v.push(self.channels);
        v.extend_from_slice(&self.pre_skip.to_le_bytes());
        v.extend_from_slice(&self.input_sample_rate.to_le_bytes());
        v.extend_from_slice(&self.output_gain_q8.to_le_bytes());
        v.push(self.mapping_family);
        if self.mapping_family != 0 {
            v.push(self.stream_count);
            v.push(self.coupled_count);
            v.extend_from_slice(&self.mapping);
        }
        v
    }
}

/// Comment header: vendor string plus `KEY=value` comments.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct OpusTags {
    /// Encoder vendor string.
    pub vendor: String,
    /// User comments, conventionally `KEY=value`.
    pub comments: Vec<String>,
}

impl OpusTags {
    /// Parses a comment header packet.
    pub fn parse(data: &[u8]) -> Result<Self, OpusHeadError> {
        if data.len() < 8 || &data[..8] != TAGS_MAGIC {
            return Err(OpusHeadError::BadMagic("OpusTags"));
        }
        let mut r = &data[8..];
        let vendor = read_string(&mut r)?;
        let count = read_u32(&mut r)? as usize;
        // Each comment needs at least 4 bytes, which bounds the allocation by input size.
        if count > r.len() / 4 {
            return Err(OpusHeadError::Truncated);
        }
        let mut comments = Vec::with_capacity(count);
        for _ in 0..count {
            comments.push(read_string(&mut r)?);
        }
        // Trailing bytes are allowed (RFC 7845 §5.2: binary data after comments).
        Ok(Self { vendor, comments })
    }

    /// Serializes to a header packet.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(TAGS_MAGIC);
        v.extend_from_slice(&(self.vendor.len() as u32).to_le_bytes());
        v.extend_from_slice(self.vendor.as_bytes());
        v.extend_from_slice(&(self.comments.len() as u32).to_le_bytes());
        for c in &self.comments {
            v.extend_from_slice(&(c.len() as u32).to_le_bytes());
            v.extend_from_slice(c.as_bytes());
        }
        v
    }
}

fn read_u32(r: &mut &[u8]) -> Result<u32, OpusHeadError> {
    if r.len() < 4 {
        return Err(OpusHeadError::Truncated);
    }
    let v = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
    *r = &r[4..];
    Ok(v)
}

fn read_string(r: &mut &[u8]) -> Result<String, OpusHeadError> {
    let len = read_u32(r)? as usize;
    if r.len() < len {
        return Err(OpusHeadError::Truncated);
    }
    let s = std::str::from_utf8(&r[..len]).map_err(|_| OpusHeadError::InvalidUtf8)?;
    *r = &r[len..];
    Ok(s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_roundtrip_family0() {
        let mut h = OpusHead::new(2, 312, 44_100);
        h.output_gain_q8 = -256;
        let b = h.to_bytes();
        assert_eq!(b.len(), 19);
        assert_eq!(OpusHead::parse(&b).unwrap(), h);
    }

    #[test]
    fn head_family1_validation() {
        let h = OpusHead {
            version: 1,
            channels: 3,
            pre_skip: 0,
            input_sample_rate: 48_000,
            output_gain_q8: 0,
            mapping_family: 1,
            stream_count: 2,
            coupled_count: 1,
            mapping: vec![0, 2, 1],
        };
        assert_eq!(OpusHead::parse(&h.to_bytes()).unwrap(), h);
        let mut bad = h.to_bytes();
        bad[21] = 9; // mapping index out of range
        assert!(OpusHead::parse(&bad).is_err());
        assert!(OpusHead::parse(&h.to_bytes()[..22]).is_err());
    }

    #[test]
    fn head_rejects_bad_input() {
        assert!(OpusHead::parse(b"OpusHea").is_err());
        let mut b = OpusHead::new(1, 0, 0).to_bytes();
        b[8] = 16;
        assert_eq!(
            OpusHead::parse(&b),
            Err(OpusHeadError::UnsupportedVersion(16))
        );
        let mut b = OpusHead::new(1, 0, 0).to_bytes();
        b[9] = 3;
        assert!(OpusHead::parse(&b).is_err());
    }

    #[test]
    fn tags_roundtrip_and_bounds() {
        let t = OpusTags {
            vendor: "oggle".into(),
            comments: vec!["TITLE=test".into(), "ENCODER=oggle".into()],
        };
        let b = t.to_bytes();
        assert_eq!(OpusTags::parse(&b).unwrap(), t);
        for n in 8..b.len() {
            assert!(OpusTags::parse(&b[..n]).is_err(), "truncated at {n}");
        }
        // Huge comment count must not allocate wildly.
        let mut evil = b"OpusTags".to_vec();
        evil.extend_from_slice(&0u32.to_le_bytes());
        evil.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(OpusTags::parse(&evil), Err(OpusHeadError::Truncated));
    }
}
