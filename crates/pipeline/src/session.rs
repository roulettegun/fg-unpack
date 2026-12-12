#![forbid(unsafe_code)]
//! Shared repack inspection, selective/optional `.bin` management, and extraction session runner.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use arc_parser::{classify_bin_filename, Archive, ArcIni, BinCategory, FileEntry, StageKind};
use codecs_shim::supervisor::{CancellationToken, ShimSemaphore};
use codecs_shim::ShimConfig;
use serde::{Deserialize, Serialize};

use crate::bootstrap::auto_bootstrap_cached;
use crate::ring::RingMetrics;
use crate::spill::MemoryBudget;
use crate::verify::{verify_input_bins, VerificationLedger};
use crate::writer::{run_with_async_demux, SolidBlockDemuxWriter};
use crate::{PipelineConfig, PipelineEngine, PipelineError};

/// Per-archive summary emitted by [`inspect_repack_dir`] for both CLI and Desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinArchiveInfo {
    /// Archive filename (e.g. `"fg-01.bin"`, `"fg-selective-english.bin"`).
    pub name: String,
    /// Absolute or input-relative file path.
    pub path: String,
    /// Category (`core`, `selective`, `optional`).
    pub category: BinCategory,
    /// Compressed archive file size in bytes.
    pub compressed_bytes: u64,
    /// Uncompressed payload size across contained files.
    pub uncompressed_bytes: u64,
    /// Number of regular files inside this archive.
    pub file_count: usize,
    /// Native codecs used.
    pub native_codecs: Vec<String>,
    /// External shim codecs used.
    pub shim_codecs: Vec<String>,
    /// Human-readable decode chains per solid block.
    pub decode_chains: Vec<String>,
}

/// Complete repack inspection payload returned to CLI and Tauri UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepackInspection {
    /// Source directory (or single `.bin` parent).
    pub repack_dir: String,
    /// Discovered `.bin`/`.arc` archives.
    pub archives: Vec<BinArchiveInfo>,
    /// Whether `setup.exe` is present for auto-bootstrapping helper tools.
    pub has_setup_exe: bool,
    /// Whether `MD5/fitgirl-bins.md5` is present.
    pub has_bins_md5: bool,
    /// Resolved `arc.ini` path if found.
    pub resolved_arc_ini: Option<String>,
    /// Total compressed bytes across all archives.
    pub total_compressed_bytes: u64,
    /// Total uncompressed bytes across all archives.
    pub total_uncompressed_bytes: u64,
    /// Available free space on `out_dir` if provided.
    pub dest_free_bytes: Option<u64>,
}

/// Single stage node inside an active decompression pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStageNode {
    /// Stage display name (e.g., `"srep:m3f"`, `"magic2"`).
    pub name: String,
    /// Execution backend (`"native"` or `"shim"`).
    pub kind: String,
}

/// Live progress snapshot delivered to [`UnpackObserver::on_progress`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    /// Overall percentage `[0.0, 100.0]`.
    pub percent: f64,
    /// Uncompressed bytes written so far.
    pub bytes_done: u64,
    /// Total uncompressed bytes expected across selected archives.
    pub bytes_total: u64,
    /// Completed regular files.
    pub files_done: usize,
    /// Total regular files across selected archives.
    pub files_total: usize,
    /// Current aggregate throughput in MiB/s.
    pub mb_per_sec: f64,
    /// Current live RAM used by ring channels & memory budget.
    pub live_ram_bytes: u64,
    /// Configured `--max-ram` ceiling in bytes.
    pub max_ram_bytes: u64,
    /// Estimated remaining seconds.
    pub eta_secs: u64,
    /// Active archive filename.
    pub active_archive: String,
    /// Active codec chain description.
    pub active_stage: String,
    /// Whether active chain requires external shims (`"shim"`) or is pure native (`"native"`).
    pub stage_kind: String,
    /// Ordered active decode pipeline stages (reverse of archive method chain).
    pub active_stages: Vec<PipelineStageNode>,
    /// Whether host idle/sleep prevention is active for this session.
    pub sleep_inhibited: bool,
    /// Per-archive status labels (`"pending"`, `"extracting"`, `"done"`, `"skipped"`, `"failed"`).
    pub archive_statuses: BTreeMap<String, String>,
}

