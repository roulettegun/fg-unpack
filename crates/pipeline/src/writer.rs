#![forbid(unsafe_code)]
//! Pre-allocating RAII file guard (`sys_os::preallocate_file`) and streaming solid-block demuxer.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_parser::{FileEntry, SafeRelPath};
use codecs_shim::supervisor::CancellationToken;
use sys_os::{preallocate_file, PreallocOutcome};

use crate::verify::{FileHashes, HashTeeWriter, VerificationLedger};

/// Buffered writer size for sequential output writes and async demux batching (4 MiB).
pub const WRITER_BUF_SIZE: usize = 4 * 1024 * 1024;

/// Number of 4 MiB write buffers queued ahead of the dedicated disk writer thread.
const ASYNC_WRITER_SLOTS: usize = 4;

/// Maximum manifest size captured in memory for `.md5`/`.sfv` verification (16 MiB).
const MAX_INMEM_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// RAII guard for pre-allocated output files (`F_PREALLOCATE` on APFS, `posix_fallocate` on Linux).
///
/// Guarantees that if a block aborts, cancels, fails CRC, or unwinds before [`Self::commit`],
/// the file is truncated to 0 and unlinked so pre-allocated extents are never leaked.
pub struct PreallocatedFileGuard {
    path: PathBuf,
    file: Option<File>,
    committed: bool,
    prealloc_outcome: PreallocOutcome,
}

impl PreallocatedFileGuard {
    /// Creates parent directories, opens `dest_path`, and pre-allocates `expected_size` bytes.
    pub fn create(dest_path: PathBuf, expected_size: u64) -> io::Result<Self> {
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&dest_path)?;

