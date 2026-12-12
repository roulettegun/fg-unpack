#![forbid(unsafe_code)]
//! Native Tauri v2 desktop backend for `fg-unpack` (`fg-unpack-gui`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use arc_parser::ArcIni;
use codecs_shim::detect::detect_environment;
use codecs_shim::supervisor::CancellationToken;
use codecs_shim::ShimConfig;
use pipeline::{
    inspect_repack_dir, resolve_arc_ini_path, run_unpack_session, ProgressSnapshot,
    RepackInspection, UnpackObserver, UnpackOptions, VerifyEventEntry,
};
use serde::{Deserialize, Serialize};
use sys_os::{host_profile, install_hints, is_fast_prealloc_fs, InstallCommands};
use tauri::{AppHandle, Emitter, State, WindowEvent};

/// Shared cancellation handle for the currently active extraction session.
#[derive(Default)]
struct ExtractionState {
    active_cancel: Mutex<Option<CancellationToken>>,
    tools_dir: Mutex<Option<PathBuf>>,
}

impl ExtractionState {
    fn begin(&self) -> Result<(CancellationToken, Option<PathBuf>), String> {
        let mut guard = self
            .active_cancel
            .lock()
            .map_err(|_| "extraction state lock poisoned".to_owned())?;
        if guard.is_some() {
            return Err("an extraction session is already running".to_owned());
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        let tools_dir = self
            .tools_dir
            .lock()
            .ok()
            .and_then(|g| g.clone());
        Ok((token, tools_dir))
    }

    fn clear(&self) {
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = None;
        }
    }

    fn cancel_active(&self) -> bool {
        let active = self
            .active_cancel
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let Some(token) = active else {
            return false;
        };
        token.cancel();
        let wine_prefix = ShimConfig::default().wine_prefix;
        if let (Some(wine_bin), Some(prefix)) =
            (sys_os::detect_wine_binary(), wine_prefix.as_deref())
        {
            sys_os::kill_isolated_wineserver(&wine_bin, prefix);
        }
        true
    }
}

/// Environment Doctor payload sent to the frontend.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorStatus {
    /// Operating system name.
    pub os: String,
    /// Host CPU architecture.
    pub arch: String,
    /// Physical RAM in bytes.
    pub total_ram_bytes: u64,
    /// Default `--max-ram` budget in bytes.
    pub default_max_ram_bytes: u64,
    /// Detected Performance/logical cores.
    pub perf_cores: usize,
    /// Recommended external Wine shim concurrency ceiling.
    pub default_shim_jobs: usize,
    /// Whether the target path/CWD filesystem supports fast extent pre-allocation.
    pub prealloc_supported: bool,
    /// Available x86_64 execution layer (`Rosetta 2`, `Box64`, `Native x86_64`).
    pub translator: Option<String>,
    /// Detected Wine binary path.
    pub wine_bin: Option<String>,
    /// Detected Wine version string.
    pub wine_version: Option<String>,
    /// Detected `innoextract` binary path.
    pub innoextract_bin: Option<String>,
    /// Copyable OS install commands for missing dependencies.
    pub install_commands: InstallCommands,
    /// External proprietary binaries found in `tools_dir`.
    pub found_tools: Vec<String>,
    /// Known external proprietary binaries missing from `tools_dir`.
    pub missing_tools: Vec<String>,
}

/// Request payload from the frontend to start an extraction session.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtractRequest {
    /// Source FitGirl repack folder or `.bin` archive path.
    pub repack_dir: String,
    /// Destination directory.
    pub out_dir: String,
    /// Optional explicit `--tools-dir`.
    pub tools_dir: Option<String>,
    /// Optional explicit `--arc-ini`.
    pub arc_ini: Option<String>,
    /// Auto-extract tools from `setup.exe` using `innoextract` if `tools_dir` is omitted.
    pub auto_bootstrap: bool,
    /// Selected `.bin` archive filenames.
    pub selected_bins: Vec<String>,
    /// Maximum RAM ceiling in GiB (`--max-ram`).
    pub max_ram_gb: f64,
    /// Native archive worker concurrency (`--jobs`).
    pub jobs: usize,
    /// External Wine shim concurrency (`--shim-jobs`).
    pub shim_jobs: usize,
    /// Verify `fitgirl-bins.md5` pre-extraction and inline MD5/CRC32 post-extraction.
    pub verify: bool,
}

#[derive(Debug, Clone, Serialize)]
struct LogPayload {
    timestamp_ms: u64,
    level: String,
    message: String,
}

