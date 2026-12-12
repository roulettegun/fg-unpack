#![forbid(unsafe_code)]
//! Parser for FreeArc `arc.ini` external compressor and method-alias definitions.

use std::collections::BTreeMap;
use std::path::Path;

use crate::format::ParseError;

/// I/O transport mode expected by an external compressor command template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoMode {
    /// Streams via standard input/output (`<stdin>` / `<stdout>`).
    Stdio,
    /// Requires temporary files substituted via `$$arcpackedfile$$` / `$$arcdatafile$$`.
    TempFiles,
}

/// Configuration for a single `[External compressor:<name>]` section in `arc.ini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCompressor {
    /// Canonical lowercase compressor name.
    pub name: String,
    /// Optional binary header magic defined in `arc.ini`.
    pub header: Option<String>,
    /// Command line used during extraction (`unpackcmd`).
    pub unpack_cmd: String,
    /// Command line used during packing (`packcmd`), if present.
    pub pack_cmd: Option<String>,
    /// Optional `datafile` template (e.g. `$$arcdatafile$$.tmp`).
    pub datafile: Option<String>,
    /// Optional `packedfile` template (e.g. `$$arcpackedfile$$.tmp`).
    pub packedfile: Option<String>,
    /// Default parameters appended when omitted.
    pub default_params: Option<String>,
    /// Input/output transport mode inferred from `unpackcmd` and `datafile`/`packedfile`.
    pub io_mode: IoMode,
}

/// Parsed representation of a FreeArc `arc.ini` configuration file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArcIni {
    compressors: BTreeMap<String, ExternalCompressor>,
    method_aliases: BTreeMap<String, String>,
}

impl ArcIni {
    /// Loads and parses an `arc.ini` file from disk.
    pub fn from_file(path: &Path) -> Result<Self, ParseError> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            ParseError::Io(format!("failed to read arc.ini {}: {e}", path.display()))
        })?;
        Self::parse(&content)
    }

    /// Parses `arc.ini` INI content.
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum SectionKind {
            Other,
            CompressionMethods,
            ExternalCompressor,
        }

        let mut ini = Self::default();
        let mut kind = SectionKind::Other;
        let mut current_name = String::new();
        let mut current_kv: BTreeMap<String, String> = BTreeMap::new();

        let flush_compressor =
            |names_raw: &str, kv: &BTreeMap<String, String>, out: &mut Self| -> Result<(), ParseError> {
                if names_raw.is_empty() {
                    return Ok(());
                }
                let Some(unpack_cmd) = kv.get("unpackcmd").cloned() else {
                    return Ok(());
                };
                if unpack_cmd.trim().is_empty() {
                    return Err(ParseError::InvalidArcIni(format!(
                        "empty unpackcmd for external compressor {names_raw:?}"
                    )));
                }
                let io_mode = infer_io_mode(&unpack_cmd, kv);
                for part in names_raw.split(',') {
                    let comp = part.trim().to_ascii_lowercase();
                    if comp.is_empty() {
                        continue;
                    }
                    out.compressors.insert(
                        comp.clone(),
                        ExternalCompressor {
                            name: comp,
                            header: kv.get("header").cloned(),
                            unpack_cmd: unpack_cmd.clone(),
                            pack_cmd: kv.get("packcmd").cloned(),
                            datafile: kv.get("datafile").cloned(),
                            packedfile: kv.get("packedfile").cloned(),
                            default_params: kv.get("default").cloned(),
                            io_mode,
                        },
                    );
                }
                Ok(())
            };

        for raw_line in input.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                if kind == SectionKind::ExternalCompressor {
                    flush_compressor(&current_name, &current_kv, &mut ini)?;
                    current_name.clear();
                    current_kv.clear();
                }
                let sec = line[1..line.len() - 1].trim();
                let sec_lower = sec.to_ascii_lowercase();
                if sec_lower == "compression methods" {
                    kind = SectionKind::CompressionMethods;
                } else if let Some(rest) = sec_lower.strip_prefix("external compressor:") {
                    let comp_name = rest.trim();
                    if comp_name.is_empty() {
                        return Err(ParseError::InvalidArcIni(
                            "empty external compressor section name".to_owned(),
                        ));
                    }
                    kind = SectionKind::ExternalCompressor;
                    comp_name.clone_into(&mut current_name);
                } else {
                    kind = SectionKind::Other;
                }
                continue;
            }

            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            match kind {
                SectionKind::CompressionMethods => {
                    ini.method_aliases.insert(key, val);
                }
                SectionKind::ExternalCompressor => {
                    current_kv.insert(key, val);
                }
                SectionKind::Other => {}
            }
        }

        if kind == SectionKind::ExternalCompressor {
            flush_compressor(&current_name, &current_kv, &mut ini)?;
        }

        Ok(ini)
    }

    /// Returns `true` if `name` is defined under `[External compressor:<name>]`.
    #[must_use]
    pub fn has_external(&self, name: &str) -> bool {
        self.compressors
            .contains_key(&name.to_ascii_lowercase())
    }

    /// Looks up an external compressor definition by name (case-insensitive).
    #[must_use]
    pub fn get_external(&self, name: &str) -> Option<&ExternalCompressor> {
        self.compressors.get(&name.to_ascii_lowercase())
    }

    /// Returns an iterator over all configured external compressors.
    pub fn externals(&self) -> impl Iterator<Item = &ExternalCompressor> {
        self.compressors.values()
    }

    /// Expands `[Compression methods]` aliases recursively up to `max_depth`.
    pub fn expand_method_aliases(&self, chain: &str, max_depth: usize) -> Result<String, ParseError> {
        let mut current = chain.to_owned();
        for _ in 0..max_depth {
            let mut changed = false;
            let mut out_parts = Vec::new();
            for part in current.split('+') {
                let p = part.trim();
                let key = p.split(':').next().unwrap_or(p).to_ascii_lowercase();
                if !p.contains(':') {
                    if let Some(alias) = self.method_aliases.get(&key) {
                        out_parts.push(alias.clone());
                        changed = true;
                        continue;
                    }
                }
                out_parts.push(p.to_owned());
            }
            current = out_parts.join("+");
            if !changed {
                return Ok(current);
            }
        }
        Err(ParseError::LimitExceeded(
            "arc.ini method alias recursion limit exceeded".to_owned(),
        ))
    }
}

