#![forbid(unsafe_code)]
//! Streaming MD5/CRC32 inline Tee writer and order-independent `.md5`/`.sfv` manifest verification.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use arc_parser::SafeRelPath;
use crc32fast::Hasher as Crc32Hasher;
use md5::{Digest, Md5};

/// Computed hashes and byte count for a single file stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHashes {
    /// Lowercase 16-byte MD5 digest.
    pub md5: [u8; 16],
    /// IEEE CRC32 checksum.
    pub crc32: u32,
    /// Exact byte count hashed.
    pub size: u64,
}

impl FileHashes {
    /// Formats MD5 digest as lowercase hexadecimal.
    #[must_use]
    pub fn md5_hex(&self) -> String {
        encode_hex(&self.md5)
    }
}

/// [`Write`] wrapper that computes MD5 + CRC32 inline while data is hot in CPU cache.
///
/// Zero second disk read pass is required.
pub struct HashTeeWriter<W: Write> {
    inner: W,
    md5: Md5,
    crc32: Crc32Hasher,
    bytes_written: u64,
}

impl<W: Write> HashTeeWriter<W> {
    /// Wraps `inner` to hash all written bytes on the fly.
    #[must_use]
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            md5: Md5::new(),
            crc32: Crc32Hasher::new(),
            bytes_written: 0,
        }
    }

    /// Consumes the tee writer, flushes `inner`, and returns `(inner, FileHashes)`.
    pub fn finish(mut self) -> io::Result<(W, FileHashes)> {
        self.inner.flush()?;
        let md5_arr: [u8; 16] = self.md5.finalize().into();
        let crc32 = self.crc32.finalize();
        Ok((
            self.inner,
            FileHashes {
                md5: md5_arr,
                crc32,
                size: self.bytes_written,
            },
        ))
    }
}

impl<W: Write> Write for HashTeeWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.md5.update(&buf[..n]);
        self.crc32.update(&buf[..n]);
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Thread-safe in-memory map of `(SafeRelPath -> FileHashes)` populated during extraction
/// and verified against extracted `.md5`/`.sfv` manifests after extraction finishes.
#[derive(Debug, Default)]
pub struct VerificationLedger {
    entries: Mutex<BTreeMap<SafeRelPath, FileHashes>>,
    manifests: Mutex<BTreeMap<SafeRelPath, Vec<u8>>>,
}

impl VerificationLedger {
    /// Creates an empty [`VerificationLedger`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the inline-computed hashes for `path`.
    pub fn record_file(&self, path: SafeRelPath, hashes: FileHashes) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path, hashes);
    }

    /// Captures the raw bytes of an extracted `.md5` or `.sfv` manifest in memory while streaming.
    pub fn record_manifest_bytes(&self, path: SafeRelPath, bytes: Vec<u8>) {
        self.manifests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path, bytes);
    }

    /// Looks up recorded hashes for `path`.
    #[must_use]
    pub fn get(&self, path: &SafeRelPath) -> Option<FileHashes> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .copied()
    }

    /// Returns a snapshot of all recorded file hashes.
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<SafeRelPath, FileHashes> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Validates all captured `.md5`/`.sfv` manifests against the in-memory file hash map.
    ///
    /// Returns a list of mismatch/missing descriptions (empty on 100% pass) and the count of
    /// manifest entries verified. Immune to file extraction order and requires zero disk re-reads.
    pub fn verify_manifests(&self) -> Result<ManifestCheckSummary, String> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let manifests = self.manifests.lock().unwrap_or_else(PoisonError::into_inner);
        let mut checked = 0usize;
        let mut failures = Vec::new();

        for (manifest_path, raw) in manifests.iter() {
            let text = String::from_utf8_lossy(raw);
            let parent_dir = manifest_path
                .as_str()
                .rsplit_once('/')
                .map_or("", |(d, _)| d);
            let ext = Path::new(manifest_path.as_str())
                .extension()
                .and_then(|e| e.to_str());
            if ext.is_some_and(|e| e.eq_ignore_ascii_case("md5")) {
                for item in parse_md5_manifest(&text)? {
                    let resolved = resolve_manifest_rel_path(parent_dir, &item.rel_path)?;
                    checked += 1;
                    match entries.get(&resolved) {
                        Some(actual) if actual.md5 == item.expected_md5 => {}
                        Some(actual) => failures.push(format!(
                            "MD5 mismatch for {resolved} (manifest {manifest_path}): expected {}, got {}",
                            encode_hex(&item.expected_md5),
                            actual.md5_hex()
                        )),
                        None => failures.push(format!(
                            "missing extracted file {resolved} referenced by {manifest_path}"
                        )),
                    }
                }
            } else if ext.is_some_and(|e| e.eq_ignore_ascii_case("sfv")) {
                for item in parse_sfv_manifest(&text)? {
                    let resolved = resolve_manifest_rel_path(parent_dir, &item.rel_path)?;
                    checked += 1;
                    match entries.get(&resolved) {
                        Some(actual) if actual.crc32 == item.expected_crc32 => {}
                        Some(actual) => failures.push(format!(
                            "CRC32 mismatch for {resolved} (manifest {manifest_path}): expected {:08x}, got {:08x}",
                            item.expected_crc32, actual.crc32
                        )),
                        None => failures.push(format!(
                            "missing extracted file {resolved} referenced by {manifest_path}"
                        )),
                    }
                }
            }
        }

        Ok(ManifestCheckSummary {
            manifests_found: manifests.len(),
            entries_checked: checked,
            failures,
        })
    }
}