        let prealloc_outcome = preallocate_file(&file, expected_size)?;
        if expected_size >= sys_os::NO_CACHE_THRESHOLD_BYTES {
            let _ = sys_os::set_file_nocache(&file);
        }
        Ok(Self {
            path: dest_path,
            file: Some(file),
            committed: false,
            prealloc_outcome,
        })
    }

    /// Returns the filesystem pre-allocation outcome.
    #[must_use]
    pub fn prealloc_outcome(&self) -> PreallocOutcome {
        self.prealloc_outcome
    }

    /// Borrows the underlying file handle for streaming writes.
    pub fn file_mut(&mut self) -> io::Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("PreallocatedFileGuard file missing"))
    }

    /// Flushes and marks the file as committed so `Drop` keeps it on disk.
    pub fn commit(mut self) -> io::Result<()> {
        if let Some(ref mut f) = self.file {
            f.flush()?;
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for PreallocatedFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(f) = self.file.take() {
                let _ = f.set_len(0);
                drop(f);
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Callback receiving incremental write progress `(bytes_delta, completed_file_delta)`.
pub type DemuxProgressHook<'a> = &'a (dyn Fn(u64, usize) + Send + Sync);

/// Streaming [`Write`] sink slicing a decompressed solid-block stream directly into
/// individual pre-allocated output files while computing inline MD5 + CRC32 hashes.
pub struct SolidBlockDemuxWriter<'a> {
    out_dir: &'a Path,
    entries: Vec<FileEntry>,
    cur_idx: usize,
    cur_remaining: u64,
    active_file: Option<ActiveOutputFile>,
    ledger: Option<&'a Arc<VerificationLedger>>,
    on_progress: Option<DemuxProgressHook<'a>>,
    cancel: Option<&'a CancellationToken>,
    verify_crc: bool,
    completed_files: usize,
}

struct ActiveOutputFile {
    entry: FileEntry,
    guard: PreallocatedFileGuard,
    tee: HashTeeWriter<BufWriter<File>>,
    manifest_capture: Option<Vec<u8>>,
}

impl<'a> SolidBlockDemuxWriter<'a> {
    /// Creates a new [`SolidBlockDemuxWriter`] for the ordered `entries` of one solid block.
    pub fn new(
        out_dir: &'a Path,
        mut entries: Vec<FileEntry>,
        ledger: Option<&'a Arc<VerificationLedger>>,
        on_progress: Option<DemuxProgressHook<'a>>,
        cancel: Option<&'a CancellationToken>,
        verify_crc: bool,
    ) -> io::Result<Self> {
        entries.sort_by_key(|e| (e.offset_in_block, !e.is_dir));
        let mut writer = Self {
            out_dir,
            entries,
            cur_idx: 0,
            cur_remaining: 0,
            active_file: None,
            ledger,
            on_progress,
            cancel,
            verify_crc,
            completed_files: 0,
        };
        writer.advance_directories()?;
        Ok(writer)
    }

    /// Finishes remaining zero-byte files and validates exact solid stream consumption.
    pub fn finish(mut self) -> io::Result<usize> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "extraction cancelled",
            ));
        }
        self.close_active_if_done()?;
        self.advance_directories()?;
        if self.cur_idx < self.entries.len() {
            let missing = &self.entries[self.cur_idx];
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "solid block stream ended early before finishing {} ({} bytes left)",
                    missing.path, self.cur_remaining
                ),
            ));
        }
        Ok(self.completed_files)
    }

    fn advance_directories(&mut self) -> io::Result<()> {
        while self.active_file.is_none() && self.cur_idx < self.entries.len() {
            let entry = self.entries[self.cur_idx].clone();
            if entry.is_dir {
                let dir_path = entry.path.join_under(self.out_dir);
                std::fs::create_dir_all(&dir_path)?;
                self.cur_idx += 1;
                continue;
            }
            if entry.size == 0 {
                let dest = ensure_under_out_dir(self.out_dir, &entry.path)?;
                let guard = PreallocatedFileGuard::create(dest, 0)?;
                guard.commit()?;
                let empty_hashes = FileHashes {
                    md5: [
                        0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98,
                        0xec, 0xf8, 0x42, 0x7e,
                    ],
                    crc32: 0,
                    size: 0,
                };
                if let Some(l) = self.ledger {
                    l.record_file(entry.path.clone(), empty_hashes);
                }
                if let Some(cb) = self.on_progress {
                    cb(0, 1);
                }
                self.completed_files += 1;
                self.cur_idx += 1;
                continue;
            }
            self.open_entry(entry)?;
        }
        Ok(())
    }

    fn open_entry(&mut self, entry: FileEntry) -> io::Result<()> {
        let dest = ensure_under_out_dir(self.out_dir, &entry.path)?;
        let mut guard = PreallocatedFileGuard::create(dest, entry.size)?;
        let cloned_handle = guard.file_mut()?.try_clone()?;
        let buf_writer = BufWriter::with_capacity(WRITER_BUF_SIZE, cloned_handle);
        let tee = HashTeeWriter::new(buf_writer);
        let manifest_capture = if is_checksum_manifest(&entry.path)
            && entry.size <= MAX_INMEM_MANIFEST_BYTES
        {
            Some(Vec::with_capacity(entry.size as usize))
        } else {
            None
        };
        self.cur_remaining = entry.size;
        self.active_file = Some(ActiveOutputFile {
            entry,
            guard,
            tee,
            manifest_capture,
        });
        Ok(())
    }

    fn close_active_if_done(&mut self) -> io::Result<()> {
        if self.cur_remaining == 0 {
            if let Some(active) = self.active_file.take() {
                let (mut buf_writer, hashes) = active.tee.finish()?;
                buf_writer.flush()?;
                if active.entry.size >= sys_os::NO_CACHE_THRESHOLD_BYTES {
                    let _ = sys_os::advise_file_dontneed(buf_writer.get_ref(), 0, active.entry.size);
                }
                drop(buf_writer);

                if self.verify_crc && active.entry.crc32 != 0 && hashes.crc32 != active.entry.crc32
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "CRC32 mismatch on {}: expected {:08x}, got {:08x}",
                            active.entry.path, active.entry.crc32, hashes.crc32
                        ),
                    ));
                }

                active.guard.commit()?;
                if let Some(l) = self.ledger {
                    if let Some(bytes) = active.manifest_capture {
                        l.record_manifest_bytes(active.entry.path.clone(), bytes);
                    }
                    l.record_file(active.entry.path, hashes);
                }
                if let Some(cb) = self.on_progress {
                    cb(0, 1);
                }
                self.completed_files += 1;
                self.cur_idx += 1;
            }
        }
        Ok(())
    }
}

