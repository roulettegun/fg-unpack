#![forbid(unsafe_code)]
//! Safe subprocess argv builder, case-insensitive tool resolution, and macOS-to-Wine (`Z:\...`) paths.

use std::path::{Path, PathBuf};

use arc_parser::{ArcIni, ExternalCompressor, IoMode, StageSpec};

use crate::ShimError;

/// Built-in default shim command template for well-known FitGirl external codecs
/// when `--arc-ini` is omitted or does not define an explicit `[External compressor:*]` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltInShimTemplate {
    /// Canonical codec name.
    pub codec: &'static str,
    /// Candidate executable filenames probed in order inside `--tools-dir`.
    pub candidate_exes: &'static [&'static str],
    /// I/O transport mode (`Stdio` or `TempFiles`).
    pub io_mode: IoMode,
    /// Argument tokens (supporting `$$arcpackedfile$$` and `$$arcdatafile$$`).
    pub args_template: &'static [&'static str],
}

const BUILTIN_TEMPLATES: &[BuiltInShimTemplate] = &[
    BuiltInShimTemplate {
        codec: "lolz",
        candidate_exes: &["cls-lolz_x64.exe", "cls-lolz_x86.exe", "lolz.exe"],
        io_mode: IoMode::TempFiles,
        args_template: &["$$arcpackedfile$$", "$$arcdatafile$$"],
    },
    BuiltInShimTemplate {
        codec: "rzs",
        candidate_exes: &["rz.exe", "rz64.exe", "rzs.exe"],
        io_mode: IoMode::TempFiles,
        args_template: &["x", "-y", "$$arcpackedfile$$", "$$arcdatafile$$"],
    },
    BuiltInShimTemplate {
        codec: "xtool",
        candidate_exes: &["xtool.exe"],
        io_mode: IoMode::Stdio,
        args_template: &["decode", "-t100p", "-", "-"],
    },
    BuiltInShimTemplate {
        codec: "dispack070",
        candidate_exes: &["dispack070.exe", "dispack.exe"],
        io_mode: IoMode::TempFiles,
        args_template: &["d", "$$arcpackedfile$$", "$$arcdatafile$$"],
    },
    BuiltInShimTemplate {
        codec: "srep",
        candidate_exes: &["srep.exe", "srep64.exe"],
        io_mode: IoMode::Stdio,
        args_template: &["-d", "-", "-"],
    },
    BuiltInShimTemplate {
        codec: "oo2core",
        candidate_exes: &["xtool.exe", "oo2core.exe"],
        io_mode: IoMode::Stdio,
        args_template: &["decode", "-t100p", "-", "-"],
    },
    BuiltInShimTemplate {
        codec: "bink",
        candidate_exes: &["bink_unpack.exe", "xtool.exe"],
        io_mode: IoMode::Stdio,
        args_template: &["decode", "-t100p", "-", "-"],
    },
    BuiltInShimTemplate {
        codec: "mpz",
        candidate_exes: &["mpz.exe", "mpzapi.exe"],
        io_mode: IoMode::Stdio,
        args_template: &["d", "-", "-"],
    },
];

/// Returns the built-in FitGirl shim template for `codec` (case-insensitive), if known.
#[must_use]
pub fn lookup_builtin_template(codec: &str) -> Option<&'static BuiltInShimTemplate> {
    let lower = codec.trim().to_ascii_lowercase();
    let normalized = match lower.as_str() {
        "razor" => "rzs",
        "dispack" => "dispack070",
        other => other,
    };
    BUILTIN_TEMPLATES.iter().find(|t| t.codec == normalized)
}

/// Validated invocation plan for a single external shim execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCommand {
    /// Executable to invoke directly via `Command::new` (never via shell).
    pub program: PathBuf,
    /// Arguments passed directly via `Command::args` (zero shell interpolation).
    pub args: Vec<String>,
    /// Transport mode (`Stdio` or `TempFiles`).
    pub io_mode: IoMode,
    /// Whether this invocation runs through Wine (requires `WINEPREFIX` pre-warming and `Z:\` paths).
    pub uses_wine: bool,
    /// Resolved packed temp file path (including any suffix like `.tmp` from `arc.ini`).
    pub packed_file_path: Option<PathBuf>,
    /// Resolved output temp file path (including any suffix like `.tmp` from `arc.ini`).
    pub data_file_path: Option<PathBuf>,
}