fn infer_io_mode(unpack_cmd: &str, kv: &BTreeMap<String, String>) -> IoMode {
    let lower = unpack_cmd.to_ascii_lowercase();
    if lower.contains("$$arcpackedfile$$") || lower.contains("$$arcdatafile$$") {
        return IoMode::TempFiles;
    }
    let datafile_temp = kv
        .get("datafile")
        .is_some_and(|v| v.contains("$$arcdatafile$$"));
    let packed_temp = kv
        .get("packedfile")
        .is_some_and(|v| v.contains("$$arcpackedfile$$"));
    if datafile_temp || packed_temp {
        IoMode::TempFiles
    } else {
        IoMode::Stdio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_and_tempfile_compressors_and_aliases() {
        let ini_text = r"
; FitGirl style arc.ini
[Compression methods]
fgbest = xtool:mzlib+srep+lolz

[External compressor:xtool]
header = 0
unpackcmd = xtool.exe decode -t100p - - <stdin> <stdout>

[External compressor:lolz]
header = 0
datafile = $$arcdatafile$$.tmp
packedfile = $$arcpackedfile$$.tmp
unpackcmd = cls-lolz_x64.exe {options} $$arcpackedfile$$ $$arcdatafile$$
";
        let ini = ArcIni::parse(ini_text).unwrap();
        let xtool = ini.get_external("XTOOL").unwrap();
        assert_eq!(xtool.io_mode, IoMode::Stdio);
        let lolz = ini.get_external("lolz").unwrap();
        assert_eq!(lolz.io_mode, IoMode::TempFiles);
        let expanded = ini.expand_method_aliases("fgbest", 8).unwrap();
        assert_eq!(expanded, "xtool:mzlib+srep+lolz");
    }

    #[test]
    fn detects_cyclic_method_aliases() {
        let ini_text = r"
[Compression methods]
a = b+lzma
b = a+zstd
";
        let ini = ArcIni::parse(ini_text).unwrap();
        assert!(matches!(
            ini.expand_method_aliases("a", 4),
            Err(ParseError::LimitExceeded(_))
        ));
    }
}
