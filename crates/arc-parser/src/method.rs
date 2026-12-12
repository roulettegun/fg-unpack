#![forbid(unsafe_code)]
//! FreeArc method-chain parser supporting `4x4:<codec>` wrappers and standard filters.

use crate::arc_ini::ArcIni;
use crate::format::ParseError;

/// Maximum number of chained stages permitted in a single FreeArc method string.
pub const MAX_CHAIN_DEPTH: usize = 32;

/// Execution classification for a FreeArc compression stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    /// Implemented purely in native ARM64 Rust (`codecs-native`).
    Native,
    /// Requires an external Windows/Wine/Rosetta 2 shim (`codecs-shim`).
    ExternalShim,
}

/// Optional `4x4:<codec>` multi-threaded wrapper metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrapperSpec {
    /// Wrapper name (e.g., `"4x4"`).
    pub name: String,
    /// Wrapper parameters before the inner codec (e.g., `["b32m", "t4"]`).
    pub params: Vec<String>,
}

/// A single compression stage inside a FreeArc method chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSpec {
    /// Original stage string as written in the archive (e.g., `"4x4:b32m:lzma:max"`).
    pub raw: String,
    /// Effective codec name (e.g., `"lzma"`, `"srep"`, `"lolz"`, `"xtool"`, `"delta"`).
    pub name: String,
    /// Codec-specific parameters (e.g., `["dt", "dtb1", "d64m"]`).
    pub params: Vec<String>,
    /// Optional `4x4` wrapper around the effective codec.
    pub wrapper: Option<WrapperSpec>,
    /// Default classification (before `arc.ini` overrides).
    pub kind: StageKind,
}

/// Parsed FreeArc method chain in compression order (first applied -> last applied).
///
/// Decompression executes [`MethodChain::decompression_stages`] in reverse order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodChain {
    /// Original chain string.
    pub raw: String,
    /// Stages in compression order.
    pub stages: Vec<StageSpec>,
}

impl MethodChain {
    /// Returns stages in **decompression order** (reverse of compression).
    pub fn decompression_stages(&self) -> impl Iterator<Item = &StageSpec> {
        self.stages.iter().rev()
    }
}

/// Parses a `+`-delimited FreeArc method chain (e.g. `xtool:mzlib+srep:m3f+lolz:dt:d64m`).
///
/// Supports `4x4:<codec>[:params]` wrapper syntax and recognizes standard FreeArc
/// preprocessors/filters (`delta`, `rep`, `exe`, `exe2`, `mm`, `dispack*`).
/// Resolves `[Compression methods]` aliases and `[External compressor:*]` overrides
/// when `arc_ini` is provided.
pub fn parse_method_chain(raw: &str, arc_ini: Option<&ArcIni>) -> Result<MethodChain, ParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ParseError::InvalidMethod("empty method chain".to_owned()));
    }

    let expanded = if let Some(ini) = arc_ini {
        ini.expand_method_aliases(trimmed, 8)?
    } else {
        trimmed.to_owned()
    };

    let parts: Vec<&str> = expanded.split('+').collect();
    if parts.len() > MAX_CHAIN_DEPTH {
        return Err(ParseError::LimitExceeded(format!(
            "method chain depth {} exceeds cap {MAX_CHAIN_DEPTH}",
            parts.len()
        )));
    }

    let mut stages = Vec::with_capacity(parts.len());
    for part in parts {
        let token = part.trim();
        if token.is_empty() {
            return Err(ParseError::InvalidMethod(format!(
                "empty stage in chain {raw:?}"
            )));
        }
        stages.push(parse_single_stage(token, arc_ini)?);
    }

    Ok(MethodChain {
        raw: trimmed.to_owned(),
        stages,
    })
}

fn parse_single_stage(token: &str, arc_ini: Option<&ArcIni>) -> Result<StageSpec, ParseError> {
    let mut segs: Vec<&str> = token.split(':').collect();
    let head = segs.remove(0).trim().to_ascii_lowercase();
    if head.is_empty() {
        return Err(ParseError::InvalidMethod(format!(
            "missing codec name in {token:?}"
        )));
    }

    // Handle `4x4:[wrapper_params...]:<inner_codec>[:inner_params...]`
    if head == "4x4" {
        let (wrapper_params, inner_name, inner_params) = split_4x4_wrapper(&segs, token)?;
        let kind = classify_codec(&inner_name, &inner_params, arc_ini);
        return Ok(StageSpec {
            raw: token.to_owned(),
            name: inner_name,
            params: inner_params,
            wrapper: Some(WrapperSpec {
                name: "4x4".to_owned(),
                params: wrapper_params,
            }),
            kind,
        });
    }

    let params: Vec<String> = segs
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let kind = classify_codec(&head, &params, arc_ini);
    Ok(StageSpec {
        raw: token.to_owned(),
        name: head,
        params,
        wrapper: None,
        kind,
    })
}