/// Translates a POSIX/macOS path into a Wine Windows path (`Z:\...`).
///
/// Relative paths are resolved against `std::env::current_dir()` first so Wine
/// receives an unambiguous drive-qualified path.
pub fn macos_to_wine_path(path: &Path) -> Result<String, ShimError> {
    let s = path.to_string_lossy();
    if s.contains('\0') {
        return Err(ShimError::InvalidCommand(
            "path contains NUL byte".to_owned(),
        ));
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| ShimError::InvalidCommand(format!("current_dir failed: {e}")))?
            .join(path)
    };

    let raw = abs.to_string_lossy();
    let trimmed = raw.trim_start_matches('/');
    let win_slashes = trimmed.replace('/', "\\");
    Ok(format!("Z:\\{win_slashes}"))
}

/// Validates a single codec parameter token against a strict allowlist (prevents injection).
pub fn validate_param_token(token: &str) -> Result<(), ShimError> {
    if token.is_empty() || token.len() > 256 {
        return Err(ShimError::InvalidCommand(format!(
            "invalid codec parameter length: {}",
            token.len()
        )));
    }
    if token.contains("..") {
        return Err(ShimError::InvalidCommand(format!(
            "path traversal token rejected in parameter {token:?}"
        )));
    }
    let valid = token.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'=' | b'+' | b'-' | b'/')
    });
    if !valid {
        return Err(ShimError::InvalidCommand(format!(
            "disallowed characters in codec parameter {token:?}"
        )));
    }
    Ok(())
}

/// Resolves and validates a tool executable path inside `tools_dir` case-insensitively,
/// supporting safe relative subpaths (e.g., `tmp\xtool.exe`) while blocking directory escape.
pub fn resolve_tool_path(tools_dir: &Path, exe_name: &str) -> Result<PathBuf, ShimError> {
    let normalized = exe_name.replace('\\', "/");
    let clean = normalized.trim_start_matches("./");
    if clean.is_empty()
        || clean.contains('\0')
        || clean.starts_with('/')
        || clean.contains("..")
        || (clean.len() >= 2 && clean.as_bytes()[1] == b':')
    {
        return Err(ShimError::InvalidCommand(format!(
            "unsafe executable name {exe_name:?}"
        )));
    }

    let canon_dir = tools_dir.canonicalize().map_err(|e| {
        ShimError::MissingTool(format!(
            "tools directory {} is inaccessible: {e}",
            tools_dir.display()
        ))
    })?;

    let mut cur = canon_dir.clone();
    let segments: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return Err(ShimError::InvalidCommand(format!(
            "empty executable name {exe_name:?}"
        )));
    }

    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        let exact = cur.join(seg);
        if (is_last && exact.is_file()) || (!is_last && exact.is_dir()) {
            cur = exact;
            continue;
        }
        // Case-insensitive directory scan for Windows-style `arc.ini` mixed case.
        let mut matched = None;
        if let Ok(rd) = std::fs::read_dir(&cur) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.eq_ignore_ascii_case(seg) {
                        let p = entry.path();
                        if (is_last && p.is_file()) || (!is_last && p.is_dir()) {
                            matched = Some(p);
                            break;
                        }
                    }
                }
            }
        }
        let Some(next) = matched else {
            return Err(ShimError::MissingTool(format!(
                "required external tool {exe_name:?} not found in {} (expected {})",
                canon_dir.display(),
                canon_dir.join(clean).display()
            )));
        };
        cur = next;
    }

    let canon_exe = cur
        .canonicalize()
        .map_err(|e| ShimError::MissingTool(format!("cannot canonicalize {exe_name:?}: {e}")))?;
    if !canon_exe.starts_with(&canon_dir) {
        return Err(ShimError::InvalidCommand(format!(
            "tool {exe_name:?} escapes tools directory {}",
            canon_dir.display()
        )));
    }
    Ok(canon_exe)
}

