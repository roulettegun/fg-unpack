//! Cross-platform macOS and Linux OS primitives (`preallocate`, QoS, memory/disk probes, Wine/translator detection, process-group kill).
//!
//! All `unsafe` syscall boundaries are isolated strictly inside `macos.rs`, `linux.rs`, and
//! Unix signal/process-group helpers with explicit `// SAFETY:` invariants.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 8 GiB threshold used to protect 8 GiB hosts from Wine/swap thrashing.
pub const EIGHT_GIB: u64 = 8 * 1024 * 1024 * 1024;

/// Minimum sequential file size (4 MiB) before bypassing or dropping OS page cache.
pub const NO_CACHE_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;

/// Outcome of a filesystem extent pre-allocation call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreallocOutcome {
    /// Successfully pre-allocated extents (`F_PREALLOCATE` on APFS or `posix_fallocate` on Linux).
    Preallocated,
    /// Underlying filesystem does not support pre-allocation (graceful fallback).
    Unsupported,
    /// `len == 0` (nothing to pre-allocate).
    SkippedEmpty,
}

/// Host hardware and default resource-budget profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProfile {
    /// Operating system identifier (`"macos"` or `"linux"`).
    pub os: String,
    /// CPU architecture (`"aarch64"` or `"x86_64"`).
    pub arch: String,
    /// Physical memory in bytes.
    pub total_ram_bytes: u64,
    /// Recommended `--max-ram` default in bytes.
    pub default_max_ram_bytes: u64,
    /// Detected Performance cores (or logical cores on Linux).
    pub perf_cores: usize,
    /// Recommended `--shim-jobs` default.
    pub default_shim_jobs: usize,
}

/// Actionable OS-specific install commands when `innoextract` or `wine` are missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallCommands {
    /// Command to install `innoextract`.
    pub innoextract: String,
    /// Command to install `wine`.
    pub wine: String,
    /// Combined single-line install command.
    pub combined: String,
}

/// Collects the current host's [`HostProfile`].
#[must_use]
pub fn host_profile() -> HostProfile {
    let total_ram_bytes = host_memory_bytes();
    HostProfile {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        total_ram_bytes,
        default_max_ram_bytes: default_max_ram_bytes(total_ram_bytes),
        perf_cores: perf_core_count(),
        default_shim_jobs: default_shim_jobs(total_ram_bytes),
    }
}

/// Computes the default `--max-ram` budget in bytes (45% on <= 8 GiB hosts, 60% above).
#[must_use]
pub fn default_max_ram_bytes(total_ram_bytes: u64) -> u64 {
    let clamped = total_ram_bytes.max(512 * 1024 * 1024);
    if clamped <= EIGHT_GIB {
        (clamped * 45) / 100
    } else {
        (clamped * 60) / 100
    }
}

/// Computes the default `--shim-jobs` concurrency ceiling (`1` on <= 8 GiB hosts, `2` above).
#[must_use]
pub fn default_shim_jobs(total_ram_bytes: u64) -> usize {
    if total_ram_bytes <= EIGHT_GIB {
        1
    } else {
        2
    }
}

/// Pre-allocates `len` bytes for `file` using APFS `F_PREALLOCATE` (macOS) or `posix_fallocate` (Linux).
pub fn preallocate_file(file: &File, len: u64) -> io::Result<PreallocOutcome> {
    if len == 0 {
        return Ok(PreallocOutcome::SkippedEmpty);
    }
    #[cfg(target_os = "macos")]
    {
        macos::preallocate_apfs(file, len)
    }
    #[cfg(target_os = "linux")]
    {
        linux::preallocate_linux(file, len)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = file;
        Ok(PreallocOutcome::Unsupported)
    }
}

/// Hints the OS not to retain sequential file pages in the buffer cache (`F_NOCACHE` on macOS).
#[must_use]
pub fn set_file_nocache(file: &File) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::set_file_nocache(file)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        true
    }
}

/// Advises the OS to drop flushed pages from page cache (`POSIX_FADV_DONTNEED` on Linux).
#[must_use]
pub fn advise_file_dontneed(file: &File, offset: u64, len: u64) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::advise_file_dontneed(file, offset, len)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, len);
        true
    }
}