/// Status of an individual verification check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    /// Checksum matched.
    Verified,
    /// Selective or optional `.bin` file was absent or deselected.
    SkippedOptional,
    /// Checksum mismatch or unexpected missing file.
    Mismatch,
}

/// Verification item delivered to [`UnpackObserver::on_verify_entry`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyEventEntry {
    /// Verification phase (`"pre"` or `"post"`).
    pub phase: String,
    /// File or archive path.
    pub path: String,
    /// Verification outcome.
    pub status: VerifyStatus,
    /// Diagnostic detail string.
    pub detail: String,
}

/// Observer receiving streaming progress, verification, and log updates from [`run_unpack_session`].
pub trait UnpackObserver: Send + Sync {
    /// Called on progress updates (rate-limited by caller or UI).
    fn on_progress(&self, _snapshot: ProgressSnapshot) {}
    /// Called as pre/post verification entries complete.
    fn on_verify_entry(&self, _entry: VerifyEventEntry) {}
    /// Called for structured diagnostic log lines (`"info"`, `"warn"`, `"error"`).
    fn on_log(&self, _level: &str, _message: &str) {}
}

/// No-op observer used by tests or silent callers.
#[derive(Debug, Default)]
pub struct NullObserver;
impl UnpackObserver for NullObserver {}

/// Unified options controlling both CLI and Desktop extraction sessions.
#[derive(Debug, Clone)]
pub struct UnpackOptions {
    /// Input directory containing `.bin` files, or path to a single `.bin` archive.
    pub input_path: PathBuf,
    /// Destination extraction directory.
    pub out_dir: PathBuf,
    /// Optional explicit `arc.ini` path (auto-loaded from `tools_dir` if `None`).
    pub arc_ini: Option<PathBuf>,
    /// Optional explicit tools directory (auto-bootstrapped from `setup.exe` if `None` & `auto_bootstrap`).
    pub tools_dir: Option<PathBuf>,
    /// Automatically extract helper tools from `setup.exe` into OS cache when `tools_dir` is `None`.
    pub auto_bootstrap: bool,
    /// Optional explicit allowlist of `.bin` filenames to extract (all if `None`).
    pub selected_bins: Option<Vec<String>>,
    /// Skip `fg-selective-*` and `fg-optional-*` archives when `selected_bins` is `None`.
    pub skip_optional: bool,
    /// Maximum RAM ceiling in bytes (`--max-ram`).
    pub max_ram_bytes: u64,
    /// Native archive worker concurrency (`--jobs`).
    pub jobs: usize,
    /// External Wine shim concurrency ceiling (`--shim-jobs`).
    pub shim_jobs: usize,
    /// Enable pre-extraction `fitgirl-bins.md5` + inline post-extraction manifest verification.
    pub verify: bool,
    /// Cooperative cancellation token.
    pub cancel: CancellationToken,
}

/// Summary returned upon completion of [`run_unpack_session`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnpackReport {
    /// Number of `.bin` archives processed.
    pub archives_processed: usize,
    /// Number of regular files extracted.
    pub files_extracted: usize,
    /// Total uncompressed bytes written.
    pub bytes_written: u64,
    /// Number of `.bin` files verified via `fitgirl-bins.md5`.
    pub pre_verified_bins: usize,
    /// Number of absent optional/selective `.bin` files skipped cleanly.
    pub pre_skipped_optional: usize,
    /// Number of post-extraction manifest entries verified inline.
    pub inline_verified_entries: usize,
    /// Peak live ring-buffer bytes observed.
    pub peak_ring_bytes: usize,
    /// Number of `--max-ram` disk spills triggered.
    pub spill_count: usize,
    /// Elapsed wall-clock seconds.
    pub elapsed_secs: f64,
    /// Tools directory actually used (explicit or auto-bootstrapped cache).
    pub resolved_tools_dir: Option<String>,
}

/// Resolves `arc.ini` path: returns explicit `--arc-ini` when provided, otherwise probes
/// `<tools_dir>/arc.ini` case-insensitively.
#[must_use]
pub fn resolve_arc_ini_path(explicit: Option<&Path>, tools_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    let dir = tools_dir?;
    let direct = dir.join("arc.ini");
    if direct.is_file() {
        return Some(direct);
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("arc.ini"))
        {
            return Some(p);
        }
    }
    None
}