/// Builds a shell-free [`PreparedCommand`] for `stage` using `arc_ini` and `tools_dir`.
///
/// For Windows `.exe` tools, `uses_wine = true`, `program = wine_bin`, and all temp-file
/// paths are translated to Wine `Z:\...` format. Native executables (such as `mock-shim`
/// in offline tests) run directly with POSIX paths.
pub fn build_command(
    stage: &StageSpec,
    arc_ini: Option<&ArcIni>,
    tools_dir: Option<&Path>,
    wine_bin: Option<&Path>,
    packed_temp: Option<&Path>,
    data_temp: Option<&Path>,
) -> Result<PreparedCommand, ShimError> {
    for p in &stage.params {
        validate_param_token(p)?;
    }

    let Some(dir) = tools_dir else {
        return Err(ShimError::MissingTool(format!(
            "no --tools-dir provided for external codec '{}' (pass --tools-dir <path>)",
            stage.name
        )));
    };

    if let Some(ext) = arc_ini.and_then(|ini| ini.get_external(&stage.name)) {
        return build_from_arc_ini(stage, ext, dir, wine_bin, packed_temp, data_temp);
    }

    // Built-in FitGirl template fallback when `--arc-ini` is omitted or lacks an entry.
    let template = lookup_builtin_template(&stage.name);
    let candidate_names: &[&str] = template.map_or(&["shim-tool.exe"], |t| t.candidate_exes);
    let tool_path = resolve_first_candidate(dir, &stage.name, candidate_names)?;
    let uses_wine = is_windows_exe(&tool_path);

    let mut args = Vec::new();
    let program = if uses_wine {
        let wine = wine_bin.ok_or_else(|| {
            ShimError::MissingRuntime(format!(
                "Wine runtime is required to execute {} for stage '{}'",
                tool_path.display(),
                stage.name
            ))
        })?;
        args.push(macos_to_wine_path(&tool_path)?);
        wine.to_path_buf()
    } else {
        tool_path
    };

    let io_mode = template.map_or(IoMode::Stdio, |t| t.io_mode);
    if let Some(tpl) = template {
        for &tok in tpl.args_template {
            if tok == "$$arcpackedfile$$" {
                let p = packed_temp.ok_or_else(|| {
                    ShimError::InvalidCommand(
                        "missing packed temp file for $$arcpackedfile$$".to_owned(),
                    )
                })?;
                args.push(format_path_for_target(p, uses_wine)?);
            } else if tok == "$$arcdatafile$$" {
                let p = data_temp.ok_or_else(|| {
                    ShimError::InvalidCommand(
                        "missing data temp file for $$arcdatafile$$".to_owned(),
                    )
                })?;
                args.push(format_path_for_target(p, uses_wine)?);
            } else {
                args.push(tok.to_owned());
            }
        }
        if tpl.codec == "srep" {
            for p in &stage.params {
                args.push(format!("-{p}"));
            }
        }
    } else {
        for p in &stage.params {
            args.push(format!("-{p}"));
        }
    }

    Ok(PreparedCommand {
        program,
        args,
        io_mode,
        uses_wine,
        packed_file_path: packed_temp.map(Path::to_path_buf),
        data_file_path: data_temp.map(Path::to_path_buf),
    })
}

fn resolve_first_candidate(
    tools_dir: &Path,
    codec: &str,
    candidates: &[&str],
) -> Result<PathBuf, ShimError> {
    let canon_dir = tools_dir.canonicalize().map_err(|e| {
        ShimError::MissingTool(format!(
            "tools directory {} is inaccessible: {e}",
            tools_dir.display()
        ))
    })?;
    for &exe_name in candidates {
        if let Ok(resolved) = resolve_tool_path(&canon_dir, exe_name) {
            return Ok(resolved);
        }
    }
    Err(ShimError::MissingTool(format!(
        "required external tool for codec '{codec}' not found in {} (searched: {})",
        canon_dir.display(),
        candidates.join(", ")
    )))
}