#[derive(Debug, Clone, Serialize)]
struct DonePayload {
    cancelled: bool,
    files_extracted: usize,
    bytes_written: u64,
    elapsed_secs: f64,
    pre_verified: usize,
    pre_skipped_optional: usize,
    inline_verified: usize,
}

#[derive(Debug, Clone, Serialize)]
struct ErrorPayload {
    message: String,
}

struct TauriObserver {
    app: AppHandle,
    last_emit: Mutex<Instant>,
}

impl TauriObserver {
    fn new(app: AppHandle) -> Self {
        Self {
            app,
            last_emit: Mutex::new(
                Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(Instant::now),
            ),
        }
    }

    fn now_ms() -> u64 {
        u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
        )
        .unwrap_or(u64::MAX)
    }
}

impl UnpackObserver for TauriObserver {
    fn on_progress(&self, snapshot: ProgressSnapshot) {
        let should_emit = if snapshot.percent >= 99.9 {
            true
        } else if let Ok(mut last) = self.last_emit.lock() {
            if last.elapsed() >= std::time::Duration::from_millis(80) {
                *last = Instant::now();
                true
            } else {
                false
            }
        } else {
            true
        };
        if should_emit {
            let _ = self.app.emit("unpack://progress", snapshot);
        }
    }

    fn on_verify_entry(&self, entry: VerifyEventEntry) {
        let _ = self.app.emit("unpack://verify", entry);
    }

    fn on_log(&self, level: &str, message: &str) {
        let payload = LogPayload {
            timestamp_ms: Self::now_ms(),
            level: level.to_owned(),
            message: message.to_owned(),
        };
        let _ = self.app.emit("unpack://log", payload);
    }
}

/// Inspects a FitGirl repack directory (or single `.bin`) without extracting payloads.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn inspect_repack(
    repack_dir: String,
    tools_dir: Option<String>,
    out_dir: Option<String>,
    state: State<'_, Arc<ExtractionState>>,
) -> Result<RepackInspection, String> {
    let tools_path = tools_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Ok(mut guard) = state.tools_dir.lock() {
        (*guard).clone_from(&tools_path);
    }
    let out_path = out_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    inspect_repack_dir(
        &PathBuf::from(repack_dir),
        tools_path.as_deref(),
        None,
        out_path.as_deref(),
    )
}

/// Probes host hardware, filesystem pre-allocation, Wine/Rosetta 2/Box64, `innoextract`, and tools.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn run_doctor(
    tools_dir: Option<String>,
    state: State<'_, Arc<ExtractionState>>,
) -> DoctorStatus {
    let profile = host_profile();
    let probe_path = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let prealloc_supported = is_fast_prealloc_fs(&probe_path);

    let effective_tools = tools_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| state.tools_dir.lock().ok().and_then(|g| g.clone()));
    let ini_path = resolve_arc_ini_path(None, effective_tools.as_deref());
    let ini = ini_path
        .as_deref()
        .map(ArcIni::from_file)
        .transpose()
        .ok()
        .flatten();
    let env_report = detect_environment(effective_tools.as_deref(), ini.as_ref());

    DoctorStatus {
        os: profile.os,
        arch: profile.arch,
        total_ram_bytes: profile.total_ram_bytes,
        default_max_ram_bytes: profile.default_max_ram_bytes,
        perf_cores: profile.perf_cores,
        default_shim_jobs: profile.default_shim_jobs,
        prealloc_supported,
        translator: env_report.translator.map(str::to_owned),
        wine_bin: env_report.wine_bin.map(|p| p.display().to_string()),
        wine_version: env_report.wine_version,
        innoextract_bin: env_report.innoextract_bin.map(|p| p.display().to_string()),
        install_commands: install_hints(),
        found_tools: env_report.found_tools,
        missing_tools: env_report.missing_tools,
    }
}

