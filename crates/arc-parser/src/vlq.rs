#![forbid(unsafe_code)]
//! FreeArc unary-tagged little-endian variable-length integer (VLQ) codec.

use crate::format::ParseError;

/// Decodes a FreeArc unary-tagged little-endian VLQ from `buf`.
///
/// Format: count trailing 1-bits `k = buf[0].trailing_ones()`.
/// - If `k < 8`: read `k + 1` bytes in little-endian order and shift right by `k + 1`.
/// - If `k == 8` (`buf[0] == 0xFF`): read the following 8 bytes as a little-endian `u64`.
///
/// Returns `(value, bytes_consumed)`.
pub fn decode_vlq(buf: &[u8]) -> Result<(u64, usize), ParseError> {
    let first = *buf.first().ok_or(ParseError::UnexpectedEof("VLQ header"))?;
    let k = first.trailing_ones() as usize;
    if k < 8 {
        let len = k + 1;
        if buf.len() < len {
            return Err(ParseError::UnexpectedEof("VLQ payload"));
        }
        let mut raw = [0u8; 8];
        raw[..len].copy_from_slice(&buf[..len]);
        let val = u64::from_le_bytes(raw) >> len;
        Ok((val, len))
    } else {
        if buf.len() < 9 {
            return Err(ParseError::UnexpectedEof("VLQ 64-bit payload"));
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&buf[1..9]);
        Ok((u64::from_le_bytes(raw), 9))
    }
}

/// Encodes `value` as a FreeArc unary-tagged little-endian VLQ into `out`.
pub fn encode_vlq(value: u64, out: &mut Vec<u8>) {
    for k in 0..8usize {
        let shift = k + 1;
        let max_bits = 8 * (k + 1) - shift;
        let max_val = if max_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << max_bits) - 1
        };
        if value <= max_val {
            let tag_mask = (1u64 << k) - 1;
            let encoded = (value << shift) | tag_mask;
            let bytes = encoded.to_le_bytes();
            out.extend_from_slice(&bytes[..=k]);
            return;
        }
    }
    out.push(0xFF);
    out.extend_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_boundaries() {
        let cases = [
            0u64,
            1,
            2,
            14,
            127,
            128,
            16_383,
            16_384,
            (1 << 21) - 1,
            1 << 21,
            2_306_552,
            8_832_481_776,
            (1 << 56) - 1,
            1 << 56,
            u64::MAX - 1,
            u64::MAX,
        ];
        for v in cases {
            let mut buf = Vec::new();
            encode_vlq(v, &mut buf);
            let (decoded, used) = decode_vlq(&buf).expect("valid vlq");
            assert_eq!(decoded, v, "failed roundtrip for {v}");
            assert_eq!(used, buf.len());
        }
    }

    #[test]
    fn known_freearc_vectors() {
        // From fg-06.bin DIR_BLOCK:
        // 04 -> 2, 1c -> 14, 871f3302 -> 2_306_552, a106 -> 424, fd04 -> 319
        assert_eq!(decode_vlq(&[0x04]).unwrap(), (2, 1));
        assert_eq!(decode_vlq(&[0x1c]).unwrap(), (14, 1));
        assert_eq!(decode_vlq(&[0x87, 0x1f, 0x33, 0x02]).unwrap(), (2_306_552, 4));
        assert_eq!(decode_vlq(&[0xa1, 0x06]).unwrap(), (424, 2));
        assert_eq!(decode_vlq(&[0xfd, 0x04]).unwrap(), (319, 2));
    }

    #[test]
    fn truncated_vlq_returns_err() {
        assert!(matches!(decode_vlq(&[]), Err(ParseError::UnexpectedEof(_))));
        assert!(matches!(
            decode_vlq(&[0x01]),
            Err(ParseError::UnexpectedEof(_))
        ));
        assert!(matches!(
            decode_vlq(&[0xFF, 1, 2, 3]),
            Err(ParseError::UnexpectedEof(_))
        ));
    }
}
