#![forbid(unsafe_code)]
//! Pure-Rust LZMA1 (raw FreeArc params) and LZMA2 streaming decoders.

use std::io::{Read, Write};

use lzma_rust2::{LZMA2Options, LZMA2Reader, LZMA2Writer, LZMAOptions, LZMAReader, LZMAWriter};

use crate::{DecoderStage, StageError, IO_BUF_SIZE};

/// Maximum dictionary size permitted for LZMA streams (256 MiB).
const MAX_DICT_SIZE: u32 = 256 * 1024 * 1024;

/// Streaming raw LZMA1 decoder supporting FreeArc parameter strings (`d*`, `lc*`, `lp*`, `pb*`).
#[derive(Debug, Clone)]
pub struct Lzma1Decoder {
    lc: u32,
    lp: u32,
    pb: u32,
    dict_size: u32,
}

impl Default for Lzma1Decoder {
    fn default() -> Self {
        Self {
            lc: 3,
            lp: 0,
            pb: 2,
            dict_size: 8 * 1024 * 1024,
        }
    }
}

impl Lzma1Decoder {
    /// Constructs an [`Lzma1Decoder`] from parsed FreeArc stage parameters.
    #[must_use]
    pub fn from_params(params: &[String]) -> Self {
        let mut dec = Self::default();
        for p in params {
            let lower = p.trim().to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("lc").and_then(|s| s.parse::<u32>().ok()) {
                if v <= 8 {
                    dec.lc = v;
                }
            } else if let Some(v) = lower.strip_prefix("lp").and_then(|s| s.parse::<u32>().ok()) {
                if v <= 4 {
                    dec.lp = v;
                }
            } else if let Some(v) = lower.strip_prefix("pb").and_then(|s| s.parse::<u32>().ok()) {
                if v <= 4 {
                    dec.pb = v;
                }
            } else if let Some(sz) = lower.strip_prefix('d').and_then(parse_dict_size) {
                dec.dict_size = sz.clamp(4096, MAX_DICT_SIZE);
            }
        }
        dec
    }
}

impl DecoderStage for Lzma1Decoder {
    fn name(&self) -> &'static str {
        "lzma"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut reader = LZMAReader::new(
            input,
            u64::MAX,
            self.lc,
            self.lp,
            self.pb,
            self.dict_size,
            None,
        )
        .map_err(|e| StageError::CorruptStream {
            codec: "lzma".to_owned(),
            detail: e.to_string(),
        })?;
        copy_stream("lzma", &mut reader, output)
    }
}

/// Streaming LZMA2 decoder supporting dictionary size parameter `d*`.
#[derive(Debug, Clone)]
pub struct Lzma2Decoder {
    dict_size: u32,
}

impl Default for Lzma2Decoder {
    fn default() -> Self {
        Self {
            dict_size: 8 * 1024 * 1024,
        }
    }
}

impl Lzma2Decoder {
    /// Constructs an [`Lzma2Decoder`] from parsed FreeArc stage parameters.
    #[must_use]
    pub fn from_params(params: &[String]) -> Self {
        let mut dict_size = 8 * 1024 * 1024;
        for p in params {
            let lower = p.trim().to_ascii_lowercase();
            if let Some(sz) = lower.strip_prefix('d').and_then(parse_dict_size) {
                dict_size = sz.clamp(4096, MAX_DICT_SIZE);
            }
        }
        Self { dict_size }
    }
}

impl DecoderStage for Lzma2Decoder {
    fn name(&self) -> &'static str {
        "lzma2"
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        let mut reader = LZMA2Reader::new(input, self.dict_size, None);
        copy_stream("lzma2", &mut reader, output)
    }
}

/// Compresses `data` into a raw LZMA1 stream with end marker (for tests).
pub fn encode_lzma1_raw(data: &[u8]) -> Result<Vec<u8>, StageError> {
    let mut opts = LZMAOptions::with_preset(3);
    opts.dict_size = 1024 * 1024;
    opts.lc = 3;
    opts.lp = 0;
    opts.pb = 2;
    let mut out = Vec::new();
    let mut writer =
        LZMAWriter::new_no_header(&mut out, &opts, true).map_err(|e| StageError::CorruptStream {
            codec: "lzma".to_owned(),
            detail: e.to_string(),
        })?;
    writer.write_all(data).map_err(|source| StageError::Io {
        codec: "lzma".to_owned(),
        source,
    })?;
    writer.finish().map_err(|source| StageError::Io {
        codec: "lzma".to_owned(),
        source,
    })?;
    Ok(out)
}

/// Compresses `data` into an LZMA2 stream (for tests and benchmarks).
pub fn encode_lzma2(data: &[u8]) -> Result<Vec<u8>, StageError> {
    let opts = LZMA2Options::with_preset(3);
    let mut out = Vec::new();
    let mut writer = LZMA2Writer::new(&mut out, opts);
    writer.write_all(data).map_err(|source| StageError::Io {
        codec: "lzma2".to_owned(),
        source,
    })?;
    writer.finish().map_err(|source| StageError::Io {
        codec: "lzma2".to_owned(),
        source,
    })?;
    Ok(out)
}

fn copy_stream(
    codec: &str,
    reader: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<u64, StageError> {
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| StageError::CorruptStream {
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

fn parse_dict_size(s: &str) -> Option<u32> {
    let (num_str, mult) = if let Some(r) = s.strip_suffix('k') {
        (r, 1024u64)
    } else if let Some(r) = s.strip_suffix('m') {
        (r, 1024u64 * 1024)
    } else if let Some(r) = s.strip_suffix('g') {
        (r, 1024u64 * 1024 * 1024)
    } else {
        (s, 1u64)
    };
    let v: u64 = num_str.parse().ok()?;
    u32::try_from(v.checked_mul(mult)?).ok()
}