fn split_4x4_wrapper(
    segs: &[&str],
    full_token: &str,
) -> Result<(Vec<String>, String, Vec<String>), ParseError> {
    // Wrapper options in FreeArc `4x4` look like `b32m`, `t4`, `c1`, `r0`, `s`.
    // The first segment that is NOT a 4x4 wrapper option is the wrapped inner codec.
    let mut wrapper_params = Vec::new();
    let mut inner_idx = None;
    for (idx, seg) in segs.iter().enumerate() {
        let s = seg.trim();
        if s.is_empty() {
            continue;
        }
        if is_4x4_wrapper_param(s) {
            wrapper_params.push(s.to_owned());
        } else {
            inner_idx = Some(idx);
            break;
        }
    }

    let Some(idx) = inner_idx else {
        return Err(ParseError::InvalidMethod(format!(
            "4x4 wrapper missing inner codec in {full_token:?}"
        )));
    };

    let inner_name = segs[idx].trim().to_ascii_lowercase();
    let inner_params = segs[idx + 1..]
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    Ok((wrapper_params, inner_name, inner_params))
}

fn is_4x4_wrapper_param(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    if lower == "s" {
        return true;
    }
    let Some(first) = lower.as_bytes().first() else {
        return false;
    };
    matches!(first, b'b' | b't' | b'c' | b'r' | b'i')
        && lower.len() >= 2
        && lower.as_bytes()[1].is_ascii_digit()
}

fn classify_codec(name: &str, params: &[String], arc_ini: Option<&ArcIni>) -> StageKind {
    // Explicit external compressor definition in arc.ini overrides built-in defaults
    // (unless it's natively supported `srep` without an unsupported flag).
    if let Some(ini) = arc_ini {
        if ini.has_external(name) && !is_natively_supported_srep(name, params) {
            return StageKind::ExternalShim;
        }
    }

    match name {
        "storing" | "store" | "delta" | "exe" | "bcj" | "lzma" | "lzma2" | "zstd" | "lz4"
        | "zlib" | "deflate" => StageKind::Native,
        "srep" => {
            if is_natively_supported_srep(name, params) {
                StageKind::Native
            } else {
                StageKind::ExternalShim
            }
        }
        // Standard FreeArc filters and proprietaryFitGirl/CLS stages route to external shim
        // unless natively implemented later via DecoderStage.
        _ => StageKind::ExternalShim,
    }
}

/// Returns `true` when `srep` parameters are supported by the pure-Rust SREP 3.92 decoder.
///
/// `m3f` and `m3yf` share standard forward SREP 3.92 framing (`-y` is an overwrite flag),
/// whereas `m5f`/`m4f` future-LZ or `vmem`/`vmfile` virtual-memory modes require an external
/// `srep` shim when configured; the pipeline also catches unsupported headers dynamically at runtime.
#[must_use]
pub fn is_natively_supported_srep(name: &str, params: &[String]) -> bool {
    if name != "srep" {
        return false;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complex_fitgirl_chain_and_reverses_for_decode() {
        let chain = parse_method_chain("xtool:mzlib+srep:m3f+lolz:dt:dtb1:d64m", None).unwrap();
        assert_eq!(chain.stages.len(), 3);
        assert_eq!(chain.stages[0].name, "xtool");
        assert_eq!(chain.stages[0].kind, StageKind::ExternalShim);
        assert_eq!(chain.stages[1].name, "srep");
        assert_eq!(chain.stages[1].kind, StageKind::Native);
        assert_eq!(chain.stages[2].name, "lolz");
        assert_eq!(chain.stages[2].params, vec!["dt", "dtb1", "d64m"]);
        assert_eq!(chain.stages[2].kind, StageKind::ExternalShim);

        let decode_order: Vec<&str> = chain
            .decompression_stages()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(decode_order, vec!["lolz", "srep", "xtool"]);
    }

    #[test]
    fn parses_4x4_wrapper_and_standard_filters() {
        let chain =
            parse_method_chain("exe2+delta+rep:512m+4x4:b32m:t4:lzma:max", None).unwrap();
        assert_eq!(chain.stages.len(), 4);
        assert_eq!(chain.stages[0].name, "exe2");
        assert_eq!(chain.stages[1].name, "delta");
        assert_eq!(chain.stages[2].name, "rep");
        assert_eq!(chain.stages[3].name, "lzma");
        assert_eq!(chain.stages[3].params, vec!["max"]);
        assert_eq!(chain.stages[3].kind, StageKind::Native);
        let wrapper = chain.stages[3].wrapper.as_ref().expect("4x4 wrapper");
        assert_eq!(wrapper.name, "4x4");
        assert_eq!(wrapper.params, vec!["b32m", "t4"]);
    }

    #[test]
    fn parses_dispack_and_srep_m3yf() {
        let chain = parse_method_chain("srep:m3yf+dispack070+delta+rzs", None).unwrap();
        assert_eq!(chain.stages[0].name, "srep");
        assert_eq!(chain.stages[0].kind, StageKind::Native);
        assert_eq!(chain.stages[1].name, "dispack070");
        assert_eq!(chain.stages[2].name, "delta");
        assert_eq!(chain.stages[3].name, "rzs");

        let vm_chain = parse_method_chain("srep:m5f+srep:vmem", None).unwrap();
        assert_eq!(vm_chain.stages[0].kind, StageKind::ExternalShim);
        assert_eq!(vm_chain.stages[1].kind, StageKind::ExternalShim);
    }

    #[test]
    fn rejects_empty_and_overly_deep_chains() {
        assert!(parse_method_chain("", None).is_err());
        assert!(parse_method_chain("lzma++zstd", None).is_err());
        assert!(parse_method_chain("4x4:b32m", None).is_err());

        let deep = vec!["lzma"; MAX_CHAIN_DEPTH + 1].join("+");
        assert!(matches!(
            parse_method_chain(&deep, None),
            Err(ParseError::LimitExceeded(_))
        ));
    }
}