/// Discovers `.bin`/`.arc` archives from a directory or single file path.
pub fn discover_bin_files(input: &Path) -> Result<Vec<PathBuf>, String> {
    if input.is_file() {
        return Ok(vec![input.to_path_buf()]);
    }
    let mut bins = Vec::new();
    let rd = std::fs::read_dir(input)
        .map_err(|e| format!("failed to read {}: {e}", input.display()))?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("bin") || ext.eq_ignore_ascii_case("arc"))
        {
            bins.push(p);
        }
    }
    bins.sort();
    Ok(bins)
}

/// Inspects a FitGirl repack directory (or single `.bin`) without extracting payloads.
pub fn inspect_repack_dir(
    input: &Path,
    tools_dir: Option<&Path>,
    arc_ini_path: Option<&Path>,
    out_dir: Option<&Path>,
) -> Result<RepackInspection, String> {
    if !input.exists() {
        return Err(format!("input path does not exist: {}", input.display()));
    }
    let base_dir = if input.is_file() {
        input.parent().unwrap_or(input)
    } else {
        input
    };
    let resolved_ini = resolve_arc_ini_path(arc_ini_path, tools_dir);
    let ini = resolved_ini
        .as_deref()
        .map(ArcIni::from_file)
        .transpose()
        .map_err(|e| e.to_string())?;

    let bin_paths = discover_bin_files(input)?;
    let mut archives = Vec::with_capacity(bin_paths.len());
    let mut total_compressed_bytes = 0u64;
    let mut total_uncompressed_bytes = 0u64;

    for p in bin_paths {
        let arc = Archive::open(&p, ini.as_ref())
            .map_err(|e| format!("failed to parse {}: {e}", p.display()))?;
        let summary = arc.summary();
        let name = p
            .file_name()
            .map_or_else(|| "archive.bin".to_owned(), |n| n.to_string_lossy().into_owned());
        let category = classify_bin_filename(&name);
        let decode_chains = arc
            .solid_blocks
            .iter()
            .map(|sb| {
                let stages: Vec<String> = sb
                    .method
                    .decompression_stages()
                    .map(|st| {
                        let tag = match st.kind {
                            StageKind::Native => "native",
                            StageKind::ExternalShim => "shim",
                        };
                        format!("{}[{tag}]", st.raw)
                    })
                    .collect();
                stages.join(" -> ")
            })
            .collect();

        total_compressed_bytes = total_compressed_bytes.saturating_add(summary.archive_size);
        total_uncompressed_bytes =
            total_uncompressed_bytes.saturating_add(summary.total_uncompressed_bytes);

        archives.push(BinArchiveInfo {
            name,
            path: p.display().to_string(),
            category,
            compressed_bytes: summary.archive_size,
            uncompressed_bytes: summary.total_uncompressed_bytes,
            file_count: summary.file_count,
            native_codecs: summary.native_codecs,
            shim_codecs: summary.shim_codecs,
            decode_chains,
        });
    }

    Ok(RepackInspection {
        repack_dir: base_dir.display().to_string(),
        archives,
        has_setup_exe: find_setup_exe(base_dir).is_some(),
        has_bins_md5: base_dir.join("MD5").join("fitgirl-bins.md5").is_file(),
        resolved_arc_ini: resolved_ini.map(|p| p.display().to_string()),
        total_compressed_bytes,
        total_uncompressed_bytes,
        dest_free_bytes: out_dir.and_then(sys_os::available_disk_bytes),
    })
}

fn find_setup_exe(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("setup.exe");
    if direct.is_file() {
        return Some(direct);
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("setup.exe"))
        {
            return Some(p);
        }
    }
    None
}

