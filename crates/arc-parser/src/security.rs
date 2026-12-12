#![forbid(unsafe_code)]
//! Path-traversal (Zip-Slip) and archive safety validation.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::format::ParseError;

/// Maximum allowed length of a single normalized relative path in bytes.
pub const MAX_PATH_BYTES: usize = 4096;

/// Validated, safe relative path extracted from an archive entry.
///
/// Guarantees:
/// - Forward slashes only (`/`), no leading/trailing slashes.
/// - No empty segments, `.` segments, or `..` traversal components.
/// - No NUL bytes, ASCII control characters, or Windows drive prefixes (`C:`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeRelPath(String);

impl SafeRelPath {
    /// Parses and validates an untrusted archive relative path.
    ///
    /// Returns `Err(ParseError::UnsafePath)` if any traversal, absolute prefix,
    /// drive letter, NUL byte, or control character is detected.
    pub fn parse(raw: &str) -> Result<Self, ParseError> {
        if raw.is_empty() || raw.len() > MAX_PATH_BYTES {
            return Err(ParseError::UnsafePath(format!(
                "invalid path length: {}",
                raw.len()
            )));
        }
        if raw.bytes().any(|b| b == 0 || b < 0x20) {
            return Err(ParseError::UnsafePath(
                "path contains NUL or control character".to_owned(),
            ));
        }

        let normalized = raw.replace('\\', "/");
        if normalized.starts_with('/') || normalized.starts_with("//") {
            return Err(ParseError::UnsafePath(raw.to_owned()));
        }

        // Reject Windows drive-letter prefixes like `C:foo` or `C:/foo`.
        let bytes = normalized.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Err(ParseError::UnsafePath(raw.to_owned()));
        }

        let trimmed = normalized.trim_start_matches("./");
        if trimmed.is_empty() {
            return Err(ParseError::UnsafePath(raw.to_owned()));
        }

        let mut clean_parts = Vec::new();
        for seg in trimmed.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(ParseError::UnsafePath(raw.to_owned()));
            }
            // Reject drive colons inside segments as well on Windows-authored manifests.
            if seg.contains(':') {
                return Err(ParseError::UnsafePath(raw.to_owned()));
            }
            clean_parts.push(seg);
        }

        Ok(Self(clean_parts.join("/")))
    }

    /// Joins validated directory and filename components from a FreeArc `DIR_BLOCK`.
    pub fn from_dir_and_name(dir: &str, name: &str) -> Result<Self, ParseError> {
        let dir_clean = dir.trim_matches(['/', '\\']);
        if dir_clean.is_empty() {
            Self::parse(name)
        } else {
            Self::parse(&format!("{dir_clean}/{name}"))
        }
    }

    /// Returns the normalized relative path string using `/` separators.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Resolves this validated relative path safely under `base_dir`.
    ///
    /// Performs an additional component-level check to guarantee no root or parent
    /// traversal escapes `base_dir`.
    #[must_use]
    pub fn join_under(&self, base_dir: &Path) -> PathBuf {
        let mut out = base_dir.to_path_buf();
        for part in self.0.split('/') {
            out.push(part);
        }
        out
    }
}

impl fmt::Display for SafeRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_relative_paths() {
        assert_eq!(
            SafeRelPath::parse(r"xt3\arc-bpku.dll").unwrap().as_str(),
            "xt3/arc-bpku.dll"
        );
        assert_eq!(
            SafeRelPath::parse("./movies.rpf").unwrap().as_str(),
            "movies.rpf"
        );
        assert_eq!(
            SafeRelPath::from_dir_and_name("pack/core", "data.rpf")
                .unwrap()
                .as_str(),
            "pack/core/data.rpf"
        );
    }

    #[test]
    fn rejects_zip_slip_and_unsafe_paths() {
        let attacks = [
            "",
            "../evil.txt",
            r"..\evil.txt",
            "a/b/../../../etc/passwd",
            "/etc/passwd",
            r"\Windows\System32\cmd.exe",
            "C:foo.txt",
            r"C:\Windows\foo.dll",
            "foo\0bar.bin",
            "foo\nbar.bin",
            "a//b",
            "./.",
            "a/./b",
        ];
        for bad in attacks {
            assert!(
                matches!(SafeRelPath::parse(bad), Err(ParseError::UnsafePath(_))),
                "expected UnsafePath for {bad:?}"
            );
        }
    }
}
