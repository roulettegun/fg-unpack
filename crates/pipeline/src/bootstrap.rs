#![forbid(unsafe_code)]
//! Helper tool bootstrapping from FitGirl `setup.exe` with deterministic OS cache reuse.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Summary of helper files collected from `setup.exe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootstrapSummary {
    /// Copied filenames (`arc.ini`, `*.exe`, `*.dll`, `*.ini`, `*.xtl`, etc.).
    pub copied_files: Vec<String>,
    /// Whether `arc.ini` was found and copied.
    pub has_arc_ini: bool,
    /// Destination tools directory.
    pub tools_dir: PathBuf,
    /// True if satisfied from an existing cache entry without re-running `innoextract`.
    pub from_cache: bool,
}

/// Automatically extracts (or reuses cached) FitGirl helper tools from `setup_exe`
/// keyed by canonical path, byte length, and modification timestamp.
pub fn auto_bootstrap_cached(setup_exe: &Path) -> Result<BootstrapSummary, String> {
    let cache_dir = cache_dir_for_setup(setup_exe)?;
    let ready_marker = cache_dir.join(".ready");

    if ready_marker.is_file() {
        let mut copied_files = Vec::new();
        let mut has_arc_ini = false;
        if let Ok(rd) = std::fs::read_dir(&cache_dir) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name != ".ready" && is_bootstrap_tool_file(name) {
                        if name.eq_ignore_ascii_case("arc.ini") {
                            has_arc_ini = true;
                        }
                        copied_files.push(name.to_owned());
                    }
                }
            }
        }
        copied_files.sort();
        return Ok(BootstrapSummary {
            copied_files,
            has_arc_ini,
            tools_dir: cache_dir,
            from_cache: true,
        });
    }

    let mut summary = bootstrap_setup_exe(setup_exe, &cache_dir)?;
    let _ = std::fs::write(&ready_marker, b"ok");
    summary.from_cache = false;
    Ok(summary)
}

/// Computes the deterministic cache directory path for `setup_exe` inside `sys_os::app_cache_dir()`.
pub fn cache_dir_for_setup(setup_exe: &Path) -> Result<PathBuf, String> {
    let canon = setup_exe
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize {}: {e}", setup_exe.display()))?;
    let meta = std::fs::metadata(&canon)
        .map_err(|e| format!("cannot stat {}: {e}", canon.display()))?;
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0u64, |d| d.as_secs());

    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    hasher.update(meta.len().to_le_bytes());
    hasher.update(mtime_secs.to_le_bytes());
    let digest = hasher.finalize();
    let short_hex = crate::verify::encode_hex(&digest[..8]);
    Ok(sys_os::app_cache_dir().join("tools").join(short_hex))
}

/// Extracts `arc.ini`, `*.exe`, `*.dll`, `*.ini`, `*.xtl`, `*.cls`, `*.dat`, `*.key`, `*.cfg`
/// from FitGirl `setup.exe` into `out_dir` using `innoextract`.
pub fn bootstrap_setup_exe(setup_exe: &Path, out_dir: &Path) -> Result<BootstrapSummary, String> {
    if !setup_exe.is_file() {
        return Err(format!(
            "installer binary not found or not a regular file: {}",
            setup_exe.display()
        ));
    }

    let Some(innoextract_bin) = sys_os::detect_innoextract_binary() else {
        let hints = sys_os::install_hints();
        return Err(format!(
            "innoextract is required to unpack {} automatically.\nInstall it with:\n  {}\nThen re-run:\n  fg-unpack bootstrap \"{}\" --out \"{}\"",
            setup_exe.display(),
            hints.innoextract,
            setup_exe.display(),
            out_dir.display()
        ));
    };

    let staging = TempDir::new()
        .map_err(|e| format!("failed to create staging directory for innoextract: {e}"))?;

    let output = Command::new(&innoextract_bin)
        .args(["--silent", "--extract", "--output-dir"])
        .arg(staging.path())
        .arg(setup_exe)
        .output()
        .map_err(|e| format!("failed to execute {}: {e}", innoextract_bin.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "innoextract exited with {:?}: {stderr}",
            output.status.code()
        ));
    }

    collect_bootstrap_tools(staging.path(), out_dir)
}

/// Safely walks `staging_dir` (ignoring symlinks) and copies helper tools into `out_dir`.
pub fn collect_bootstrap_tools(
    staging_dir: &Path,
    out_dir: &Path,
) -> Result<BootstrapSummary, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create tools dir {}: {e}", out_dir.display()))?;

    let mut summary = BootstrapSummary {
        tools_dir: out_dir.to_path_buf(),
        ..BootstrapSummary::default()
    };
    let mut stack = vec![staging_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let rd = std::fs::read_dir(&dir)
            .map_err(|e| format!("failed to read staging dir {}: {e}", dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_bootstrap_tool_file(file_name) {
                continue;
            }
            let dest = out_dir.join(file_name);
            std::fs::copy(&path, &dest).map_err(|e| {
                format!(
                    "failed to copy {} to {}: {e}",
                    path.display(),
                    dest.display()
                )
            })?;
            if file_name.eq_ignore_ascii_case("arc.ini") {
                summary.has_arc_ini = true;
            }
            summary.copied_files.push(file_name.to_owned());
        }
    }

    summary.copied_files.sort();
    summary.copied_files.dedup();
    Ok(summary)
}

fn is_bootstrap_tool_file(file_name: &str) -> bool {
    if file_name.eq_ignore_ascii_case("arc.ini") {
        return true;
    }
    Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("exe")
                || ext.eq_ignore_ascii_case("dll")
                || ext.eq_ignore_ascii_case("ini")
                || ext.eq_ignore_ascii_case("xtl")
                || ext.eq_ignore_ascii_case("cls")
                || ext.eq_ignore_ascii_case("dat")
                || ext.eq_ignore_ascii_case("key")
                || ext.eq_ignore_ascii_case("cfg")
        })
}