/// Runs a complete cross-platform unpacking session with optional auto-bootstrap, selective `.bin`
/// filtering, P-core scheduling, inline MD5/CRC32 verification, and cooperative cancellation.
pub fn run_unpack_session(
    opts: &UnpackOptions,
    observer: &dyn UnpackObserver,
) -> Result<UnpackReport, String> {
    if opts.cancel.is_cancelled() {
        return Err("extraction cancelled".to_owned());
    }
    if !opts.input_path.exists() {
        return Err(format!(
            "input path does not exist: {}",
            opts.input_path.display()
        ));
    }
    std::fs::create_dir_all(&opts.out_dir).map_err(|e| {
        format!(
            "failed to create output directory {}: {e}",
            opts.out_dir.display()
        )
    })?;

    let started = Instant::now();
    let base_dir = if opts.input_path.is_file() {
        opts.input_path.parent().unwrap_or(&opts.input_path)
    } else {
        opts.input_path.as_path()
    };

    let effective_tools_dir = resolve_effective_tools_dir(opts, base_dir, observer)?;
    let resolved_ini = resolve_arc_ini_path(
        opts.arc_ini.as_deref(),
        effective_tools_dir.as_deref(),
    );
    let arc_ini = resolved_ini
        .as_deref()
        .map(ArcIni::from_file)
        .transpose()
        .map_err(|e| e.to_string())?
        .map(Arc::new);

    let all_bins = discover_bin_files(&opts.input_path)?;
    let selected_bins = filter_selected_bins(all_bins, opts, observer);
    if selected_bins.is_empty() {
        return Err("no matching .bin archives selected for extraction".to_owned());
    }

    let (pre_verified_bins, pre_skipped_optional) =
        run_pre_verify(opts, base_dir, &selected_bins, observer)?;

    if opts.cancel.is_cancelled() {
        return Err("extraction cancelled".to_owned());
    }

    let parsed = parse_selected_archives(&selected_bins, arc_ini.as_deref())?;
    let (budget, ring_metrics, ledger, engine, session_wine_bin, session_wine_prefix) =
        init_engine(opts, effective_tools_dir.as_deref(), arc_ini);

    let sleep_guard = sys_os::SleepInhibitor::acquire("fg-unpack extraction");
    if sleep_guard.is_active() {
        observer.on_log("info", "System sleep inhibited for active extraction");
    }

    let any_archive_uses_shim = parsed
        .items
        .iter()
        .any(|(_, arc)| !arc.summary().shim_codecs.is_empty());
    let wine_server_guard = maybe_start_wine_server(
        any_archive_uses_shim,
        session_wine_bin.as_deref(),
        session_wine_prefix.as_deref(),
        observer,
    );

    let tracker = Arc::new(SessionProgress::new(
        started,
        parsed.total_bytes,
        parsed.total_files,
        &selected_bins,
        Arc::clone(&budget),
        Arc::clone(&ring_metrics),
        sleep_guard.is_active(),
        observer,
    ));

    let (files_extracted, bytes_written) =
        dispatch_session_workers(opts, parsed.items, &engine, &ledger, &tracker, observer)?;
    tracker.emit(true);
    drop(wine_server_guard);
    drop(sleep_guard);

    if opts.cancel.is_cancelled() {
        return Err("extraction cancelled".to_owned());
    }

    let inline_verified_entries = run_post_verify(opts, &ledger, observer)?;

    Ok(UnpackReport {
        archives_processed: selected_bins.len(),
        files_extracted,
        bytes_written,
        pre_verified_bins,
        pre_skipped_optional,
        inline_verified_entries,
        peak_ring_bytes: ring_metrics.peak_bytes(),
        spill_count: budget.spill_count(),
        elapsed_secs: started.elapsed().as_secs_f64(),
        resolved_tools_dir: effective_tools_dir.map(|p| p.display().to_string()),
    })
}

fn maybe_start_wine_server(
    needs_shim: bool,
    wine_bin: Option<&Path>,
    wine_prefix: Option<&Path>,
    observer: &dyn UnpackObserver,
) -> Option<codecs_shim::detect::PersistentWineServerGuard> {
    if !needs_shim {
        return None;
    }
    let (bin, prefix) = (wine_bin?, wine_prefix?);
    let guard = codecs_shim::detect::PersistentWineServerGuard::start(bin, prefix);
    if guard.is_active() {
        observer.on_log("info", "Persistent wineserver warmed for extraction session");
    }
    Some(guard)
}