/// Summary of post-extraction manifest validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestCheckSummary {
    /// Number of `.md5`/`.sfv` manifests captured during extraction.
    pub manifests_found: usize,
    /// Number of file checksums validated.
    pub entries_checked: usize,
    /// Human-readable failure descriptions (empty when all verified).
    pub failures: Vec<String>,
}

/// Entry parsed from an `.md5` checksum file (e.g. `MD5/fitgirl-bins.md5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Md5Entry {
    /// Normalized path token as written in the manifest (with `/` separators).
    pub rel_path: String,
    /// Expected 16-byte MD5 digest.
    pub expected_md5: [u8; 16],
}

/// Entry parsed from an `.sfv` CRC32 manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SfvEntry {
    /// Normalized path token as written in the manifest.
    pub rel_path: String,
    /// Expected IEEE CRC32 value.
    pub expected_crc32: u32,
}

/// Result of pre-extraction verification of input `.bin` files against `MD5/fitgirl-bins.md5`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreVerifyReport {
    /// `.bin` files whose MD5 matched.
    pub verified: Vec<String>,
    /// Optional/selective `.bin` files listed in manifest but absent on disk.
    pub missing_optional: Vec<String>,
    /// `.bin` files present on disk whose MD5 failed.
    pub mismatched: Vec<String>,
}

/// Parses standard MD5Sum manifests including FitGirl's `MD5/fitgirl-bins.md5` format.
///
/// Handles `;` / `#` comments, CRLF line endings, `*` binary prefix, and `\` separators.
pub fn parse_md5_manifest(text: &str) -> Result<Vec<Md5Entry>, String> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        // Format: `<32-hex> [*| ]<path>`
        if line.len() < 34 {
            return Err(format!("malformed MD5 line: {line:?}"));
        }
        let hex_part = &line[..32];
        let expected_md5 = decode_md5_hex(hex_part)?;
        let rest = line[32..].trim_start();
        let path_raw = rest.strip_prefix('*').unwrap_or(rest).trim();
        if path_raw.is_empty() {
            return Err(format!("missing filename in MD5 line: {line:?}"));
        }
        entries.push(Md5Entry {
            rel_path: path_raw.replace('\\', "/"),
            expected_md5,
        });
    }
    Ok(entries)
}

/// Parses an `.sfv` manifest (`<path> <8-hex-crc32>`).
pub fn parse_sfv_manifest(text: &str) -> Result<Vec<SfvEntry>, String> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        let Some((path_raw, crc_hex)) = line.rsplit_once(char::is_whitespace) else {
            return Err(format!("malformed SFV line: {line:?}"));
        };
        let crc_clean = crc_hex.trim();
        if crc_clean.len() != 8 {
            return Err(format!("invalid CRC32 hex in SFV line: {line:?}"));
        }
        let expected_crc32 = u32::from_str_radix(crc_clean, 16)
            .map_err(|e| format!("invalid CRC32 {crc_clean:?}: {e}"))?;
        let clean_path = path_raw.trim().replace('\\', "/");
        if clean_path.is_empty() {
            return Err(format!("empty path in SFV line: {line:?}"));
        }
        entries.push(SfvEntry {
            rel_path: clean_path,
            expected_crc32,
        });
    }
    Ok(entries)
}

