#![forbid(unsafe_code)]
//! Native ARM64 streaming decoders including pure-Rust SREP 3.92, LZMA1/2, Zstd, LZ4, and Deflate.

pub mod bcj;
pub mod deflate;
pub mod delta;
pub mod four_by_four;
pub mod lz4;
pub mod lzma;
pub mod srep;
pub mod storing;
pub mod zstd;

use std::io::{Read, Write};

use thiserror::Error;

/// Default streaming I/O buffer size (2 MiB), tuned for Apple Silicon L2/SLC throughput.
pub const IO_BUF_SIZE: usize = 2 * 1024 * 1024;

/// Errors emitted by native or shim [`DecoderStage`] implementations.
#[derive(Debug, Error)]
pub enum StageError {
    /// Underlying read/write I/O failure.
    #[error("codec {codec} I/O error: {source}")]
    Io {
        /// Codec stage name.
        codec: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
    /// Malformed or corrupted compressed stream.
    #[error("codec {codec} corrupt stream: {detail}")]
    CorruptStream {
        /// Codec stage name.
        codec: String,
        /// Diagnostic reason.
        detail: String,
    },
    /// Stream uses an unsupported sub-mode or feature (e.g. `srep:m5f` future-LZ).
    #[error("codec {codec} unsupported mode: {detail}")]
    UnsupportedMode {
        /// Codec stage name.
        codec: String,
        /// Why native decoding cannot handle this stream.
        detail: String,
        /// True when an external shim (`srep.exe`) can handle this mode as a fallback.
        fallback_eligible: bool,
    },
    /// External shim subprocess failure, timeout, or missing tool binary.
    #[error("external shim error for {codec}: {detail}")]
    ShimFailure {
        /// Codec stage name.
        codec: String,
        /// Failure detail.
        detail: String,
    },
    /// Safety cap or memory limit exceeded.
    #[error("codec {codec} limit exceeded: {detail}")]
    LimitExceeded {
        /// Codec stage name.
        codec: String,
        /// Limit detail.
        detail: String,
    },
}

/// Unified streaming decompression stage interface.
///
/// Both pure-Rust native codecs (`codecs-native`) and Wine/Rosetta 2 subprocess
/// workers (`codecs-shim`) implement this trait so shims can be replaced incrementally
/// with zero pipeline changes.
pub trait DecoderStage: Send {
    /// Human-readable codec stage name (e.g., `"srep"`, `"lzma2"`, `"lolz"`).
    fn name(&self) -> &str;

    /// Reads compressed bytes from `input` and writes decompressed bytes to `output`.
    ///
    /// Returns the total uncompressed byte count written to `output`.
    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError>;
}

/// Returns `true` when `srep` parameters are supported by the pure-Rust SREP 3.92 decoder.
#[must_use]
pub fn is_natively_supported_srep(params: &[String]) -> bool {
    for p in params {
        let lower = p.to_ascii_lowercase();
        if lower.contains("m5f")
            || lower.contains("m4f")
            || lower.contains("vmem")
            || lower.contains("vmfile")
        {
            return false;
        }
    }
    true
}

/// Constructs a pure-Rust [`DecoderStage`] for a native codec name + params, if supported.
///
/// Returns `None` when the stage requires an external shim (including SREP modes
/// flagged as requiring an external shim such as `m5f` or `m3yf`).
#[must_use]
pub fn build_native_stage(
    codec_name: &str,
    params: &[String],
    srep_ram_budget: usize,
) -> Option<Box<dyn DecoderStage>> {
    match codec_name {
        "storing" | "store" => Some(Box::new(storing::StoringDecoder)),
        "delta" => Some(Box::new(delta::DeltaDecoder::from_params(params))),
        "exe" | "bcj" => Some(Box::new(bcj::BcjX86Decoder)),
        "lzma" => Some(Box::new(lzma::Lzma1Decoder::from_params(params))),
        "lzma2" => Some(Box::new(lzma::Lzma2Decoder::from_params(params))),
        "zstd" => Some(Box::new(zstd::ZstdDecoder)),
        "lz4" => Some(Box::new(lz4::Lz4Decoder)),
        "zlib" => Some(Box::new(deflate::ZlibDecoderStage)),
        "deflate" => Some(Box::new(deflate::RawDeflateDecoderStage)),
        "srep" => {
            if is_natively_supported_srep(params) {
                Some(Box::new(srep::SrepDecoder::new(srep_ram_budget)))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Constructs a native [`DecoderStage`], wrapping it in [`four_by_four::FourByFourDecoder`]
/// when `wrapper_name == Some("4x4")`.
#[must_use]
pub fn build_wrapped_native_stage(
    codec_name: &str,
    params: &[String],
    wrapper_name: Option<&str>,
    srep_ram_budget: usize,
) -> Option<Box<dyn DecoderStage>> {
    // Verify inner stage is natively supported first.
    let inner = build_native_stage(codec_name, params, srep_ram_budget)?;
    if wrapper_name == Some("4x4") {
        let name_owned = codec_name.to_owned();
        let params_owned = params.to_vec();
        Some(Box::new(four_by_four::FourByFourDecoder::new(
            codec_name,
            move || {
                build_native_stage(&name_owned, &params_owned, srep_ram_budget)
                    .expect("validated native inner codec")
            },
        )))
    } else {
        Some(inner)
    }
}
