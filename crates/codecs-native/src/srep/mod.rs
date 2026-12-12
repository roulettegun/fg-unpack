#![forbid(unsafe_code)]
//! Pure-Rust SREP 3.92 decompressor (and deterministic encoder for tests/benchmarks).
//!
//! Wire layout (`srep 3.92`):
//! - 16-byte stream header (`4 x u32 LE`):
//!   - `magic`: `0x50455253` (`b"SREP"`)
//!   - `version_flags`: low byte = format version (`3` or `4`); upper bits = mode/future-LZ flags
//!   - `base_len`: minimum match length `L`
//!   - `chunk_size`: nominal block/chunk size (capped safely)
//! - Sequence of blocks, terminated by `[0, 0, 0]` (`stat_size = 0, header_size = 0, compr_size = 0`):
//!   - `stat_size` (`u32 LE`): byte size of match-descriptor stream (`N * 12` bytes: `(lit_len: u32, offset: u32, match_len: u32)`)
//!   - `header_size` (`u32 LE`): optional block auxiliary header bytes
//!   - `compr_size` (`u32 LE`): byte size of literal payload stream

pub mod window;

use std::collections::HashMap;
use std::io::{Read, Write};

use crate::{DecoderStage, StageError};
use window::SrepWindow;

/// 4-byte little-endian SREP signature (`b"SREP"` = `0x50455253`).
pub const SREP_SIGNATURE: u32 = 0x5045_5253;

/// Maximum permitted SREP chunk/block size (256 MiB) to guard against crafted OOM headers.
pub const MAX_SREP_CHUNK_BYTES: usize = 256 * 1024 * 1024;

/// Maximum single match expansion permitted per match record (64 MiB).
const MAX_MATCH_LEN: usize = 64 * 1024 * 1024;

/// Mode flag bit indicating future-LZ (`m5f` / VM) metadata incompatible with forward-only decoding.
pub const SREP_FLAG_FUTURE_LZ_VM: u32 = 0x0200;

/// Parsed 16-byte SREP 3.92 stream header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SrepHeader {
    /// Format version (low byte of `version_flags`, e.g. `3` or `4`).
    pub version: u8,
    /// Upper 24 bits of `version_flags` (mode and future-LZ flags).
    pub flags: u32,
    /// Minimum match length `L` (`BASE_LEN`).
    pub base_len: u32,
    /// Nominal chunk size in bytes.
    pub chunk_size: u32,
}

impl SrepHeader {
    /// Parses a 16-byte SREP 3.92 header.
    pub fn parse(bytes: &[u8; 16]) -> Result<Self, StageError> {
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != SREP_SIGNATURE {
            return Err(StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: format!("invalid SREP magic {magic:#010x}, expected 0x50455253"),
            });
        }
        let version_flags = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let version = (version_flags & 0xFF) as u8;
        let flags = version_flags & !0xFF;
        let base_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let chunk_size = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);

        if !(3..=4).contains(&version) {
            return Err(StageError::UnsupportedMode {
                codec: "srep".to_owned(),
                detail: format!("unsupported SREP format version {version}"),
                fallback_eligible: true,
            });
        }
        if (flags & SREP_FLAG_FUTURE_LZ_VM) != 0 || (flags & !0x0100) != 0 {
            return Err(StageError::UnsupportedMode {
                codec: "srep".to_owned(),
                detail: format!("unsupported SREP mode flags {flags:#010x} (future-LZ/VM)"),
                fallback_eligible: true,
            });
        }
        if chunk_size == 0 || (chunk_size as usize) > MAX_SREP_CHUNK_BYTES {
            return Err(StageError::LimitExceeded {
                codec: "srep".to_owned(),
                detail: format!("SREP chunk_size {chunk_size} out of safe bounds"),
            });
        }

        Ok(Self {
            version,
            flags,
            base_len,
            chunk_size,
        })
    }

    /// Serializes the 16-byte SREP 3.92 header.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        let vf = u32::from(self.version) | (self.flags & !0xFF);
        out[0..4].copy_from_slice(&SREP_SIGNATURE.to_le_bytes());
        out[4..8].copy_from_slice(&vf.to_le_bytes());
        out[8..12].copy_from_slice(&self.base_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.chunk_size.to_le_bytes());
        out
    }
}

/// Pure-Rust SREP 3.92 streaming decoder with bounded RAM + automatic spill window.
#[derive(Debug)]
pub struct SrepDecoder {
    ram_budget: usize,
    last_spilled: bool,
}

impl SrepDecoder {
    /// Creates a new [`SrepDecoder`] whose match history stays in RAM up to `ram_budget` bytes.
    #[must_use]
    pub fn new(ram_budget: usize) -> Self {
        Self {
            ram_budget,
            last_spilled: false,
        }
    }

    /// Returns `true` if the most recent [`DecoderStage::decode`] spilled its match window to disk.
    #[must_use]
    pub fn last_run_spilled(&self) -> bool {
        self.last_spilled
    }
}