impl Write for SolidBlockDemuxWriter<'_> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "extraction cancelled",
                ));
            }
            self.advance_directories()?;
            let Some(ref mut active) = self.active_file else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "solid block stream produced trailing bytes past expected file table",
                ));
            };
            let take = (buf.len() as u64).min(self.cur_remaining) as usize;
            active.tee.write_all(&buf[..take])?;
            if let Some(ref mut cap) = active.manifest_capture {
                cap.extend_from_slice(&buf[..take]);
            }
            if let Some(cb) = self.on_progress {
                cb(take as u64, 0);
            }
            self.cur_remaining -= take as u64;
            buf = &buf[take..];
            self.close_active_if_done()?;
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref mut active) = self.active_file {
            active.tee.flush()?;
        }
        Ok(())
    }
}

/// Runs `producer` while offloading disk writes and inline MD5/CRC32 hashing onto a
/// dedicated bounded writer thread (`ASYNC_WRITER_SLOTS` x [`WRITER_BUF_SIZE`]).
///
/// Decompression workers never block on SSD/HDD flushes unless the bounded queue fills,
/// and all uncommitted pre-allocated files are cleanly unlinked via RAII on error or cancellation.
pub fn run_with_async_demux<E, F>(
    out_dir: &Path,
    entries: Vec<FileEntry>,
    ledger: Option<&Arc<VerificationLedger>>,
    on_progress: Option<DemuxProgressHook<'_>>,
    cancel: Option<&CancellationToken>,
    verify_crc: bool,
    producer: F,
) -> Result<(usize, u64), String>
where
    E: std::fmt::Display,
    F: FnOnce(&mut AsyncDemuxWriter) -> Result<u64, E>,
{
    let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(ASYNC_WRITER_SLOTS);
    let mut writer_sink = AsyncDemuxWriter {
        tx: Some(tx),
        buf: Vec::new(),
        chunk_cap: WRITER_BUF_SIZE,
    };

    std::thread::scope(|scope| {
        let writer_handle = scope.spawn(move || -> io::Result<usize> {
            let mut demux = SolidBlockDemuxWriter::new(
                out_dir,
                entries,
                ledger,
                on_progress,
                cancel,
                verify_crc,
            )?;
            while let Ok(chunk) = rx.recv() {
                demux.write_all(&chunk)?;
            }
            demux.finish()
        });

        let prod_res = producer(&mut writer_sink);
        let flush_res = writer_sink.flush();
        writer_sink.close_channel();

        let writer_res = writer_handle
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("async disk writer thread panicked")));

        match (prod_res, flush_res, writer_res) {
            (Ok(bytes), Ok(()), Ok(files)) => Ok((files, bytes)),
            (_, _, Err(writer_err)) => Err(writer_err.to_string()),
            (_, Err(flush_err), _) => Err(flush_err.to_string()),
            (Err(prod_err), Ok(()), Ok(_)) => Err(prod_err.to_string()),
        }
    })
}

/// Bounded channel-backed [`Write`] adapter feeding [`run_with_async_demux`].
pub struct AsyncDemuxWriter {
    tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    buf: Vec<u8>,
    chunk_cap: usize,
}

impl AsyncDemuxWriter {
    fn send_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let Some(ref tx) = self.tx else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "async disk writer closed",
            ));
        };
        let chunk = std::mem::take(&mut self.buf);
        tx.send(chunk).map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "async disk writer aborted downstream",
            )
        })
    }

    fn close_channel(&mut self) {
        self.tx.take();
    }
}

impl Write for AsyncDemuxWriter {
    fn write(&mut self, mut src: &[u8]) -> io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            if self.buf.capacity() == 0 {
                self.buf.reserve(self.chunk_cap);
            }
            let space = self.chunk_cap.saturating_sub(self.buf.len());
            if space == 0 {
                self.send_buf()?;
                continue;
            }
            let take = src.len().min(space);
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() >= self.chunk_cap {
                self.send_buf()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buf()
    }
}

