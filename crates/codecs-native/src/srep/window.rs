#![forbid(unsafe_code)]
//! Bounded-RAM SREP match reconstruction window with transparent temp-file spill fallback.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use tempfile::NamedTempFile;

/// History window backing SREP match back-references.
///
/// Stores emitted output bytes in an in-memory ring buffer up to `ram_budget`.
/// When total written bytes exceed `ram_budget`, transparently transitions to
/// a RAII temp-file-backed window using POSIX `pread`/`pwrite` (`FileExt`) so
/// peak RAM stays bounded without `unsafe` pointer arithmetic.
pub struct SrepWindow {
    ram_budget: usize,
    in_mem: Vec<u8>,
    spill: Option<NamedTempFile>,
    total_len: u64,
}

impl SrepWindow {
    /// Creates a new [`SrepWindow`] capped at `ram_budget` bytes in RAM.
    #[must_use]
    pub fn new(ram_budget: usize) -> Self {
        Self {
            ram_budget: ram_budget.max(4096),
            in_mem: Vec::new(),
            spill: None,
            total_len: 0,
        }
    }

    /// Returns the total number of bytes emitted into the history window so far.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.total_len
    }

    /// Returns `true` if no bytes have been emitted yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    /// Returns `true` if the history window has spilled to a temporary file.
    #[must_use]
    pub fn has_spilled(&self) -> bool {
        self.spill.is_some()
    }

    /// Appends newly produced bytes to the history window, spilling to disk if `ram_budget` is exceeded.
    pub fn push(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if let Some(ref mut tmp) = self.spill {
            tmp.as_file().write_all_at(data, self.total_len)?;
            self.total_len = self
                .total_len
                .checked_add(data.len() as u64)
                .ok_or_else(|| io::Error::other("SREP window length overflow"))?;
            return Ok(());
        }

        let projected = self.in_mem.len().saturating_add(data.len());
        if projected <= self.ram_budget {
            self.in_mem.extend_from_slice(data);
            self.total_len = self.in_mem.len() as u64;
            return Ok(());
        }

        // Spill existing in-memory history + new slice to a RAII temp file.
        let tmp = NamedTempFile::new()?;
        let file: &File = tmp.as_file();
        if !self.in_mem.is_empty() {
            file.write_all_at(&self.in_mem, 0)?;
        }
        file.write_all_at(data, self.total_len)?;
        self.total_len = self
            .total_len
            .checked_add(data.len() as u64)
            .ok_or_else(|| io::Error::other("SREP window length overflow"))?;
        self.in_mem.clear();
        self.in_mem.shrink_to_fit();
        self.spill = Some(tmp);
        Ok(())
    }

    /// Reads `buf.len()` historical bytes starting at absolute stream position `abs_offset`.
    pub fn read_at(&self, abs_offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = abs_offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > self.total_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SREP read_at [{abs_offset}..{end}] exceeds window len {}",
                    self.total_len
                ),
            ));
        }

        if let Some(ref tmp) = self.spill {
            tmp.as_file().read_exact_at(buf, abs_offset)
        } else {
            let start = abs_offset as usize;
            buf.copy_from_slice(&self.in_mem[start..start + buf.len()]);
            Ok(())
        }
    }
}