impl DecoderStage for SrepDecoder {
    fn name(&self) -> &'static str {
        "srep"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut hdr_buf = [0u8; 16];
        input
            .read_exact(&mut hdr_buf)
            .map_err(|e| StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: format!("truncated SREP header: {e}"),
            })?;
        let header = SrepHeader::parse(&hdr_buf)?;
        let mut window = SrepWindow::new(self.ram_budget);
        let mut stat_buf = Vec::new();
        let mut lit_buf = Vec::new();
        let mut match_scratch = Vec::new();

        loop {
            let mut blk_hdr = [0u8; 12];
            if !read_exact_or_eof(input, &mut blk_hdr)? {
                break;
            }
            let stat_size = u32::from_le_bytes([blk_hdr[0], blk_hdr[1], blk_hdr[2], blk_hdr[3]]);
            let header_size = u32::from_le_bytes([blk_hdr[4], blk_hdr[5], blk_hdr[6], blk_hdr[7]]);
            let compr_size = u32::from_le_bytes([blk_hdr[8], blk_hdr[9], blk_hdr[10], blk_hdr[11]]);

            if stat_size == 0 && header_size == 0 && compr_size == 0 {
                break;
            }

            if (stat_size as usize) > MAX_SREP_CHUNK_BYTES
                || (header_size as usize) > MAX_SREP_CHUNK_BYTES
                || (compr_size as usize) > MAX_SREP_CHUNK_BYTES
            {
                return Err(StageError::LimitExceeded {
                    codec: "srep".to_owned(),
                    detail: format!(
                        "SREP block sizes ({stat_size}, {header_size}, {compr_size}) exceed cap"
                    ),
                });
            }

            if header_size > 0 {
                // Skip auxiliary block header (only standard forward SREP3 blocks with 0 aux header are native).
                return Err(StageError::UnsupportedMode {
                    codec: "srep".to_owned(),
                    detail: format!("non-zero SREP block header_size {header_size} requires shim"),
                    fallback_eligible: true,
                });
            }

            #[allow(unknown_lints, clippy::manual_is_multiple_of)]
            if stat_size % 12 != 0 {
                return Err(StageError::CorruptStream {
                    codec: "srep".to_owned(),
                    detail: format!("SREP stat_size {stat_size} is not a multiple of 12"),
                });
            }

            stat_buf.resize(stat_size as usize, 0);
            input
                .read_exact(&mut stat_buf)
                .map_err(|e| StageError::CorruptStream {
                    codec: "srep".to_owned(),
                    detail: format!("truncated SREP stat stream: {e}"),
                })?;

            lit_buf.resize(compr_size as usize, 0);
            input
                .read_exact(&mut lit_buf)
                .map_err(|e| StageError::CorruptStream {
                    codec: "srep".to_owned(),
                    detail: format!("truncated SREP literal stream: {e}"),
                })?;

            decode_srep_block(
                &header,
                &stat_buf,
                &lit_buf,
                &mut window,
                &mut match_scratch,
                output,
            )?;
        }

        self.last_spilled = window.has_spilled();
        output.flush().map_err(|source| StageError::Io {
            codec: "srep".to_owned(),
            source,
        })?;
        Ok(window.len())
    }
}

fn decode_srep_block(
    header: &SrepHeader,
    stat_buf: &[u8],
    lit_buf: &[u8],
    window: &mut SrepWindow,
    match_scratch: &mut Vec<u8>,
    output: &mut dyn Write,
) -> Result<(), StageError> {
    let mut lit_pos = 0usize;

    let mut rec_off = 0usize;
    while rec_off + 12 <= stat_buf.len() {
        let rec = &stat_buf[rec_off..rec_off + 12];
        rec_off += 12;
        let lit_len = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
        let offset = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]) as u64;
        let match_len = u32::from_le_bytes([rec[8], rec[9], rec[10], rec[11]]) as usize;

        let lit_end = lit_pos
            .checked_add(lit_len)
            .ok_or_else(|| StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: "literal length overflow".to_owned(),
            })?;
        if lit_end > lit_buf.len() {
            return Err(StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: format!(
                    "literal slice [{lit_pos}..{lit_end}] exceeds compr_size {}",
                    lit_buf.len()
                ),
            });
        }
        if lit_len > 0 {
            let lits = &lit_buf[lit_pos..lit_end];
            window.push(lits).map_err(|source| StageError::Io {
                codec: "srep".to_owned(),
                source,
            })?;
            output.write_all(lits).map_err(|source| StageError::Io {
                codec: "srep".to_owned(),
                source,
            })?;
            lit_pos = lit_end;
        }

        if match_len > 0 {
            if match_len > MAX_MATCH_LEN {
                return Err(StageError::LimitExceeded {
                    codec: "srep".to_owned(),
                    detail: format!("match_len {match_len} exceeds cap {MAX_MATCH_LEN}"),
                });
            }
            if (match_len as u32) < header.base_len {
                return Err(StageError::CorruptStream {
                    codec: "srep".to_owned(),
                    detail: format!(
                        "match_len {match_len} < header base_len {}",
                        header.base_len
                    ),
                });
            }
            if offset == 0 || offset > window.len() {
                return Err(StageError::CorruptStream {
                    codec: "srep".to_owned(),
                    detail: format!("invalid match offset {offset} (window len {})", window.len()),
                });
            }

            emit_match(window, output, offset, match_len, match_scratch)?;
        }
    }

    // Trailing literals (or a literal-only block when stat_buf is empty).
    if lit_pos < lit_buf.len() {
        let tail = &lit_buf[lit_pos..];
        window.push(tail).map_err(|source| StageError::Io {
            codec: "srep".to_owned(),
            source,
        })?;
        output.write_all(tail).map_err(|source| StageError::Io {
            codec: "srep".to_owned(),
            source,
        })?;
    }

    Ok(())
}

