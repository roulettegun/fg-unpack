#![forbid(unsafe_code)]
//! Pure-Rust x86 BCJ (`exe` / `bcj`) relative-to-absolute call/jump inverse filter.

use std::io::{Read, Write};

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Streaming x86 BCJ inverse filter for `exe` / `bcj` stages.
#[derive(Debug, Default)]
pub struct BcjX86Decoder;

impl DecoderStage for BcjX86Decoder {
    fn name(&self) -> &'static str {
        "exe"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        // Buffer stream in chunks preserving 4-byte boundary overlap for E8/E9 32-bit offsets.
        let mut buf = Vec::with_capacity(IO_BUF_SIZE + 8);
        let mut tmp = vec![0u8; IO_BUF_SIZE];
        let mut stream_pos: u32 = 0;
        let mut total_written: u64 = 0;

        loop {
            let n = input.read(&mut tmp).map_err(|source| StageError::Io {
                codec: "exe".to_owned(),
                source,
            })?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let safe_len = buf.len().saturating_sub(4);
            if safe_len > 0 {
                let consumed = transform_bcj_x86(&mut buf[..safe_len + 4], stream_pos, false);
                output
                    .write_all(&buf[..consumed])
                    .map_err(|source| StageError::Io {
                        codec: "exe".to_owned(),
                        source,
                    })?;
                total_written = total_written.saturating_add(consumed as u64);
                stream_pos = stream_pos.wrapping_add(consumed as u32);
                buf.drain(..consumed);
            }
        }

        if !buf.is_empty() {
            let len = buf.len();
            transform_bcj_x86(&mut buf, stream_pos, false);
            output
                .write_all(&buf)
                .map_err(|source| StageError::Io {
                    codec: "exe".to_owned(),
                    source,
                })?;
            total_written = total_written.saturating_add(len as u64);
        }

        output.flush().map_err(|source| StageError::Io {
            codec: "exe".to_owned(),
            source,
        })?;
        Ok(total_written)
    }
}

/// Applies x86 BCJ forward (`encode = true`) or inverse (`encode = false`) conversion to `data`.
#[must_use]
pub fn encode_bcj_x86(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let _ = transform_bcj_x86(&mut out, 0, true);
    out
}

fn transform_bcj_x86(buf: &mut [u8], base_pos: u32, encode: bool) -> usize {
    if buf.len() < 5 {
        return buf.len();
    }
    let limit = buf.len() - 4;
    let mut i = 0usize;
    while i < limit {
        let op = buf[i];
        if op == 0xE8 || op == 0xE9 {
            let msb = buf[i + 4];
            if msb == 0x00 || msb == 0xFF {
                let src = u32::from_le_bytes([buf[i + 1], buf[i + 2], buf[i + 3], buf[i + 4]]);
                let rel_offset = base_pos.wrapping_add(i as u32).wrapping_add(5);
                let dst = if encode {
                    src.wrapping_add(rel_offset)
                } else {
                    src.wrapping_sub(rel_offset)
                };
                buf[i + 1..i + 5].copy_from_slice(&dst.to_le_bytes());
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    i
}