#[allow(clippy::type_complexity)]
fn init_engine(
    opts: &UnpackOptions,
    tools_dir: Option<&Path>,
    arc_ini: Option<Arc<ArcIni>>,
) -> (
    Arc<MemoryBudget>,
    Arc<RingMetrics>,
    Arc<VerificationLedger>,
    Arc<PipelineEngine>,
    Option<PathBuf>,
    Option<PathBuf>,
) {
    let budget = MemoryBudget::new(opts.max_ram_bytes, None);
    let ring_metrics = RingMetrics::new();
    let ledger = Arc::new(VerificationLedger::new());
    let shim_cfg = ShimConfig {
        tools_dir: tools_dir.map(Path::to_path_buf),
        arc_ini,
        semaphore: ShimSemaphore::new(opts.shim_jobs),
        cancel: opts.cancel.clone(),
        ..ShimConfig::default()
    };
    let wine_bin = shim_cfg.wine_bin.clone();
    let wine_prefix = shim_cfg.wine_prefix.clone();
    let mut pipe_cfg = PipelineConfig::new(opts.max_ram_bytes, shim_cfg);
    pipe_cfg.budget = Arc::clone(&budget);
    pipe_cfg.ring_metrics = Arc::clone(&ring_metrics);
    pipe_cfg.cancel = opts.cancel.clone();
    (
        budget,
        ring_metrics,
        ledger,
        Arc::new(PipelineEngine::new(pipe_cfg)),
        wine_bin,
        wine_prefix,
    )
}

fn resolve_effective_tools_dir(
    opts: &UnpackOptions,
    base_dir: &Path,
    observer: &dyn UnpackObserver,
) -> Result<Option<PathBuf>, String> {
    if let Some(ref explicit) = opts.tools_dir {
        return Ok(Some(explicit.clone()));
    }
    if !opts.auto_bootstrap {
        return Ok(None);
    }
    let Some(setup_exe) = find_setup_exe(base_dir) else {
        return Ok(None);
    };
    if sys_os::detect_innoextract_binary().is_none() {
        observer.on_log(
            "warn",
            "setup.exe found but innoextract is missing; proceeding with built-in templates",
        );
        return Ok(None);
    }
    observer.on_log("info", "Auto-bootstrapping helper tools from setup.exe...");
    let summary = auto_bootstrap_cached(&setup_exe)?;
    observer.on_log(
        "info",
        &format!(
            "Tools ready in {} ({} files, cached={})",
            summary.tools_dir.display(),
            summary.copied_files.len(),
            summary.from_cache
        ),
    );
    Ok(Some(summary.tools_dir))
}

fn filter_selected_bins(
    all_bins: Vec<PathBuf>,
    opts: &UnpackOptions,
    observer: &dyn UnpackObserver,
) -> Vec<PathBuf> {
    let allow: Option<BTreeSet<String>> = opts
        .selected_bins
        .as_ref()
        .map(|list| list.iter().map(|s| s.to_ascii_lowercase()).collect());

    all_bins
        .into_iter()
        .filter(|p| {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if let Some(ref set) = allow {
                return set.contains(&name);
            }
            if opts.skip_optional && classify_bin_filename(&name) != BinCategory::Core {
                observer.on_verify_entry(VerifyEventEntry {
                    phase: "pre".to_owned(),
                    path: name,
                    status: VerifyStatus::SkippedOptional,
                    detail: "skipped optional/selective archive".to_owned(),
                });
                return false;
            }
            true
        })
        .collect()
}

fn run_pre_verify(
    opts: &UnpackOptions,
    base_dir: &Path,
    selected_bins: &[PathBuf],
    observer: &dyn UnpackObserver,
) -> Result<(usize, usize), String> {
    if !opts.verify {
        return Ok((0, 0));
    }
    let bins_md5 = base_dir.join("MD5").join("fitgirl-bins.md5");
    if !bins_md5.is_file() {
        return Ok((0, 0));
    }

    let report = verify_input_bins(base_dir, &bins_md5)?;
    let selected_names: BTreeSet<String> = selected_bins
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
        .map(str::to_ascii_lowercase)
        .collect();

    let mut verified_count = 0usize;
    let mut skipped_opt = 0usize;

    for v in &report.verified {
        let base = Path::new(v)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(v)
            .to_ascii_lowercase();
        if opts.input_path.is_file() && !selected_names.contains(&base) {
            continue;
        }
        verified_count += 1;
        observer.on_verify_entry(VerifyEventEntry {
            phase: "pre".to_owned(),
            path: v.clone(),
            status: VerifyStatus::Verified,
            detail: "MD5 matched".to_owned(),
        });
    }

    for missing in &report.missing_optional {
        skipped_opt += 1;
        observer.on_verify_entry(VerifyEventEntry {
            phase: "pre".to_owned(),
            path: missing.clone(),
            status: VerifyStatus::SkippedOptional,
            detail: "SKIPPED (optional)".to_owned(),
        });
    }

    for bad in &report.mismatched {
        observer.on_verify_entry(VerifyEventEntry {
            phase: "pre".to_owned(),
            path: bad.clone(),
            status: VerifyStatus::Mismatch,
            detail: bad.clone(),
        });
    }

    if !report.mismatched.is_empty() {
        return Err(format!(
            "pre-extraction MD5 verification failed:\n  {}",
            report.mismatched.join("\n  ")
        ));
    }

    Ok((verified_count, skipped_opt))
}

