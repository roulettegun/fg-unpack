#![forbid(unsafe_code)]
//! Zero-overhead passthrough decoder for `storing` stages.

use std::io::{Read, Write};

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Streaming passthrough decoder for uncompressed FreeArc `storing` blocks.
#[derive(Debug, Default)]
pub struct StoringDecoder;

impl DecoderStage for StoringDecoder {
    fn name(&self) -> &'static str {
        "storing"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut buf = vec![0u8; IO_BUF_SIZE];
        let mut total = 0u64;
        loop {
            let n = input.read(&mut buf).map_err(|source| StageError::Io {
                codec: "storing".to_owned(),
                source,
            })?;
            if n == 0 {
                break;
            }
            output
                .write_all(&buf[..n])
                .map_err(|source| StageError::Io {
                    codec: "storing".to_owned(),
                    source,
                })?;
            total = total.saturating_add(n as u64);
        }
        output.flush().map_err(|source| StageError::Io {
            codec: "storing".to_owned(),
            source,
        })?;
        Ok(total)
    }
}
