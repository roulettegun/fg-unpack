#![forbid(unsafe_code)]
//! Minimalist plain-ASCII/ANSI terminal observer for `pipeline::UnpackObserver` (zero emojis).

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use pipeline::{ProgressSnapshot, UnpackObserver, VerifyEventEntry, VerifyStatus};

/// Terminal ANSI progress observer printing throughput, active stages, RAM, and ETA.
pub struct CliObserver {
    is_tty: bool,
    last_render_ms: AtomicU64,
}

impl CliObserver {
    /// Creates a new [`CliObserver`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            is_tty: std::io::stderr().is_terminal(),
            last_render_ms: AtomicU64::new(0),
        }
    }

    /// Finishes TTY line cleanly after extraction completes.
    pub fn finish(&self) {
        if self.is_tty {
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr);
        }
    }
}

impl Default for CliObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl UnpackObserver for CliObserver {
    fn on_progress(&self, s: ProgressSnapshot) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let prev = self.last_render_ms.load(Ordering::Relaxed);
        if s.percent < 100.0 && now_ms.saturating_sub(prev) < 100 {
            return;
        }
        let _ = self
            .last_render_ms
            .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed);

        let live_mb = s.live_ram_bytes as f64 / (1024.0 * 1024.0);
        let max_mb = s.max_ram_bytes as f64 / (1024.0 * 1024.0);
        let line = format!(
            "[{:5.1}%] files {}/{} | {:6.1} MB/s | RAM {live_mb:5.1}/{max_mb:5.0} MiB | ETA {}s | stage: {} [{}]",
            s.percent, s.files_done, s.files_total, s.mb_per_sec, s.eta_secs, s.active_stage, s.stage_kind
        );

        let mut stderr = std::io::stderr().lock();
        if self.is_tty {
            let _ = write!(stderr, "\r\x1b[K{line}");
            let _ = stderr.flush();
        } else if s.percent >= 100.0 {
            let _ = writeln!(stderr, "{line}");
        }
    }

    fn on_verify_entry(&self, entry: VerifyEventEntry) {
        if entry.status == VerifyStatus::SkippedOptional {
            eprintln!("  [{}] {} -> SKIPPED (optional)", entry.phase, entry.path);
        } else if entry.status == VerifyStatus::Mismatch {
            eprintln!("  [{}] {} -> FAILED ({})", entry.phase, entry.path, entry.detail);
        }
    }

    fn on_log(&self, level: &str, message: &str) {
        if level == "warn" || level == "error" {
            eprintln!("[{level}] {message}");
        }
    }
}