/// Starts asynchronous extraction in a background worker thread, streaming Tauri events.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn start_extraction(
    request: ExtractRequest,
    app: AppHandle,
    state: State<'_, Arc<ExtractionState>>,
) -> Result<(), String> {
    let (cancel, remembered_tools) = state.begin()?;
    let shared_state = Arc::clone(state.inner());

    let tools_dir = request
        .tools_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or(remembered_tools);
    let arc_ini = request
        .arc_ini
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    #[allow(clippy::cast_sign_loss)]
    let max_ram_bytes = if request.max_ram_gb > 0.0 && request.max_ram_gb.is_finite() {
        let clamped_gb = request.max_ram_gb.clamp(0.25, 1024.0);
        (clamped_gb * 1024.0 * 1024.0 * 1024.0) as u64
    } else {
        host_profile().default_max_ram_bytes
    };

    let selected_bins = if request.selected_bins.is_empty() {
        None
    } else {
        Some(request.selected_bins.clone())
    };

    let opts = UnpackOptions {
        input_path: PathBuf::from(request.repack_dir.trim()),
        out_dir: PathBuf::from(request.out_dir.trim()),
        arc_ini,
        tools_dir,
        auto_bootstrap: request.auto_bootstrap,
        selected_bins,
        skip_optional: false,
        max_ram_bytes,
        jobs: request.jobs.max(1),
        shim_jobs: request.shim_jobs.max(1),
        verify: request.verify,
        cancel: cancel.clone(),
    };

    std::thread::Builder::new()
        .name("fg-unpack-session".to_owned())
        .spawn(move || {
            let observer = TauriObserver::new(app.clone());
            let result = run_unpack_session(&opts, &observer);
            shared_state.clear();

            match result {
                Ok(report) => {
                    let payload = DonePayload {
                        cancelled: cancel.is_cancelled(),
                        files_extracted: report.files_extracted,
                        bytes_written: report.bytes_written,
                        elapsed_secs: report.elapsed_secs,
                        pre_verified: report.pre_verified_bins,
                        pre_skipped_optional: report.pre_skipped_optional,
                        inline_verified: report.inline_verified_entries,
                    };
                    let _ = app.emit("unpack://done", payload);
                }
                Err(err) => {
                    if cancel.is_cancelled() {
                        let payload = DonePayload {
                            cancelled: true,
                            files_extracted: 0,
                            bytes_written: 0,
                            elapsed_secs: 0.0,
                            pre_verified: 0,
                            pre_skipped_optional: 0,
                            inline_verified: 0,
                        };
                        let _ = app.emit("unpack://done", payload);
                    } else {
                        let _ = app.emit("unpack://error", ErrorPayload { message: err });
                    }
                }
            }
        })
        .map_err(|e| {
            state.clear();
            format!("failed to spawn extraction thread: {e}")
        })?;

    Ok(())
}

/// Requests immediate cooperative cancellation and isolated Wine process-group cleanup.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn cancel_extraction(state: State<'_, Arc<ExtractionState>>) -> bool {
    state.cancel_active()
}

/// Opens an existing directory or file in Finder (macOS) or the default Linux file manager.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn open_in_file_manager(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("output path is empty".to_owned());
    }
    let target = PathBuf::from(trimmed);
    if !target.exists() {
        return Err(format!("path does not exist: {}", target.display()));
    }

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("/usr/bin/open");
        c.arg(&target);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let bin = sys_os::find_in_path("xdg-open")
            .ok_or_else(|| "xdg-open not found in PATH".to_owned())?;
        let mut c = std::process::Command::new(bin);
        c.arg(&target);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Err("file manager integration is only supported on macOS and Linux".to_owned());

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to open {}: {e}", target.display()))
    }
}

/// Dispatches an OS notification cleanly without shell string interpolation.
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
fn send_native_notification(title: String, body: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "--",
                &title,
                &body,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to trigger macOS notification: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(bin) = sys_os::find_in_path("notify-send") {
            let _ = std::process::Command::new(bin)
                .args(["--app-name=FG Unpack", "--", &title, &body])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (title, body);
        Ok(())
    }
}

fn main() {
    let extraction_state = Arc::new(ExtractionState::default());

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::clone(&extraction_state))
        .on_window_event(move |_window, event| {
            if matches!(event, WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed) {
                extraction_state.cancel_active();
            }
        })
        .invoke_handler(tauri::generate_handler![
            inspect_repack,
            run_doctor,
            start_extraction,
            cancel_extraction,
            open_in_file_manager,
            send_native_notification,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|err| {
            eprintln!("error while running FG Unpack desktop application: {err}");
            std::process::exit(1);
        });
}

#[cfg(test)]
mod tests {
    use super::ExtractionState;

    #[test]
    fn begin_and_cancel_tracks_active_token() {
        let state = ExtractionState::default();
        assert!(!state.cancel_active());

        let (token, _) = state.begin().expect("first begin should succeed");
        assert!(!token.is_cancelled());
        assert!(state.begin().is_err(), "concurrent session must be rejected");

        assert!(state.cancel_active());
        assert!(token.is_cancelled());

        state.clear();
        assert!(!state.cancel_active());
    }
}