struct ParsedSelected {
    items: Vec<(PathBuf, Archive)>,
    total_bytes: u64,
    total_files: usize,
}

fn parse_selected_archives(
    bin_paths: &[PathBuf],
    arc_ini: Option<&ArcIni>,
) -> Result<ParsedSelected, String> {
    let mut items = Vec::with_capacity(bin_paths.len());
    let mut total_bytes = 0u64;
    let mut total_files = 0usize;
    for p in bin_paths {
        let arc = Archive::open(p, arc_ini)
            .map_err(|e| format!("failed to parse {}: {e}", p.display()))?;
        let s = arc.summary();
        total_bytes = total_bytes.saturating_add(s.total_uncompressed_bytes);
        total_files += s.file_count;
        items.push((p.clone(), arc));
    }
    Ok(ParsedSelected {
        items,
        total_bytes,
        total_files,
    })
}

struct SessionProgress<'a> {
    started: Instant,
    total_bytes: u64,
    total_files: usize,
    bytes_done: AtomicU64,
    files_done: AtomicUsize,
    last_emit_ms: AtomicU64,
    active_archive: Mutex<String>,
    active_stage: Mutex<String>,
    stage_kind: Mutex<String>,
    active_stages: Mutex<Vec<PipelineStageNode>>,
    sleep_inhibited: bool,
    statuses: Mutex<BTreeMap<String, String>>,
    budget: Arc<MemoryBudget>,
    ring_metrics: Arc<RingMetrics>,
    observer: &'a dyn UnpackObserver,
}

