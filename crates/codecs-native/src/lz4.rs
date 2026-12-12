#![forbid(unsafe_code)]
//! Pure-Rust LZ4 frame streaming decoder.

use std::io::{Read, Write};

use lz4_flex::frame::{FrameDecoder, FrameEncoder};

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Streaming pure-Rust LZ4 frame decoder powered by `lz4_flex`.
#[derive(Debug, Default)]
pub struct Lz4Decoder;

impl DecoderStage for Lz4Decoder {
    fn name(&self) -> &'static str {
        "lz4"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut decoder = FrameDecoder::new(input);
        let mut buf = vec![0u8; IO_BUF_SIZE];
        let mut total = 0u64;
        loop {
            let n = decoder.read(&mut buf).map_err(|e| StageError::CorruptStream {
                codec: "lz4".to_owned(),
                detail: e.to_string(),
            })?;
            if n == 0 {
                break;
            }
            output
                .write_all(&buf[..n])
                .map_err(|source| StageError::Io {
                    codec: "lz4".to_owned(),
                    source,
                })?;
            total = total.saturating_add(n as u64);
        }
        output.flush().map_err(|source| StageError::Io {
            codec: "lz4".to_owned(),
            source,
        })?;
        Ok(total)
    }
}

/// Compresses `data` into an LZ4 frame (for tests and benchmarks).
pub fn encode_lz4(data: &[u8]) -> Result<Vec<u8>, StageError> {
    let mut enc = FrameEncoder::new(Vec::new());
    enc.write_all(data).map_err(|source| StageError::Io {
        codec: "lz4".to_owned(),
        source,
    })?;
    enc.finish().map_err(|e| StageError::CorruptStream {
        codec: "lz4".to_owned(),
        detail: e.to_string(),
    })
}