/// Pins the current worker thread to Performance cores on Apple Silicon (`QOS_CLASS_USER_INITIATED`).
#[must_use]
pub fn set_pcore_qos() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::set_pcore_qos()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Queries total physical memory in bytes.
#[must_use]
pub fn host_memory_bytes() -> u64 {
    #[cfg(target_os = "macos")]
    {
        macos::host_memory_bytes()
    }
    #[cfg(target_os = "linux")]
    {
        linux::host_memory_bytes()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        EIGHT_GIB
    }
}

/// Queries Performance core count (macOS Apple Silicon) or available parallelism (Linux).
#[must_use]
pub fn perf_core_count() -> usize {
    #[cfg(target_os = "macos")]
    {
        macos::perf_core_count()
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
    }
}

/// Queries current process peak resident set size (RSS) in bytes.
#[must_use]
pub fn peak_rss_bytes() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` points to valid writable `libc::rusage` storage for `RUSAGE_SELF`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    // SAFETY: `getrusage` returned 0, initializing `usage`.
    let u = unsafe { usage.assume_init() };
    let raw = u64::try_from(u.ru_maxrss).unwrap_or(0);
    #[cfg(target_os = "macos")]
    {
        // Darwin reports `ru_maxrss` in bytes.
        raw
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Linux and BSDs report `ru_maxrss` in KiB.
        raw.saturating_mul(1024)
    }
}

/// Returns `true` if `path` resides on a pre-allocation-friendly filesystem (`apfs`, `ext4`, `btrfs`, `xfs`).
#[must_use]
pub fn is_fast_prealloc_fs(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_apfs_path(path)
    }
    #[cfg(target_os = "linux")]
    {
        linux::is_fast_prealloc_fs(path)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        false
    }
}

/// Queries free bytes available to the current user at `path` (walking up to existing ancestor if needed).
#[must_use]
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let existing = existing_ancestor(path)?;
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let c_path = CString::new(existing.to_string_lossy().as_bytes()).ok()?;
        let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: `c_path` is a valid NUL-terminated path and `st` is writable `libc::statvfs`.
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        // SAFETY: `statvfs` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        #[allow(clippy::unnecessary_fallible_conversions)]
        let bavail = u64::try_from(st.f_bavail).ok()?;
        #[allow(clippy::unnecessary_fallible_conversions, clippy::useless_conversion)]
        let frsize = if st.f_frsize > 0 {
            u64::try_from(st.f_frsize).ok()?
        } else {
            u64::try_from(st.f_bsize).ok()?
        };
        bavail.checked_mul(frsize)
    }
    #[cfg(not(unix))]
    {
        let _ = existing;
        None
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    loop {
        if cur.exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Returns the user's cache directory for `fg-unpack` (`~/Library/Caches/fg-unpack` on macOS,
/// `$XDG_CACHE_HOME/fg-unpack` or `~/.cache/fg-unpack` on Linux).
#[must_use]
pub fn app_cache_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Caches/fg-unpack");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("fg-unpack");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".cache/fg-unpack");
        }
    }
    std::env::temp_dir().join("fg-unpack-cache")
}

/// Returns the isolated `WINEPREFIX` used exclusively by `fg-unpack` Wine workers.
///
/// Keeping Wine workers in a dedicated prefix allows `wineserver -k` during cancellation
/// to terminate zombie Windows child processes without affecting any unrelated Wine apps.
#[must_use]
pub fn isolated_wine_prefix() -> PathBuf {
    app_cache_dir().join("wineprefix")
}

/// Searches `PATH` for `bin_name` without invoking a shell.
#[must_use]
pub fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Detects a Wine / Proton / CrossOver / Whisky runtime binary on the current host.
#[must_use]
pub fn detect_wine_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("FG_UNPACK_WINE") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    for candidate in ["wine", "wine64"] {
        if let Some(found) = find_in_path(candidate) {
            return Some(found);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(p) = macos::detect_macos_wine() {
            return Some(p);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(p) = linux::detect_linux_wine() {
            return Some(p);
        }
    }
    None
}

/// Locates the `wineserver` binary corresponding to `wine_bin`.
#[must_use]
pub fn detect_wineserver_binary(wine_bin: &Path) -> Option<PathBuf> {
    if let Some(parent) = wine_bin.parent() {
        let sibling = parent.join("wineserver");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    find_in_path("wineserver").or_else(|| {
        for p in ["/opt/homebrew/bin/wineserver", "/usr/local/bin/wineserver"] {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        None
    })
}

/// Detects x86_64 execution capability (`Rosetta 2` on macOS ARM64, `Box64` on Linux ARM64,
/// or `Native x86_64` on x86_64 hosts).
#[must_use]
pub fn detect_x86_translator() -> Option<&'static str> {
    if cfg!(target_arch = "x86_64") {
        return Some("Native x86_64");
    }
    #[cfg(target_os = "macos")]
    {
        if macos::probe_rosetta2() {
            return Some("Rosetta 2");
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        if find_in_path("box64").is_some() {
            return Some("Box64");
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Detects `innoextract` in `PATH` or common package manager prefixes.
#[must_use]
pub fn detect_innoextract_binary() -> Option<PathBuf> {
    if let Some(found) = find_in_path("innoextract") {
        return Some(found);
    }
    for p in [
        "/opt/homebrew/bin/innoextract",
        "/usr/local/bin/innoextract",
        "/usr/bin/innoextract",
    ] {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    None
}

/// Returns OS-tailored install commands for `innoextract` and `wine`.
#[must_use]
pub fn install_hints() -> InstallCommands {
    #[cfg(target_os = "macos")]
    {
        InstallCommands {
            innoextract: "brew install innoextract".to_owned(),
            wine: "brew install --cask wine-stable".to_owned(),
            combined: "brew install innoextract && brew install --cask wine-stable".to_owned(),
        }
    }
    #[cfg(target_os = "linux")]
    {
        linux::linux_install_hints()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        InstallCommands {
            innoextract: "install innoextract via your package manager".to_owned(),
            wine: "install wine via your package manager".to_owned(),
            combined: "install innoextract and wine via your package manager".to_owned(),
        }
    }
}

/// Configures a `Command` to spawn in its own POSIX process group (`setpgid(0, 0)`),
/// enabling clean subtree termination via [`terminate_process_group`].
pub fn configure_new_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `pre_exec` closure runs in the forked child before `exec` and invokes only
        // async-signal-safe `libc::setpgid(0, 0)`.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Sends `SIGKILL` to every process in process group `pgid`.
pub fn terminate_process_group(pgid: u32) {
    #[cfg(unix)]
    {
        if pgid == 0 {
            return;
        }
        if let Ok(pid) = libc::pid_t::try_from(pgid) {
            // SAFETY: `pid > 0`, so `killpg(pid, SIGKILL)` sends SIGKILL strictly to that child
            // process group without affecting the parent or unrelated processes.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
    }
}

/// Kills the isolated `wineserver` associated with `prefix` (`WINEPREFIX=<prefix> wineserver -k`).
pub fn kill_isolated_wineserver(wine_bin: &Path, prefix: &Path) {
    let Some(wineserver) = detect_wineserver_binary(wine_bin) else {
        return;
    };
    let Ok(mut child) = Command::new(wineserver)
        .arg("-k")
        .env("WINEPREFIX", prefix)
        .env("WINEDEBUG", "-all")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

static SIGNAL_CANCELLED: AtomicBool = AtomicBool::new(false);
static SIGNAL_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

#[cfg(unix)]
extern "C" fn handle_sig(_sig: libc::c_int) {
    SIGNAL_CANCELLED.store(true, Ordering::Relaxed);
}

/// Installs an async-signal-safe `SIGINT`/`SIGTERM` handler and returns whether a signal fired.
///
/// Call [`poll_os_interrupt`] periodically or from a lightweight watcher thread to trigger
/// [`CancellationToken::cancel`].
pub fn install_interrupt_signal_hook() {
    SIGNAL_CANCELLED.store(false, Ordering::SeqCst);
    #[cfg(unix)]
    {
        SIGNAL_HOOK_INSTALLED.get_or_init(|| {
            let fn_ptr: extern "C" fn(libc::c_int) = handle_sig;
            let handler = fn_ptr as *const () as libc::sighandler_t;
            // SAFETY: `handle_sig` only performs an async-signal-safe atomic store (`AtomicBool::store`).
            unsafe {
                libc::signal(libc::SIGINT, handler);
                libc::signal(libc::SIGTERM, handler);
            }
        });
    }
}

/// Returns `true` if `SIGINT` or `SIGTERM` has been received since [`install_interrupt_signal_hook`].
#[must_use]
pub fn poll_os_interrupt() -> bool {
    SIGNAL_CANCELLED.load(Ordering::Relaxed)
}

/// RAII guard preventing host idle/sleep while a long extraction runs.
///
/// Spawns `caffeinate` on macOS or `systemd-inhibit` on Linux and guarantees
/// process termination when dropped (on completion, error, or cancellation).
pub struct SleepInhibitor {
    child: Option<std::process::Child>,
}

impl SleepInhibitor {
    /// Attempts to acquire an OS idle/sleep assertion for `reason`.
    ///
    /// Gracefully degrades to a no-op guard when the host helper is unavailable
    /// (for example, inside minimal containers or CI environments).
    #[must_use]
    pub fn acquire(reason: &str) -> Self {
        #[cfg(target_os = "macos")]
        {
            let _ = reason;
            let bin = PathBuf::from("/usr/bin/caffeinate");
            let exe = if bin.is_file() {
                Some(bin)
            } else {
                find_in_path("caffeinate")
            };
            let Some(exe_path) = exe else {
                return Self { child: None };
            };
            let parent_pid = std::process::id().to_string();
            let child = Command::new(exe_path)
                .args(["-d", "-i", "-w", &parent_pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(target_os = "linux")]
        {
            let Some(exe_path) = find_in_path("systemd-inhibit") else {
                return Self { child: None };
            };
            let mut cmd = Command::new(exe_path);
            cmd.args([
                "--what=idle:sleep",
                "--who=fg-unpack",
                "--why",
                reason,
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            configure_new_process_group(&mut cmd);
            let child = cmd.spawn().ok();
            Self { child }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = reason;
            Self { child: None }
        }
    }

    /// Returns `true` if a system sleep-inhibitor process is currently held.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.child.is_some()
    }

    /// Returns the OS process ID of the sleep-inhibitor helper, if active.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(std::process::Child::id)
    }

    /// Explicitly terminates and reaps the underlying sleep-inhibitor process.
    pub fn release(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(target_os = "linux")]
            terminate_process_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn memory_defaults_protect_8gib_and_scale_above() {
        let g8 = 8 * 1024 * 1024 * 1024u64;
        let g16 = 16 * 1024 * 1024 * 1024u64;

        assert_eq!(default_shim_jobs(g8), 1);
        assert_eq!(default_max_ram_bytes(g8), (g8 * 45) / 100);
        assert_eq!(default_shim_jobs(g16), 2);
        assert_eq!(default_max_ram_bytes(g16), (g16 * 60) / 100);
    }

    #[test]
    fn host_probes_and_prealloc_work_cleanly() {
        let prof = host_profile();
        assert!(prof.total_ram_bytes > 0);
        assert!(prof.perf_cores >= 1);
        assert!(isolated_wine_prefix().ends_with("wineprefix"));

        let tmp = TempDir::new().unwrap();
        assert!(available_disk_bytes(tmp.path()).is_some_and(|b| b > 0));
        assert!(available_disk_bytes(&tmp.path().join("nonexistent_subdir")).is_some());

        let f = File::create(tmp.path().join("alloc.bin")).unwrap();
        let outcome = preallocate_file(&f, 64 * 1024).unwrap();
        assert_ne!(outcome, PreallocOutcome::SkippedEmpty);
        let hints = install_hints();
        assert!(!hints.combined.is_empty());
    }

    #[test]
    fn process_group_kill_terminates_child_promptly() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_new_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id();

        terminate_process_group(pid);
        let status = child.wait().expect("reap killed child");
        assert!(!status.success());
    }

    #[test]
    fn sleep_inhibitor_guard_acquires_and_cleans_up_on_drop() {
        let mut guard = SleepInhibitor::acquire("fg-unpack unit test");
        #[cfg(target_os = "macos")]
        {
            assert!(guard.is_active(), "caffeinate should launch on macOS");
        }
        if let Some(pid) = guard.pid() {
            guard.release();
            assert!(!guard.is_active());
            assert!(guard.pid().is_none());

            #[cfg(unix)]
            {
                let pid_t = libc::pid_t::try_from(pid).expect("valid pid");
                // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
                let rc = unsafe { libc::kill(pid_t, 0) };
                assert_eq!(rc, -1, "sleep inhibitor process should be terminated and reaped");
            }
        }
    }

    #[test]
    fn nocache_and_fadvise_hints_succeed_on_regular_file() {
        use std::io::Write;
        let tmp = TempDir::new().unwrap();
        let mut f = File::create(tmp.path().join("seq.bin")).unwrap();
        f.write_all(&[0xABu8; 8192]).unwrap();
        assert!(set_file_nocache(&f));
        assert!(advise_file_dontneed(&f, 0, 8192));
    }
}