/// Verifies input `.bin` archives against `MD5/fitgirl-bins.md5` in `input_dir`.
///
/// Missing files are classified separately as `missing_optional` (FitGirl selective packs)
/// while corrupted `.bin` files populate `mismatched`.
pub fn verify_input_bins(
    input_dir: &Path,
    manifest_path: &Path,
) -> Result<PreVerifyReport, String> {
    let raw = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
    let manifest_entries = parse_md5_manifest(&raw)?;
    let manifest_dir = manifest_path.parent().unwrap_or(input_dir);
    let canon_input = input_dir
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize {}: {e}", input_dir.display()))?;

    let mut tasks = Vec::new();
    let mut missing_optional = Vec::new();

    for entry in manifest_entries {
        let candidate = manifest_dir.join(&entry.rel_path);
        if !candidate.exists() {
            missing_optional.push(entry.rel_path);
            continue;
        }
        let canon = candidate
            .canonicalize()
            .map_err(|e| format!("cannot canonicalize {}: {e}", candidate.display()))?;
        if !canon.starts_with(&canon_input) {
            return Err(format!(
                "manifest entry {:?} escapes input directory {}",
                entry.rel_path,
                canon_input.display()
            ));
        }
        tasks.push((entry.rel_path, canon, entry.expected_md5));
    }

    let verified = Mutex::new(Vec::new());
    let mismatched = Mutex::new(Vec::new());
    let errors = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for (label, file_path, expected) in tasks {
            let ver_ref = &verified;
            let mis_ref = &mismatched;
            let err_ref = &errors;
            scope.spawn(move || {
                let _ = sys_os::set_pcore_qos();
                match hash_file_md5(&file_path) {
                    Ok(actual) if actual == expected => {
                        ver_ref
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(label);
                    }
                    Ok(actual) => {
                        mis_ref
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(format!(
                                "{label}: expected {}, got {}",
                                encode_hex(&expected),
                                encode_hex(&actual)
                            ));
                    }
                    Err(e) => {
                        err_ref
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(format!("{label}: {e}"));
                    }
                }
            });
        }
    });

    let errs = errors.into_inner().unwrap_or_else(PoisonError::into_inner);
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }

    let mut ver = verified.into_inner().unwrap_or_else(PoisonError::into_inner);
    ver.sort();
    let mut mis = mismatched
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    mis.sort();

    Ok(PreVerifyReport {
        verified: ver,
        missing_optional,
        mismatched: mis,
    })
}

fn hash_file_md5(path: &Path) -> io::Result<[u8; 16]> {
    let mut f = File::open(path)?;
    if f.metadata()
        .is_ok_and(|m| m.len() >= sys_os::NO_CACHE_THRESHOLD_BYTES)
    {
        let _ = sys_os::set_file_nocache(&f);
    }
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn resolve_manifest_rel_path(parent_dir: &str, rel_token: &str) -> Result<SafeRelPath, String> {
    let combined = if parent_dir.is_empty() {
        rel_token.to_owned()
    } else {
        format!("{parent_dir}/{rel_token}")
    };
    // Resolve benign `..` within the archive's relative tree (e.g. `MD5/../bin/a.dat`)
    // while strictly rejecting escapes above archive root.
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("manifest path {rel_token:?} escapes root"));
                }
            }
            s => parts.push(s),
        }
    }
    SafeRelPath::parse(&parts.join("/")).map_err(|e| e.to_string())
}

fn decode_md5_hex(hex: &str) -> Result<[u8; 16], String> {
    if hex.len() != 32 {
        return Err(format!("MD5 hex must be 32 chars, got {}", hex.len()));
    }
    let mut out = [0u8; 16];
    let bytes = hex.as_bytes();
    for i in 0..16 {
        let hi = from_hex_digit(bytes[i * 2])?;
        let lo = from_hex_digit(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte {:?}", b as char)),
    }
}

/// Encodes bytes as lowercase hexadecimal.
#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[(b >> 4) as usize]));
        out.push(char::from(HEX[(b & 0x0F) as usize]));
    }
    out
}