impl<'a> SessionProgress<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        started: Instant,
        total_bytes: u64,
        total_files: usize,
        bins: &[PathBuf],
        budget: Arc<MemoryBudget>,
        ring_metrics: Arc<RingMetrics>,
        sleep_inhibited: bool,
        observer: &'a dyn UnpackObserver,
    ) -> Self {
        let mut statuses = BTreeMap::new();
        for p in bins {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                statuses.insert(name.to_owned(), "pending".to_owned());
            }
        }
        Self {
            started,
            total_bytes,
            total_files,
            bytes_done: AtomicU64::new(0),
            files_done: AtomicUsize::new(0),
            last_emit_ms: AtomicU64::new(0),
            active_archive: Mutex::new(String::new()),
            active_stage: Mutex::new("initializing".to_owned()),
            stage_kind: Mutex::new("native".to_owned()),
            active_stages: Mutex::new(Vec::new()),
            sleep_inhibited,
            statuses: Mutex::new(statuses),
            budget,
            ring_metrics,
            observer,
        }
    }

    fn set_archive_status(&self, archive: &str, status: &str) {
        self.statuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(archive.to_owned(), status.to_owned());
        self.emit(true);
    }

    fn set_stage(
        &self,
        archive: &str,
        stage: &str,
        has_shim: bool,
        stages: Vec<PipelineStageNode>,
    ) {
        archive.clone_into(
            &mut self
                .active_archive
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        stage.clone_into(
            &mut self
                .active_stage
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        *self
            .stage_kind
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = if has_shim {
            "shim".to_owned()
        } else {
            "native".to_owned()
        };
        *self
            .active_stages
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = stages;
        self.emit(true);
    }

    fn add_delta(&self, bytes: u64, files: usize) {
        if bytes > 0 {
            self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
        }
        if files > 0 {
            self.files_done.fetch_add(files, Ordering::Relaxed);
        }
        self.emit(false);
    }

    fn emit(&self, force: bool) {
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        if !force {
            let prev = self.last_emit_ms.load(Ordering::Relaxed);
            if elapsed_ms.saturating_sub(prev) < 100 {
                return;
            }
            if self
                .last_emit_ms
                .compare_exchange(prev, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
        }

        let done = self.bytes_done.load(Ordering::Relaxed);
        let files = self.files_done.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        let mb_per_sec = (done as f64) / (1024.0 * 1024.0) / secs;
        let percent = if self.total_bytes > 0 {
            ((done as f64 / self.total_bytes as f64) * 100.0).min(100.0)
        } else {
            100.0
        };
        let eta_secs = if done > 0 && self.total_bytes > done {
            let rate = (done as f64) / secs;
            if rate > 1.0 {
                #[allow(clippy::cast_sign_loss)]
                let s = ((self.total_bytes - done) as f64 / rate) as u64;
                s
            } else {
                0
            }
        } else {
            0
        };

        let snapshot = ProgressSnapshot {
            percent,
            bytes_done: done,
            bytes_total: self.total_bytes,
            files_done: files,
            files_total: self.total_files,
            mb_per_sec,
            live_ram_bytes: self.budget.used_bytes() + self.ring_metrics.live_bytes() as u64,
            max_ram_bytes: self.budget.max_bytes(),
            eta_secs,
            active_archive: self
                .active_archive
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            active_stage: self
                .active_stage
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            stage_kind: self
                .stage_kind
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            active_stages: self
                .active_stages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            sleep_inhibited: self.sleep_inhibited,
            archive_statuses: self
                .statuses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        };
        self.observer.on_progress(snapshot);
    }
}

fn dispatch_session_workers(
    opts: &UnpackOptions,
    mut parsed_items: Vec<(PathBuf, Archive)>,
    engine: &Arc<PipelineEngine>,
    ledger: &Arc<VerificationLedger>,
    tracker: &Arc<SessionProgress<'_>>,
    observer: &dyn UnpackObserver,
) -> Result<(usize, u64), String> {
    // Schedule pure-native archives before shim-bound archives so P-core workers saturate
    // immediately without waiting on `--shim-jobs` permits.
    parsed_items.sort_by_key(|(_, arc)| u8::from(!arc.summary().shim_codecs.is_empty()));
    let workers = opts.jobs.max(1).min(parsed_items.len());
    let queue = Mutex::new(parsed_items);
    let total_files = AtomicUsize::new(0);
    let total_bytes = AtomicU64::new(0);
    let errors = Mutex::new(Vec::<String>::new());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let q = &queue;
            let eng = Arc::clone(engine);
            let led = Arc::clone(ledger);
            let tr = Arc::clone(tracker);
            let errs = &errors;
            let files_acc = &total_files;
            let bytes_acc = &total_bytes;

            scope.spawn(move || {
                let _ = sys_os::set_pcore_qos();
                loop {
                    if opts.cancel.is_cancelled() {
                        break;
                    }
                    let next_item = {
                        let mut g = q.lock().unwrap_or_else(PoisonError::into_inner);
                        if g.is_empty() {
                            None
                        } else {
                            Some(g.remove(0))
                        }
                    };
                    let Some((bin_path, arc)) = next_item else {
                        break;
                    };
                    let bin_name = bin_path
                        .file_name()
                        .map_or_else(|| "archive.bin".to_owned(), |n| n.to_string_lossy().into_owned());
                    tr.set_archive_status(&bin_name, "extracting");

                    match extract_single_archive(
                        &bin_path,
                        &arc,
                        &opts.out_dir,
                        &eng,
                        &led,
                        &tr,
                        &opts.cancel,
                        opts.verify,
                    ) {
                        Ok((fc, bw)) => {
                            tr.set_archive_status(&bin_name, "done");
                            files_acc.fetch_add(fc, Ordering::Relaxed);
                            bytes_acc.fetch_add(bw, Ordering::Relaxed);
                            observer.on_log(
                                "info",
                                &format!("Completed {bin_name}: {fc} files, {bw} bytes"),
                            );
                        }
                        Err(e) => {
                            tr.set_archive_status(
                                &bin_name,
                                if opts.cancel.is_cancelled() {
                                    "cancelled"
                                } else {
                                    "failed"
                                },
                            );
                            errs.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(format!("{}: {e}", bin_path.display()));
                        }
                    }
                }
            });
        }
    });

    let errs = errors.into_inner().unwrap_or_else(PoisonError::into_inner);
    if !errs.is_empty() {
        return Err(errs.join("\n"));
    }
    Ok((
        total_files.load(Ordering::Relaxed),
        total_bytes.load(Ordering::Relaxed),
    ))
}

