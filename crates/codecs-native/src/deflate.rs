#![forbid(unsafe_code)]
//! Pure-Rust Zlib and raw Deflate streaming decoders (`flate2` `rust_backend`).

use std::io::{BufReader, Read, Write};

use flate2::bufread::{DeflateDecoder, ZlibDecoder};
use flate2::write::{DeflateEncoder, ZlibEncoder};
use flate2::Compression;

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Streaming Zlib decoder (RFC 1950).
#[derive(Debug, Default)]
pub struct ZlibDecoderStage;

impl DecoderStage for ZlibDecoderStage {
    fn name(&self) -> &'static str {
        "zlib"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut decoder = ZlibDecoder::new(BufReader::with_capacity(IO_BUF_SIZE, input));
        copy_flate("zlib", &mut decoder, output)
    }
}

/// Streaming raw Deflate decoder (RFC 1951).
#[derive(Debug, Default)]
pub struct RawDeflateDecoderStage;

impl DecoderStage for RawDeflateDecoderStage {
    fn name(&self) -> &'static str {
        "deflate"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut decoder = DeflateDecoder::new(BufReader::with_capacity(IO_BUF_SIZE, input));
        copy_flate("deflate", &mut decoder, output)
    }
}

/// Compresses `data` using Zlib (for tests and benchmarks).
pub fn encode_zlib(data: &[u8]) -> Result<Vec<u8>, StageError> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(data).map_err(|source| StageError::Io {
        codec: "zlib".to_owned(),
        source,
    })?;
    enc.finish().map_err(|source| StageError::Io {
        codec: "zlib".to_owned(),
        source,
    })
}

/// Compresses `data` using raw Deflate (for tests and benchmarks).
pub fn encode_deflate(data: &[u8]) -> Result<Vec<u8>, StageError> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(data).map_err(|source| StageError::Io {
        codec: "deflate".to_owned(),
        source,
    })?;
    enc.finish().map_err(|source| StageError::Io {
        codec: "deflate".to_owned(),
        source,
    })
}

fn copy_flate(
    codec: &str,
    decoder: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<u64, StageError> {
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = decoder.read(&mut buf).map_err(|e| StageError::CorruptStream {
            codec: codec.to_owned(),
            detail: e.to_string(),
        })?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|source| StageError::Io {
                codec: codec.to_owned(),
                source,
            })?;
        total = total.saturating_add(n as u64);
    }
    output.flush().map_err(|source| StageError::Io {
        codec: codec.to_owned(),
        source,
    })?;
    Ok(total)
}
