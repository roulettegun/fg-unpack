//! `fg-unpack extract` subcommand implementation.

use std::path::PathBuf;
use std::time::Duration;

use codecs_shim::supervisor::CancellationToken;
use pipeline::{run_unpack_session, UnpackOptions};
use sys_os::{default_max_ram_bytes, default_shim_jobs, host_memory_bytes, perf_core_count};

use crate::progress::CliObserver;

/// Parameters parsed from `fg-unpack extract`.
#[derive(Debug, Clone)]
pub struct ExtractArgs {
    /// Input directory containing `.bin` files or single `.bin` file.
    pub input_dir: PathBuf,
    /// Output directory.
    pub out_dir: PathBuf,
    /// Optional `arc.ini` path.
    pub arc_ini: Option<PathBuf>,
    /// Optional external tools directory.
    pub tools_dir: Option<PathBuf>,
    /// Optional explicit `--max-ram` in GiB.
    pub max_ram_gb: Option<f64>,
    /// Optional native archive concurrency `--jobs`.
    pub jobs: Option<usize>,
    /// Optional Wine shim concurrency `--shim-jobs`.
    pub shim_jobs: Option<usize>,
    /// Enable pre-extraction + inline post-extraction verification.
    pub verify: bool,
    /// Skip selective/optional `.bin` archives.
    pub skip_optional: bool,
}

/// Executes `fg-unpack extract` with hardware-tuned defaults and Ctrl-C process cleanup.
pub fn run_extract_cmd(args: ExtractArgs) -> Result<(), String> {
    let total_ram = host_memory_bytes();
    let max_ram_bytes = match args.max_ram_gb {
        Some(gb) if gb.is_finite() && gb > 0.0 => {
            #[allow(clippy::cast_sign_loss)]
            let bytes = (gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
            bytes.max(64 * 1024)
        }
        Some(_) => return Err("--max-ram must be a positive number".to_owned()),
        None => default_max_ram_bytes(total_ram),
    };
    let jobs = args.jobs.unwrap_or_else(perf_core_count).max(1);
    let shim_jobs = args
        .shim_jobs
        .unwrap_or_else(|| default_shim_jobs(total_ram))
        .max(1);

    let cancel = CancellationToken::new();
    sys_os::install_interrupt_signal_hook();
    let stop_watcher = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_clone = cancel.clone();
    let stop_clone = std::sync::Arc::clone(&stop_watcher);
    let watcher = std::thread::spawn(move || {
        while !stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
            if sys_os::poll_os_interrupt() {
                cancel_clone.cancel();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    let observer = CliObserver::new();
    let res = run_unpack_session(
        &UnpackOptions {
            input_path: args.input_dir,
            out_dir: args.out_dir,
            arc_ini: args.arc_ini,
            tools_dir: args.tools_dir,
            auto_bootstrap: true,
            selected_bins: None,
            skip_optional: args.skip_optional,
            max_ram_bytes,
            jobs,
            shim_jobs,
            verify: args.verify,
            cancel,
        },
        &observer,
    );
    stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watcher.join();
    observer.finish();

    let report = res?;
    println!(
        "Extraction complete: {} archives, {} files, {} bytes written in {:.2}s (pre_verified_bins={}, skipped_optional={}, inline_verified_entries={}, peak_ring={} KiB, spills={})",
        report.archives_processed,
        report.files_extracted,
        report.bytes_written,
        report.elapsed_secs,
        report.pre_verified_bins,
        report.pre_skipped_optional,
        report.inline_verified_entries,
        report.peak_ring_bytes / 1024,
        report.spill_count
    );

    Ok(())
}
