#![forbid(unsafe_code)]
//! Pure-Rust FreeArc `4x4:<codec>` chunk-framed wrapper (`C_4x4` stream framing).

use std::io::{Cursor, Read, Write};

use crate::{DecoderStage, StageError};

/// Bit 31 in `outsize_and_flags` marks an incompressible chunk stored verbatim.
pub const FOUR_BY_FOUR_STORED_FLAG: u32 = 0x8000_0000;

/// Maximum `4x4` chunk payload size permitted (128 MiB) to guard against malformed headers.
pub const MAX_4X4_CHUNK: usize = 128 * 1024 * 1024;

/// Streaming decoder for FreeArc `4x4:<codec>` chunk-framed streams.
pub struct FourByFourDecoder<F>
where
    F: FnMut() -> Box<dyn DecoderStage> + Send,
{
    inner_name: String,
    factory: F,
}

impl<F> FourByFourDecoder<F>
where
    F: FnMut() -> Box<dyn DecoderStage> + Send,
{
    /// Wraps an inner [`DecoderStage`] factory inside FreeArc `4x4` chunk framing.
    pub fn new(inner_name: impl Into<String>, factory: F) -> Self {
        Self {
            inner_name: inner_name.into(),
            factory,
        }
    }
}

impl<F> DecoderStage for FourByFourDecoder<F>
where
    F: FnMut() -> Box<dyn DecoderStage> + Send,
{
    fn name(&self) -> &str {
        &self.inner_name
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
            let out_raw = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let in_size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            if out_raw == 0 && in_size == 0 {
                break;
            }

            let is_stored = (out_raw & FOUR_BY_FOUR_STORED_FLAG) != 0;
            let out_size = (out_raw & !FOUR_BY_FOUR_STORED_FLAG) as usize;
            if out_size > MAX_4X4_CHUNK || in_size > MAX_4X4_CHUNK {
                return Err(StageError::LimitExceeded {
                    codec: format!("4x4:{}", self.inner_name),
                    detail: format!(
                        "4x4 chunk sizes (out={out_size}, in={in_size}) exceed cap {MAX_4X4_CHUNK}"
                    ),
                });
            }

            let mut chunk_in = vec![0u8; in_size];
            input
                .read_exact(&mut chunk_in)
                .map_err(|e| StageError::CorruptStream {
                    codec: format!("4x4:{}", self.inner_name),
                    detail: format!("truncated 4x4 chunk payload: {e}"),
                })?;

            if is_stored {
                if in_size != out_size {
                    return Err(StageError::CorruptStream {
                        codec: format!("4x4:{}", self.inner_name),
                        detail: format!(
                            "stored 4x4 chunk size mismatch: in={in_size} != out={out_size}"
                        ),
                    });
                }
                output
                    .write_all(&chunk_in)
                    .map_err(|source| StageError::Io {
                        codec: format!("4x4:{}", self.inner_name),
                        source,
                    })?;
                total_written = total_written.saturating_add(out_size as u64);
                continue;
            }

            let mut stage = (self.factory)();
            let mut chunk_out = Vec::with_capacity(out_size);
            let decoded = stage.decode(&mut Cursor::new(&chunk_in), &mut chunk_out)?;
            if decoded as usize != out_size || chunk_out.len() != out_size {
                return Err(StageError::CorruptStream {
                    codec: format!("4x4:{}", self.inner_name),
                    detail: format!(
                        "4x4 chunk decoded {} bytes, header expected {out_size}",
                        chunk_out.len()
                    ),
                });
            }
            output
                .write_all(&chunk_out)
                .map_err(|source| StageError::Io {
                    codec: format!("4x4:{}", self.inner_name),
                    source,
                })?;
            total_written = total_written.saturating_add(out_size as u64);
        }

        output.flush().map_err(|source| StageError::Io {
            codec: format!("4x4:{}", self.inner_name),
            source,
        })?;
        Ok(total_written)
    }
}

/// Encodes `data` into FreeArc `4x4` chunk framing using per-chunk compressor `compress_chunk`.
///
/// Automatically emits stored raw chunks (bit 31 set) when compressed output >= original chunk size.
pub fn encode_4x4<F>(
    data: &[u8],
    chunk_size: usize,
    mut compress_chunk: F,
) -> Result<Vec<u8>, StageError>
where
    F: FnMut(&[u8]) -> Result<Vec<u8>, StageError>,
{
    let step = chunk_size.clamp(1024, MAX_4X4_CHUNK);
    let mut out = Vec::new();
    for chunk in data.chunks(step) {
        let comp = compress_chunk(chunk)?;
        if comp.len() >= chunk.len() {
            let flagged = (chunk.len() as u32) | FOUR_BY_FOUR_STORED_FLAG;
            out.extend_from_slice(&flagged.to_le_bytes());
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            out.extend_from_slice(chunk);
        } else {
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&comp);
        }
    }
    out.extend_from_slice(&[0u8; 8]);
    Ok(out)
}

fn read_exact_or_eof(input: &mut dyn Read, buf: &mut [u8]) -> Result<bool, StageError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = input
            .read(&mut buf[filled..])
            .map_err(|source| StageError::Io {
                codec: "4x4".to_owned(),
                source,
            })?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(StageError::CorruptStream {
                codec: "4x4".to_owned(),
                detail: "unexpected EOF inside 4x4 chunk header".to_owned(),
            });
        }
        filled += n;
    }
    Ok(true)
}
