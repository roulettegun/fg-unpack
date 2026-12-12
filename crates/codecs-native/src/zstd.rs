#![forbid(unsafe_code)]
//! Pure-Rust Zstandard (`zstd`) streaming decoder.

use std::io::{Read, Write};

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Streaming pure-Rust Zstd decoder powered by `ruzstd`.
#[derive(Debug, Default)]
pub struct ZstdDecoder;

impl DecoderStage for ZstdDecoder {
    fn name(&self) -> &'static str {
        "zstd"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut decoder = StreamingDecoder::new(input).map_err(|e| StageError::CorruptStream {
            codec: "zstd".to_owned(),
            detail: e.to_string(),
        })?;
        let mut buf = vec![0u8; IO_BUF_SIZE];
        let mut total = 0u64;
        loop {
            let n = decoder.read(&mut buf).map_err(|e| StageError::CorruptStream {
                codec: "zstd".to_owned(),
                detail: e.to_string(),
            })?;
            if n == 0 {
                break;
            }
            output
                .write_all(&buf[..n])
                .map_err(|source| StageError::Io {
                    codec: "zstd".to_owned(),
                    source,
                })?;
            total = total.saturating_add(n as u64);
        }
        output.flush().map_err(|source| StageError::Io {
            codec: "zstd".to_owned(),
            source,
        })?;
        Ok(total)
    }
}

/// Compresses `data` into a Zstandard frame using `ruzstd` (for tests and benchmarks).
#[must_use]
pub fn encode_zstd(data: &[u8]) -> Vec<u8> {
    compress_to_vec(data, CompressionLevel::Fastest)
}
