#![forbid(unsafe_code)]
//! `--max-ram` budget ledger and automatic spill-to-temp-file buffer fallback.

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use tempfile::NamedTempFile;

/// Thread-safe RAM ceiling ledger enforcing `--max-ram`.
#[derive(Debug)]
pub struct MemoryBudget {
    max_bytes: u64,
    used_bytes: AtomicU64,
    spill_count: AtomicUsize,
    temp_dir: Option<PathBuf>,
}

impl MemoryBudget {
    /// Creates a new [`MemoryBudget`] capped at `max_bytes` with optional `temp_dir` for spills.
    #[must_use]
    pub fn new(max_bytes: u64, temp_dir: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            max_bytes: max_bytes.max(16 * 1024),
            used_bytes: AtomicU64::new(0),
            spill_count: AtomicUsize::new(0),
            temp_dir,
        })
    }

    /// Returns the configured `--max-ram` ceiling in bytes.
    #[must_use]
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Returns currently reserved in-memory bytes across active stages.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    /// Returns the number of times a buffer spilled to a temporary file due to `--max-ram`.
    #[must_use]
    pub fn spill_count(&self) -> usize {
        self.spill_count.load(Ordering::Relaxed)
    }

    /// Attempts to reserve `bytes` from the RAM ceiling. Returns `false` if it would exceed `max_bytes`.
    #[must_use]
    pub fn try_reserve(&self, bytes: u64) -> bool {
        let mut cur = self.used_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(bytes) else {
                return false;
            };
            if next > self.max_bytes {
                return false;
            }
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Releases previously reserved bytes back to the ledger.
    pub fn release(&self, bytes: u64) {
        self.used_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    fn record_spill(&self) {
        self.spill_count.fetch_add(1, Ordering::Relaxed);
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        match &self.temp_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)?;
                NamedTempFile::new_in(dir)
            }
            None => NamedTempFile::new(),
        }
    }
}

/// Buffer that stores payload chunks in Unified Memory up to `--max-ram`,
/// transparently spilling to a RAII temp file when the RAM budget is exhausted.
pub struct SpillBuffer {
    budget: Arc<MemoryBudget>,
    mem_chunks: Vec<Bytes>,
    reserved_bytes: u64,
    spill_file: Option<NamedTempFile>,
    total_len: u64,
}

impl SpillBuffer {
    /// Creates a new [`SpillBuffer`] governed by `budget`.
    #[must_use]
    pub fn new(budget: Arc<MemoryBudget>) -> Self {
        Self {
            budget,
            mem_chunks: Vec::new(),
            reserved_bytes: 0,
            spill_file: None,
            total_len: 0,
        }
    }

    /// Returns `true` if this buffer spilled to a temporary file on disk.
    #[must_use]
    pub fn has_spilled(&self) -> bool {
        self.spill_file.is_some()
    }

    /// Returns total buffered byte length.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.total_len
    }

    /// Returns `true` when empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    /// Appends `data`, spilling to a temp file automatically if `budget` denies RAM reservation.
    pub fn push_slice(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if let Some(ref mut tmp) = self.spill_file {
            tmp.as_file_mut().write_all(data)?;
            self.total_len = self.total_len.saturating_add(data.len() as u64);
            return Ok(());
        }

        let len_u64 = data.len() as u64;
        if self.budget.try_reserve(len_u64) {
            self.reserved_bytes += len_u64;
            self.mem_chunks.push(Bytes::copy_from_slice(data));
            self.total_len = self.total_len.saturating_add(len_u64);
            return Ok(());
        }

        // Transition to temp-file spill and release all reserved RAM back to the budget.
        let mut tmp = self.budget.create_temp_file()?;
        for chunk in self.mem_chunks.drain(..) {
            tmp.as_file_mut().write_all(&chunk)?;
        }
        tmp.as_file_mut().write_all(data)?;
        tmp.as_file_mut().flush()?;

        if self.reserved_bytes > 0 {
            self.budget.release(self.reserved_bytes);
            self.reserved_bytes = 0;
        }
        self.budget.record_spill();
        self.spill_file = Some(tmp);
        self.total_len = self.total_len.saturating_add(len_u64);
        Ok(())
    }

    /// Consumes a [`Read`] stream into this [`SpillBuffer`].
    pub fn ingest_reader(&mut self, reader: &mut dyn Read) -> io::Result<u64> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.push_slice(&buf[..n])?;
        }
        Ok(self.total_len)
    }

    /// Opens a replayable [`Read + Send`] stream over the buffered data (for retries or spill reads).
    pub fn open_reader(&self) -> io::Result<SpillReader> {
        if let Some(ref tmp) = self.spill_file {
            let mut file = tmp.reopen()?;
            file.seek(SeekFrom::Start(0))?;
            Ok(SpillReader::File(file))
        } else {
            Ok(SpillReader::Memory {
                chunks: self.mem_chunks.clone(),
                idx: 0,
                offset: 0,
            })
        }
    }

    /// Returns a contiguous in-memory slice if not spilled (or reads from spill if needed).
    #[must_use]
    pub fn to_vec_if_in_memory(&self) -> Option<Vec<u8>> {
        if self.spill_file.is_some() {
            return None;
        }
        let mut out = Vec::with_capacity(self.total_len as usize);
        for c in &self.mem_chunks {
            out.extend_from_slice(c);
        }
        Some(out)
    }
}

impl Write for SpillBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.push_slice(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref mut tmp) = self.spill_file {
            tmp.as_file_mut().flush()?;
        }
        Ok(())
    }
}

impl Drop for SpillBuffer {
    fn drop(&mut self) {
        self.mem_chunks.clear();
        if self.reserved_bytes > 0 {
            self.budget.release(self.reserved_bytes);
            self.reserved_bytes = 0;
        }
    }
}

/// Replayable [`Read + Send`] reader returned by [`SpillBuffer::open_reader`].
pub enum SpillReader {
    /// Zero-copy chunked reader over in-memory [`Bytes`] segments.
    Memory {
        /// Buffered chunks.
        chunks: Vec<Bytes>,
        /// Current chunk index.
        idx: usize,
        /// Byte offset within current chunk.
        offset: usize,
    },
    /// File-backed reader when spilled to disk.
    File(File),
}

impl SpillReader {
    /// Creates an empty in-memory [`SpillReader`] over `bytes`.
    #[must_use]
    pub fn from_bytes(bytes: Bytes) -> Self {
        Self::Memory {
            chunks: vec![bytes],
            idx: 0,
            offset: 0,
        }
    }

    /// Creates a [`SpillReader`] from a `Cursor` slice copy.
    #[must_use]
    pub fn from_slice(slice: &[u8]) -> Cursor<Vec<u8>> {
        Cursor::new(slice.to_vec())
    }
}

impl Read for SpillReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(f) => f.read(dst),
            Self::Memory {
                chunks,
                idx,
                offset,
            } => {
                while *idx < chunks.len() {
                    let chunk = &chunks[*idx];
                    if *offset < chunk.len() {
                        let take = (chunk.len() - *offset).min(dst.len());
                        dst[..take].copy_from_slice(&chunk[*offset..*offset + take]);
                        *offset += take;
                        return Ok(take);
                    }
                    *idx += 1;
                    *offset = 0;
                }
                Ok(0)
            }
        }
    }
}