fn build_from_arc_ini(
    stage: &StageSpec,
    ext: &ExternalCompressor,
    tools_dir: &Path,
    wine_bin: Option<&Path>,
    packed_temp: Option<&Path>,
    data_temp: Option<&Path>,
) -> Result<PreparedCommand, ShimError> {
    let tokens: Vec<String> = split_command_tokens(&ext.unpack_cmd)?;
    if tokens.is_empty() {
        return Err(ShimError::InvalidCommand(format!(
            "empty unpackcmd for {}",
            stage.name
        )));
    }

    let tool_path = resolve_tool_path(tools_dir, &tokens[0])?;
    let uses_wine = is_windows_exe(&tool_path);
    let mut args = Vec::new();

    let program = if uses_wine {
        let wine = wine_bin.ok_or_else(|| {
            ShimError::MissingRuntime(format!(
                "Wine runtime is required to execute {} for stage '{}'",
                tool_path.display(),
                stage.name
            ))
        })?;
        args.push(macos_to_wine_path(&tool_path)?);
        wine.to_path_buf()
    } else {
        tool_path
    };

    let packed_suffix = extract_placeholder_suffix(
        ext.packedfile.as_deref(),
        &tokens[1..],
        "$$arcpackedfile$$",
    )?;
    let data_suffix = extract_placeholder_suffix(
        ext.datafile.as_deref(),
        &tokens[1..],
        "$$arcdatafile$$",
    )?;

    let packed_file_path = packed_temp.map(|p| append_suffix_to_path(p, &packed_suffix));
    let data_file_path = data_temp.map(|p| append_suffix_to_path(p, &data_suffix));

    let options_str = stage.params.join(":");
    for raw_tok in &tokens[1..] {
        if raw_tok.eq_ignore_ascii_case("<stdin>") || raw_tok.eq_ignore_ascii_case("<stdout>") {
            continue;
        }
        let mut tok = raw_tok.clone();
        for placeholder in ["{options}", "{option}"] {
            if tok.contains(placeholder) {
                tok = tok.replace(placeholder, &options_str);
            }
        }
        if tok.contains("{compressor}") {
            tok = tok.replace("{compressor}", &stage.name);
        }
        if tok.is_empty() {
            continue;
        }
        if tok.contains("$$arcpackedfile$$") {
            let p = packed_file_path.as_deref().ok_or_else(|| {
                ShimError::InvalidCommand(
                    "missing packed temp file for $$arcpackedfile$$".to_owned(),
                )
            })?;
            let rendered_base = format_path_for_target(
                packed_temp.expect("packed_temp checked"),
                uses_wine,
            )?;
            if tok == "$$arcpackedfile$$" {
                tok = format_path_for_target(p, uses_wine)?;
            } else {
                tok = tok.replace("$$arcpackedfile$$", &rendered_base);
            }
        } else if tok.contains("$$arcdatafile$$") {
            let p = data_file_path.as_deref().ok_or_else(|| {
                ShimError::InvalidCommand("missing data temp file for $$arcdatafile$$".to_owned())
            })?;
            let rendered_base = format_path_for_target(
                data_temp.expect("data_temp checked"),
                uses_wine,
            )?;
            if tok == "$$arcdatafile$$" {
                tok = format_path_for_target(p, uses_wine)?;
            } else {
                tok = tok.replace("$$arcdatafile$$", &rendered_base);
            }
        } else {
            validate_arc_ini_literal(&tok)?;
        }
        args.push(tok);
    }

    Ok(PreparedCommand {
        program,
        args,
        io_mode: ext.io_mode,
        uses_wine,
        packed_file_path,
        data_file_path,
    })
}

fn extract_placeholder_suffix(
    explicit_field: Option<&str>,
    tokens: &[String],
    placeholder: &str,
) -> Result<String, ShimError> {
    for tok in tokens {
        if let Some(idx) = tok.find(placeholder) {
            let suffix = &tok[idx + placeholder.len()..];
            validate_suffix(suffix)?;
            return Ok(suffix.to_owned());
        }
    }
    if let Some(field) = explicit_field {
        if let Some(idx) = field.find(placeholder) {
            let suffix = &field[idx + placeholder.len()..];
            validate_suffix(suffix)?;
            return Ok(suffix.to_owned());
        }
    }
    Ok(String::new())
}

fn validate_suffix(suffix: &str) -> Result<(), ShimError> {
    if suffix.contains('/')
        || suffix.contains('\\')
        || suffix.contains("..")
        || suffix.contains('\0')
    {
        return Err(ShimError::InvalidCommand(format!(
            "unsafe placeholder suffix {suffix:?}"
        )));
    }
    Ok(())
}

fn append_suffix_to_path(base: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        base.to_path_buf()
    } else {
        let mut os = base.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    }
}

fn format_path_for_target(path: &Path, uses_wine: bool) -> Result<String, ShimError> {
    if uses_wine {
        macos_to_wine_path(path)
    } else {
        let s = path.to_string_lossy();
        if s.contains('\0') {
            return Err(ShimError::InvalidCommand(
                "temp path contains NUL".to_owned(),
            ));
        }
        Ok(s.into_owned())
    }
}

fn validate_arc_ini_literal(tok: &str) -> Result<(), ShimError> {
    if tok.contains('\0')
        || tok.contains('\n')
        || tok.contains('\r')
        || tok.contains(';')
        || tok.contains('|')
        || tok.contains('&')
        || tok.contains('`')
        || tok.contains("$(")
    {
        return Err(ShimError::InvalidCommand(format!(
            "disallowed shell metacharacter in arc.ini token {tok:?}"
        )));
    }
    Ok(())
}

fn split_command_tokens(cmd: &str) -> Result<Vec<String>, ShimError> {
    if cmd.contains('\0') || cmd.contains('\n') || cmd.contains('\r') {
        return Err(ShimError::InvalidCommand(
            "unpackcmd contains control characters".to_owned(),
        ));
    }
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in cmd.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if in_quotes {
        return Err(ShimError::InvalidCommand(
            "unclosed quote in arc.ini unpackcmd".to_owned(),
        ));
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    Ok(tokens)
}

fn is_windows_exe(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}