fn ensure_under_out_dir(out_dir: &Path, rel: &SafeRelPath) -> io::Result<PathBuf> {
    let dest = rel.join_under(out_dir);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
        let canon_base = out_dir.canonicalize()?;
        let canon_parent = parent.canonicalize()?;
        if !canon_parent.starts_with(&canon_base) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "resolved output parent {} escapes {}",
                    canon_parent.display(),
                    canon_base.display()
                ),
            ));
        }
    }
    Ok(dest)
}

fn is_checksum_manifest(path: &SafeRelPath) -> bool {
    Path::new(path.as_str())
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md5") || ext.eq_ignore_ascii_case("sfv"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn preallocated_guard_unlinks_uncommitted_file_on_drop() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("sub/partial.rpf");
        {
            let mut guard = PreallocatedFileGuard::create(target.clone(), 128 * 1024).unwrap();
            guard.file_mut().unwrap().write_all(b"partial-data").unwrap();
            assert!(target.exists());
        }
        assert!(
            !target.exists(),
            "uncommitted pre-allocated file must be removed on Drop"
        );
    }

    #[test]
    fn preallocated_guard_persists_when_committed() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("sub/complete.rpf");
        {
            let mut guard = PreallocatedFileGuard::create(target.clone(), 16).unwrap();
            guard.file_mut().unwrap().write_all(b"complete-payload").unwrap();
            guard.commit().unwrap();
        }
        assert!(target.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"complete-payload");
    }

    #[test]
    fn async_demux_writer_commits_and_rolls_back_on_crc_error() {
        let tmp = TempDir::new().unwrap();
        let data_a = b"alpha-stream-bytes";
        let data_b = b"beta-stream-bytes";
        let mut combined = Vec::new();
        combined.extend_from_slice(data_a);
        combined.extend_from_slice(data_b);

        let ledger = Arc::new(VerificationLedger::new());
        let entries = vec![
            FileEntry {
                path: SafeRelPath::parse("dir/a.bin").unwrap(),
                size: data_a.len() as u64,
                crc32: crc32fast::hash(data_a),
                mtime: 0,
                is_dir: false,
                solid_block_index: 0,
                offset_in_block: 0,
            },
            FileEntry {
                path: SafeRelPath::parse("dir/b.bin").unwrap(),
                size: data_b.len() as u64,
                crc32: crc32fast::hash(data_b),
                mtime: 0,
                is_dir: false,
                solid_block_index: 0,
                offset_in_block: data_a.len() as u64,
            },
        ];

        let (files, written) = run_with_async_demux(
            tmp.path(),
            entries,
            Some(&ledger),
            None,
            None,
            true,
            |sink| -> io::Result<u64> {
                sink.write_all(&combined)?;
                Ok(combined.len() as u64)
            },
        )
        .expect("async demux commit");
        assert_eq!(files, 2);
        assert_eq!(written, combined.len() as u64);
        assert_eq!(std::fs::read(tmp.path().join("dir/a.bin")).unwrap(), data_a);
        assert_eq!(std::fs::read(tmp.path().join("dir/b.bin")).unwrap(), data_b);

        // CRC failure must unlink uncommitted partial file automatically.
        let bad_dir = TempDir::new().unwrap();
        let bad_entries = vec![FileEntry {
            path: SafeRelPath::parse("bad.bin").unwrap(),
            size: data_a.len() as u64,
            crc32: 0xDEAD_BEEF,
            mtime: 0,
            is_dir: false,
            solid_block_index: 0,
            offset_in_block: 0,
        }];
        let err = run_with_async_demux(
            bad_dir.path(),
            bad_entries,
            None,
            None,
            None,
            true,
            |sink| -> io::Result<u64> {
                sink.write_all(data_a)?;
                Ok(data_a.len() as u64)
            },
        )
        .unwrap_err();
        assert!(err.contains("CRC32 mismatch"), "unexpected err: {err}");
        assert!(!bad_dir.path().join("bad.bin").exists());
    }
}