#[allow(clippy::too_many_arguments)]
fn extract_single_archive(
    bin_path: &Path,
    archive: &Archive,
    out_dir: &Path,
    engine: &PipelineEngine,
    ledger: &Arc<VerificationLedger>,
    tracker: &SessionProgress<'_>,
    cancel: &CancellationToken,
    verify_crc: bool,
) -> Result<(usize, u64), String> {
    let mut by_block: BTreeMap<usize, Vec<FileEntry>> = BTreeMap::new();
    for entry in &archive.entries {
        by_block
            .entry(entry.solid_block_index)
            .or_default()
            .push(entry.clone());
    }

    let mut files_done = 0usize;
    let mut bytes_done = 0u64;
    let bin_name = bin_path
        .file_name()
        .map_or_else(|| "archive".to_owned(), |n| n.to_string_lossy().into_owned());

    for sb in &archive.solid_blocks {
        if cancel.is_cancelled() {
            return Err("extraction cancelled".to_owned());
        }
        let block_entries = by_block.remove(&sb.index).unwrap_or_default();
        let hook = |b: u64, f: usize| tracker.add_delta(b, f);

        if sb.comp_size == 0 && sb.compressor == "storing" {
            let demux = SolidBlockDemuxWriter::new(
                out_dir,
                block_entries,
                Some(ledger),
                Some(&hook),
                Some(cancel),
                verify_crc,
            )
            .map_err(|e| e.to_string())?;
            files_done += demux.finish().map_err(|e| e.to_string())?;
            continue;
        }

        let has_shim = sb
            .method
            .stages
            .iter()
            .any(|s| s.kind == StageKind::ExternalShim);
        let stages = sb
            .method
            .decompression_stages()
            .map(|st| PipelineStageNode {
                name: st.raw.clone(),
                kind: match st.kind {
                    StageKind::Native => "native".to_owned(),
                    StageKind::ExternalShim => "shim".to_owned(),
                },
            })
            .collect();
        tracker.set_stage(&bin_name, &sb.compressor, has_shim, stages);

        let mut file = File::open(bin_path).map_err(|e| e.to_string())?;
        if sb.comp_size >= sys_os::NO_CACHE_THRESHOLD_BYTES {
            let _ = sys_os::set_file_nocache(&file);
        }
        file.seek(SeekFrom::Start(sb.offset))
            .map_err(|e| e.to_string())?;
        let mut bounded_reader = file.take(sb.comp_size);

        let (block_files, block_bytes) = run_with_async_demux(
            out_dir,
            block_entries,
            Some(ledger),
            Some(&hook),
            Some(cancel),
            verify_crc,
            |demux| {
                engine
                    .decompress_solid_block(&sb.method, &mut bounded_reader, demux)
                    .map(|st| st.output_bytes)
                    .map_err(|e| match e {
                        PipelineError::Cancelled => "extraction cancelled".to_owned(),
                        other => other.to_string(),
                    })
            },
        )?;

        files_done += block_files;
        bytes_done = bytes_done.saturating_add(block_bytes);
    }

    Ok((files_done, bytes_done))
}

fn run_post_verify(
    opts: &UnpackOptions,
    ledger: &VerificationLedger,
    observer: &dyn UnpackObserver,
) -> Result<usize, String> {
    if !opts.verify {
        return Ok(0);
    }
    let check = ledger.verify_manifests()?;
    for bad in &check.failures {
        observer.on_verify_entry(VerifyEventEntry {
            phase: "post".to_owned(),
            path: bad.clone(),
            status: VerifyStatus::Mismatch,
            detail: bad.clone(),
        });
    }
    if !check.failures.is_empty() {
        return Err(format!(
            "post-extraction inline verification failed:\n  {}",
            check.failures.join("\n  ")
        ));
    }
    for (path, hashes) in ledger.snapshot() {
        observer.on_verify_entry(VerifyEventEntry {
            phase: "post".to_owned(),
            path: path.to_string(),
            status: VerifyStatus::Verified,
            detail: format!("crc32={:08x} md5={}", hashes.crc32, hashes.md5_hex()),
        });
    }
    Ok(check.entries_checked)
}
