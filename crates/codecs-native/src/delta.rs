#![forbid(unsafe_code)]
//! Pure-Rust FreeArc `delta` differential table filter (encoder + inverse decoder).

use std::io::{Read, Write};

use crate::{DecoderStage, StageError};

/// Maximum `delta` block size permitted (64 MiB) to guard against malformed OOM headers.
pub const MAX_DELTA_BLOCK: usize = 64 * 1024 * 1024;

/// Maximum differential table descriptors per block.
pub const MAX_DELTA_TABLES: usize = 65_536;

/// Table descriptor inside a FreeArc `delta` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaTable {
    /// Byte offset from start of block.
    pub start: u32,
    /// Byte length covered by this differential table.
    pub len: u32,
    /// Stride / record width in bytes (`>= 1`).
    pub width: u32,
}

/// Pure-Rust FreeArc `delta` inverse filter implementing [`DecoderStage`].
#[derive(Debug, Clone, Default)]
pub struct DeltaDecoder {
    fixed_stride: Option<usize>,
}

impl DeltaDecoder {
    /// Constructs a [`DeltaDecoder`] from FreeArc parameters (e.g. `delta:4` or `delta`).
    #[must_use]
    pub fn from_params(params: &[String]) -> Self {
        let mut fixed_stride = None;
        for p in params {
            let trimmed = p.trim();
            if let Ok(w) = trimmed.parse::<usize>() {
                if (1..=1024).contains(&w) {
                    fixed_stride = Some(w);
                }
            }
        }
        Self { fixed_stride }
    }
}

impl DecoderStage for DeltaDecoder {
    fn name(&self) -> &'static str {
        "delta"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut total_written = 0u64;
        let mut hdr = [0u8; 8];

        loop {
            if !read_exact_or_eof(input, &mut hdr)? {
                break;
            }
            let block_size = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let table_count = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;

            if block_size == 0 && table_count == 0 {
                break;
            }
            if block_size > MAX_DELTA_BLOCK {
                return Err(StageError::LimitExceeded {
                    codec: "delta".to_owned(),
                    detail: format!("delta block_size {block_size} exceeds cap {MAX_DELTA_BLOCK}"),
                });
            }
            if table_count > MAX_DELTA_TABLES {
                return Err(StageError::LimitExceeded {
                    codec: "delta".to_owned(),
                    detail: format!(
                        "delta table_count {table_count} exceeds cap {MAX_DELTA_TABLES}"
                    ),
                });
            }

            let mut tables = Vec::with_capacity(table_count);
            let mut tbuf = [0u8; 12];
            for _ in 0..table_count {
                input
                    .read_exact(&mut tbuf)
                    .map_err(|e| StageError::CorruptStream {
                        codec: "delta".to_owned(),
                        detail: format!("truncated delta table descriptor: {e}"),
                    })?;
                tables.push(DeltaTable {
                    start: u32::from_le_bytes([tbuf[0], tbuf[1], tbuf[2], tbuf[3]]),
                    len: u32::from_le_bytes([tbuf[4], tbuf[5], tbuf[6], tbuf[7]]),
                    width: u32::from_le_bytes([tbuf[8], tbuf[9], tbuf[10], tbuf[11]]),
                });
            }

            let mut buf = vec![0u8; block_size];
            input
                .read_exact(&mut buf)
                .map_err(|e| StageError::CorruptStream {
                    codec: "delta".to_owned(),
                    detail: format!("truncated delta payload: {e}"),
                })?;

            if tables.is_empty() {
                if let Some(stride) = self.fixed_stride {
                    apply_inverse_delta(&mut buf, 0, block_size, stride)?;
                }
            } else {
                for t in tables {
                    let start = t.start as usize;
                    let len = t.len as usize;
                    let width = t.width as usize;
                    apply_inverse_delta(&mut buf, start, len, width)?;
                }
            }

            output
                .write_all(&buf)
                .map_err(|source| StageError::Io {
                    codec: "delta".to_owned(),
                    source,
                })?;
            total_written = total_written.saturating_add(buf.len() as u64);
        }

        output.flush().map_err(|source| StageError::Io {
            codec: "delta".to_owned(),
            source,
        })?;
        Ok(total_written)
    }
}

fn apply_inverse_delta(
    buf: &mut [u8],
    start: usize,
    len: usize,
    width: usize,
) -> Result<(), StageError> {
    if width == 0 {
        return Err(StageError::CorruptStream {
            codec: "delta".to_owned(),
            detail: "delta table width must be >= 1".to_owned(),
        });
    }
    let end = start.checked_add(len).ok_or_else(|| StageError::CorruptStream {
        codec: "delta".to_owned(),
        detail: "delta table start+len overflow".to_owned(),
    })?;
    if end > buf.len() {
        return Err(StageError::CorruptStream {
            codec: "delta".to_owned(),
            detail: format!("delta table [{start}..{end}] exceeds block len {}", buf.len()),
        });
    }
    if len <= width {
        return Ok(());
    }
    for i in (start + width)..end {
        buf[i] = buf[i].wrapping_add(buf[i - width]);
    }
    Ok(())
}

fn read_exact_or_eof(input: &mut dyn Read, buf: &mut [u8]) -> Result<bool, StageError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = input
            .read(&mut buf[filled..])
            .map_err(|source| StageError::Io {
                codec: "delta".to_owned(),
                source,
            })?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(StageError::CorruptStream {
                codec: "delta".to_owned(),
                detail: "unexpected EOF inside delta block header".to_owned(),
            });
        }
        filled += n;
    }
    Ok(true)
}

/// Encodes `data` into a FreeArc `delta` block using explicit differential [`DeltaTable`] regions.
pub fn encode_delta(data: &[u8], tables: &[DeltaTable]) -> Result<Vec<u8>, StageError> {
    let mut payload = data.to_vec();
    for t in tables {
        let start = t.start as usize;
        let len = t.len as usize;
        let width = t.width as usize;
        if width == 0 || start.checked_add(len).is_none_or(|e| e > payload.len()) {
            return Err(StageError::CorruptStream {
                codec: "delta".to_owned(),
                detail: "invalid encode_delta table bounds".to_owned(),
            });
        }
        if len > width {
            for i in ((start + width)..(start + len)).rev() {
                payload[i] = payload[i].wrapping_sub(payload[i - width]);
            }
        }
    }

    let mut out = Vec::with_capacity(8 + tables.len() * 12 + payload.len() + 8);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&(tables.len() as u32).to_le_bytes());
    for t in tables {
        out.extend_from_slice(&t.start.to_le_bytes());
        out.extend_from_slice(&t.len.to_le_bytes());
        out.extend_from_slice(&t.width.to_le_bytes());
    }
    out.extend_from_slice(&payload);
    out.extend_from_slice(&[0u8; 8]);
    Ok(out)
}

/// Encodes `data` with a single fixed-stride delta block (matches `delta:<stride>`).
pub fn encode_delta_stride(data: &[u8], stride: usize) -> Result<Vec<u8>, StageError> {
    if stride == 0 {
        return Err(StageError::CorruptStream {
            codec: "delta".to_owned(),
            detail: "stride must be >= 1".to_owned(),
        });
    }
    let table = DeltaTable {
        start: 0,
        len: data.len() as u32,
        width: stride as u32,
    };
    encode_delta(data, &[table])
}