fn emit_match(
    window: &mut SrepWindow,
    output: &mut dyn Write,
    offset: u64,
    match_len: usize,
    scratch: &mut Vec<u8>,
) -> Result<(), StageError> {
    let mut remaining = match_len;
    while remaining > 0 {
        // When `offset < remaining` (overlapping RLE-style match), read at most `offset`
        // bytes per iteration so newly pushed bytes become available for subsequent steps.
        let step = remaining.min(offset as usize).min(1024 * 1024);
        let src_pos = window.len() - offset;
        scratch.resize(step, 0);
        window
            .read_at(src_pos, scratch)
            .map_err(|e| StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: format!("match read failed: {e}"),
            })?;
        window.push(scratch).map_err(|source| StageError::Io {
            codec: "srep".to_owned(),
            source,
        })?;
        output.write_all(scratch).map_err(|source| StageError::Io {
            codec: "srep".to_owned(),
            source,
        })?;
        remaining -= step;
    }
    Ok(())
}

fn read_exact_or_eof(input: &mut dyn Read, buf: &mut [u8]) -> Result<bool, StageError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = input
            .read(&mut buf[filled..])
            .map_err(|source| StageError::Io {
                codec: "srep".to_owned(),
                source,
            })?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(StageError::CorruptStream {
                codec: "srep".to_owned(),
                detail: "unexpected EOF inside SREP block header".to_owned(),
            });
        }
        filled += n;
    }
    Ok(true)
}

/// Encodes `data` into a valid SREP 3.92 stream using fast rolling-chunk deduplication.
///
/// Designed for tests and the 256 MiB pipeline benchmark (`base_len` minimum match length).
#[must_use]
pub fn encode_srep3(data: &[u8], base_len: usize, chunk_size: usize) -> Vec<u8> {
    let min_match = base_len.max(16);
    let blk_size = chunk_size.clamp(4096, MAX_SREP_CHUNK_BYTES);
    let header = SrepHeader {
        version: 3,
        flags: 0,
        base_len: min_match as u32,
        chunk_size: blk_size as u32,
    };

    let mut out = Vec::new();
    out.extend_from_slice(&header.to_bytes());

    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut pos = 0usize;

    while pos < data.len() {
        let blk_end = (pos + blk_size).min(data.len());
        let mut stat_buf = Vec::new();
        let mut lit_buf = Vec::new();
        let mut lit_run_start = pos;

        while pos + min_match <= blk_end {
            let fp = fnv1a_hash(&data[pos..pos + min_match]);
            if let Some(&prev) = index.get(&fp) {
                let dist = pos - prev;
                if u32::try_from(dist).is_ok()
                    && data[prev..prev + min_match] == data[pos..pos + min_match]
                {
                    // Extend match greedily up to blk_end.
                    let mut mlen = min_match;
                    while pos + mlen < blk_end
                        && mlen < MAX_MATCH_LEN
                        && data[prev + mlen] == data[pos + mlen]
                    {
                        mlen += 1;
                    }
                    let lit_len = pos - lit_run_start;
                    lit_buf.extend_from_slice(&data[lit_run_start..pos]);
                    stat_buf.extend_from_slice(&(lit_len as u32).to_le_bytes());
                    stat_buf.extend_from_slice(&(dist as u32).to_le_bytes());
                    stat_buf.extend_from_slice(&(mlen as u32).to_le_bytes());

                    pos += mlen;
                    lit_run_start = pos;
                    continue;
                }
            }
            if pos.trailing_zeros() >= 4 {
                index.insert(fp, pos);
            }
            pos += 1;
        }

        if pos < blk_end {
            pos = blk_end;
        }
        if lit_run_start < blk_end {
            lit_buf.extend_from_slice(&data[lit_run_start..blk_end]);
        }

        out.extend_from_slice(&(stat_buf.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(lit_buf.len() as u32).to_le_bytes());
        out.extend_from_slice(&stat_buf);
        out.extend_from_slice(&lit_buf);
    }

    // EOF sentinel block header.
    out.extend_from_slice(&[0u8; 12]);
    out
}

fn fnv1a_hash(slice: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in slice {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
