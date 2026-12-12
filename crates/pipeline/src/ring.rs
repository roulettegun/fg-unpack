#![forbid(unsafe_code)]
//! Bounded lock-free `crossbeam` ring-buffer `Read`/`Write` adapters with backpressure and RAM tracking.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use crossbeam_channel::{bounded, Receiver, Sender};

/// Default chunk size pushed through ring-buffer channels (4 MiB).
pub const RING_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Shared telemetry for live and peak bytes buffered across ring channels.
#[derive(Debug, Default)]
pub struct RingMetrics {
    live_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
}

impl RingMetrics {
    /// Creates a new [`RingMetrics`] tracker.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Returns the number of bytes currently sitting in ring channels.
    #[must_use]
    pub fn live_bytes(&self) -> usize {
        self.live_bytes.load(Ordering::Relaxed)
    }

    /// Returns the peak live bytes observed across all ring channels.
    #[must_use]
    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes.load(Ordering::Relaxed)
    }

    fn add(&self, n: usize) {
        let cur = self.live_bytes.fetch_add(n, Ordering::Relaxed) + n;
        self.peak_bytes.fetch_max(cur, Ordering::Relaxed);
    }

    fn sub(&self, n: usize) {
        self.live_bytes.fetch_sub(n, Ordering::Relaxed);
    }
}

/// Creates a bounded `(RingWriter, RingReader)` pair with capacity `slots` chunks.
#[must_use]
pub fn ring_pipe(slots: usize, metrics: Arc<RingMetrics>) -> (RingWriter, RingReader) {
    let cap = slots.max(1);
    let (tx, rx) = bounded::<Bytes>(cap);
    let writer = RingWriter {
        tx,
        buf: Vec::new(),
        chunk_cap: RING_CHUNK_BYTES,
        metrics: Arc::clone(&metrics),
    };
    let reader = RingReader {
        rx,
        cur: None,
        pos: 0,
        metrics,
    };
    (writer, reader)
}

/// [`Write`] half of a bounded ring channel. Blocks upstream producers on full capacity.
pub struct RingWriter {
    tx: Sender<Bytes>,
    buf: Vec<u8>,
    chunk_cap: usize,
    metrics: Arc<RingMetrics>,
}

impl RingWriter {
    /// Overrides the internal batching chunk size (primarily for backpressure tests).
    #[must_use]
    pub fn with_chunk_size(mut self, chunk_cap: usize) -> Self {
        self.chunk_cap = chunk_cap.max(1024);
        self
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::take(&mut self.buf));
        let len = chunk.len();
        self.metrics.add(len);
        if self.tx.send(chunk).is_err() {
            self.metrics.sub(len);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "downstream pipeline stage closed",
            ));
        }
        Ok(())
    }
}

impl Write for RingWriter {
    fn write(&mut self, mut src: &[u8]) -> io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            if self.buf.capacity() == 0 {
                self.buf.reserve(self.chunk_cap);
            }
            let space = self.chunk_cap.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_chunk()?;
                continue;
            }
            let take = src.len().min(space);
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() >= self.chunk_cap {
                self.flush_chunk()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}

impl Drop for RingWriter {
    fn drop(&mut self) {
        let _ = self.flush_chunk();
    }
}

/// [`Read`] half of a bounded ring channel.
pub struct RingReader {
    rx: Receiver<Bytes>,
    cur: Option<Bytes>,
    pos: usize,
    metrics: Arc<RingMetrics>,
}

impl Read for RingReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some(ref chunk) = self.cur {
                let avail = chunk.len() - self.pos;
                if avail > 0 {
                    let take = avail.min(dst.len());
                    dst[..take].copy_from_slice(&chunk[self.pos..self.pos + take]);
                    self.pos += take;
                    if self.pos == chunk.len() {
                        let len = chunk.len();
                        self.cur = None;
                        self.pos = 0;
                        self.metrics.sub(len);
                    }
                    return Ok(take);
                }
            }
            match self.rx.recv() {
                Ok(next) => {
                    self.cur = Some(next);
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
    }
}
