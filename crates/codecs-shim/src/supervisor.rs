#![forbid(unsafe_code)]
//! Bounded concurrency semaphore, cancellation token, buffered stdio/file runner, timeout watchdog, and crash recovery.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arc_parser::IoMode;
use tempfile::TempDir;

use crate::command::{build_command, lookup_builtin_template, PreparedCommand};
use crate::detect::WinePrefixGuard;
use crate::{ShimConfig, ShimError};

/// Streaming I/O pipe buffer size (2 MiB) to minimize Wine stdio syscall overhead.
const PIPE_BUF_SIZE: usize = 2 * 1024 * 1024;

/// Builds high-throughput Wine runtime environment variables (`WINEMSYNC`, `WINEFSYNC`, `WINEDLLOVERRIDES`).
#[must_use]
pub fn wine_env_vars(prefix: Option<&Path>) -> Vec<(&'static str, String)> {
    let mut vars = vec![
        ("WINEDEBUG", "-all".to_owned()),
        ("WINEARCH", "win64".to_owned()),
        ("WINEDLLOVERRIDES", "mscoree,mshtml=".to_owned()),
    ];
    #[cfg(target_os = "macos")]
    {
        vars.push(("WINEMSYNC", "1".to_owned()));
    }
    #[cfg(target_os = "linux")]
    {
        vars.push(("WINEFSYNC", "1".to_owned()));
        vars.push(("WINEESYNC", "1".to_owned()));
    }
    if let Some(p) = prefix {
        vars.push(("WINEPREFIX", p.display().to_string()));
    }
    vars
}

/// Maximum stderr bytes retained from a shim child process (prevents stderr pipe deadlock & OOM).
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Cooperative cancellation token + active process-group registry for instant orphan-free cleanup.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
    active_pgids: Arc<Mutex<BTreeSet<u32>>>,
    active_wine: Arc<Mutex<Option<(PathBuf, PathBuf)>>>,
}

impl CancellationToken {
    /// Creates a new uncancelled [`CancellationToken`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Cancels active work, terminates all active child process groups, and runs `wineserver -k`
    /// on the isolated `fg-unpack` prefix if any Wine worker was active.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let pgids: Vec<u32> = self
            .active_pgids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        for pgid in pgids {
            sys_os::terminate_process_group(pgid);
        }
        if let Some((wine_bin, prefix)) = self
            .active_wine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            sys_os::kill_isolated_wineserver(&wine_bin, &prefix);
        }
    }

    fn register_child(&self, pid: u32, wine_info: Option<(PathBuf, PathBuf)>) {
        self.active_pgids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid);
        if let Some(info) = wine_info {
            *self
                .active_wine
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(info);
        }
        // Handle race where cancel() ran right before registration.
        if self.is_cancelled() {
            sys_os::terminate_process_group(pid);
        }
    }

    fn unregister_child(&self, pid: u32) {
        self.active_pgids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pid);
    }
}

/// Shared concurrency semaphore limiting active Wine/shim subprocesses (`--shim-jobs`).
#[derive(Debug)]
pub struct ShimSemaphore {
    state: Mutex<usize>,
    cvar: Condvar,
    max_permits: usize,
}

impl ShimSemaphore {
    /// Creates a semaphore allowing at most `max_permits` concurrent shim invocations.
    #[must_use]
    pub fn new(max_permits: usize) -> Arc<Self> {
        let cap = max_permits.max(1);
        Arc::new(Self {
            state: Mutex::new(cap),
            cvar: Condvar::new(),
            max_permits: cap,
        })
    }

    /// Returns the configured maximum permit count (`--shim-jobs`).
    #[must_use]
    pub fn max_permits(&self) -> usize {
        self.max_permits
    }

    /// Blocks until a permit is available, returning an RAII [`ShimPermit`].
    pub fn acquire(self: &Arc<Self>) -> ShimPermit {
        let mut avail = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while *avail == 0 {
            avail = self.cvar.wait(avail).unwrap_or_else(PoisonError::into_inner);
        }
        *avail -= 1;
        ShimPermit {
            sem: Arc::clone(self),
        }
    }
}

/// RAII concurrency permit released on drop.
#[derive(Debug)]
pub struct ShimPermit {
    sem: Arc<ShimSemaphore>,
}

impl Drop for ShimPermit {
    fn drop(&mut self) {
        let mut avail = self.sem.state.lock().unwrap_or_else(PoisonError::into_inner);
        *avail = (*avail + 1).min(self.sem.max_permits);
        self.sem.cvar.notify_one();
    }
}

/// Executes a single attempt of `stage` in [`IoMode::Stdio`] using scoped pipe threads.
pub fn run_stdio_attempt(
    prepared: &PreparedCommand,
    tools_dir: Option<&Path>,
    wine_prefix: Option<&Path>,
    timeout: Duration,
    cancel: &CancellationToken,
    input: &mut (dyn Read + Send),
    output: &mut (dyn Write + Send),
) -> Result<u64, ShimError> {
    if cancel.is_cancelled() {
        return Err(ShimError::Cancelled);
    }
    if prepared.uses_wine {
        WinePrefixGuard::global()
            .ensure_prewarmed(&prepared.program, wine_prefix, Duration::from_secs(30))
            .map_err(ShimError::MissingRuntime)?;
    }

    let mut child = spawn_child(prepared, tools_dir, wine_prefix, true)?;
    let child_pid = child.id();
    let wine_reg = if prepared.uses_wine {
        wine_prefix.map(|p| (prepared.program.clone(), p.to_path_buf()))
    } else {
        None
    };
    cancel.register_child(child_pid, wine_reg);

    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| ShimError::SubprocessFailed("missing child stdin".to_owned()))?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| ShimError::SubprocessFailed("missing child stdout".to_owned()))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| ShimError::SubprocessFailed("missing child stderr".to_owned()))?;

    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let stderr_ring = Arc::new(Mutex::new(Vec::<u8>::new()));
    let timed_out = Arc::new(Mutex::new(false));

    let (write_res, read_res, exit_status) = std::thread::scope(|scope| {
        let err_buf = Arc::clone(&stderr_ring);
        let err_handle = scope.spawn(move || drain_stderr_ring(child_stderr, &err_buf));

        let act_write = Arc::clone(&last_activity);
        let write_handle = scope.spawn(move || pump_stdin(input, child_stdin, &act_write, cancel));

        let act_read = Arc::clone(&last_activity);
        let read_handle =
            scope.spawn(move || pump_stdout(child_stdout, output, &act_read, cancel));

        let status = wait_with_watchdog(&mut child, &last_activity, timeout, &timed_out, cancel);
        let _ = err_handle.join();
        let wr = write_handle
            .join()
            .unwrap_or_else(|_| Err("stdin pump panicked".to_owned()));
        let rr = read_handle
            .join()
            .unwrap_or_else(|_| Err("stdout pump panicked".to_owned()));
        (wr, rr, status)
    });

    cancel.unregister_child(child_pid);

    if cancel.is_cancelled() {
        return Err(ShimError::Cancelled);
    }

    let stderr_text = read_stderr_string(&stderr_ring);
    check_exit_status(exit_status, &timed_out, timeout, &stderr_text)?;
    if let Err(e) = write_res {
        return Err(ShimError::SubprocessFailed(format!(
            "{e} (stderr: {stderr_text})"
        )));
    }
    read_res.map_err(|e| ShimError::SubprocessFailed(format!("{e} (stderr: {stderr_text})")))
}

/// Executes a single attempt of `stage` in [`IoMode::TempFiles`] using a RAII `TempDir`.
pub fn run_tempfile_attempt(
    stage: &arc_parser::StageSpec,
    cfg: &ShimConfig,
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<u64, ShimError> {
    if cfg.cancel.is_cancelled() {
        return Err(ShimError::Cancelled);
    }
    let temp_dir =
        TempDir::new().map_err(|e| ShimError::SubprocessFailed(format!("temp dir: {e}")))?;
    let packed_base = temp_dir.path().join("packed");
    let data_base = temp_dir.path().join("data");

    let prepared = build_command(
        stage,
        cfg.arc_ini.as_deref(),
        cfg.tools_dir.as_deref(),
        cfg.wine_bin.as_deref(),
        Some(&packed_base),
        Some(&data_base),
    )?;

    let packed_actual = prepared.packed_file_path.as_deref().unwrap_or(&packed_base);
    let data_actual = prepared.data_file_path.as_deref().unwrap_or(&data_base);

    {
        let mut packed_file = File::create(packed_actual)
            .map_err(|e| ShimError::SubprocessFailed(format!("create temp packed file: {e}")))?;
        copy_cancellable(input, &mut packed_file, &cfg.cancel, "packed temp")?;
        packed_file
            .flush()
            .map_err(|e| ShimError::SubprocessFailed(format!("flush temp packed file: {e}")))?;
    }

    if prepared.uses_wine {
        WinePrefixGuard::global()
            .ensure_prewarmed(
                &prepared.program,
                cfg.wine_prefix.as_deref(),
                Duration::from_secs(30),
            )
            .map_err(ShimError::MissingRuntime)?;
    }

    let mut child = spawn_child(
        &prepared,
        cfg.tools_dir.as_deref(),
        cfg.wine_prefix.as_deref(),
        false,
    )?;
    let child_pid = child.id();
    let wine_reg = if prepared.uses_wine {
        cfg.wine_prefix
            .as_ref()
            .map(|p| (prepared.program.clone(), p.clone()))
    } else {
        None
    };
    cfg.cancel.register_child(child_pid, wine_reg);

    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| ShimError::SubprocessFailed("missing child stderr".to_owned()))?;
    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let timed_out = Arc::new(Mutex::new(false));
    let stderr_ring = Arc::new(Mutex::new(Vec::<u8>::new()));

    let status = std::thread::scope(|scope| {
        let err_buf = Arc::clone(&stderr_ring);
        let err_handle = scope.spawn(move || drain_stderr_ring(child_stderr, &err_buf));
        let st = wait_with_watchdog(
            &mut child,
            &last_activity,
            cfg.timeout,
            &timed_out,
            &cfg.cancel,
        );
        let _ = err_handle.join();
        st
    });

    cfg.cancel.unregister_child(child_pid);
    if cfg.cancel.is_cancelled() {
        return Err(ShimError::Cancelled);
    }

    let stderr_text = read_stderr_string(&stderr_ring);
    check_exit_status(status, &timed_out, cfg.timeout, &stderr_text)?;

    let mut data_file = File::open(data_actual).map_err(|e| {
        ShimError::SubprocessFailed(format!(
            "open temp data file {}: {e} (stderr: {stderr_text})",
            data_actual.display()
        ))
    })?;
    let total = copy_cancellable(&mut data_file, output, &cfg.cancel, "data temp")?;
    output
        .flush()
        .map_err(|e| ShimError::SubprocessFailed(format!("flush output: {e}")))?;
    Ok(total)
}

fn copy_cancellable(
    src: &mut dyn Read,
    dst: &mut dyn Write,
    cancel: &CancellationToken,
    label: &str,
) -> Result<u64, ShimError> {
    let mut copy_buf = vec![0u8; PIPE_BUF_SIZE];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(ShimError::Cancelled);
        }
        let n = src
            .read(&mut copy_buf)
            .map_err(|e| ShimError::SubprocessFailed(format!("read {label}: {e}")))?;
        if n == 0 {
            break;
        }
        dst.write_all(&copy_buf[..n])
            .map_err(|e| ShimError::SubprocessFailed(format!("write {label}: {e}")))?;
        total = total.saturating_add(n as u64);
    }
    Ok(total)
}

fn pump_stdin(
    input: &mut dyn Read,
    mut child_stdin: std::process::ChildStdin,
    last_activity: &Mutex<Instant>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let mut buf = vec![0u8; PIPE_BUF_SIZE];
    loop {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let n = input.read(&mut buf).map_err(|e| format!("upstream read: {e}"))?;
        if n == 0 {
            break;
        }
        child_stdin
            .write_all(&buf[..n])
            .map_err(|e| format!("child stdin write: {e}"))?;
        *last_activity.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }
    let _ = child_stdin.flush();
    drop(child_stdin);
    Ok(())
}

fn pump_stdout(
    mut child_stdout: std::process::ChildStdout,
    output: &mut dyn Write,
    last_activity: &Mutex<Instant>,
    cancel: &CancellationToken,
) -> Result<u64, String> {
    let mut buf = vec![0u8; PIPE_BUF_SIZE];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let n = child_stdout
            .read(&mut buf)
            .map_err(|e| format!("child stdout read: {e}"))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| format!("downstream write: {e}"))?;
        total = total.saturating_add(n as u64);
        *last_activity.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }
    output.flush().map_err(|e| format!("downstream flush: {e}"))?;
    Ok(total)
}

fn drain_stderr_ring(mut child_stderr: ChildStderr, stderr_ring: &Mutex<Vec<u8>>) {
    let mut buf = [0u8; 8192];
    while let Ok(n) = child_stderr.read(&mut buf) {
        if n == 0 {
            break;
        }
        let mut g = stderr_ring.lock().unwrap_or_else(PoisonError::into_inner);
        let remaining = MAX_STDERR_BYTES.saturating_sub(g.len());
        if remaining > 0 {
            g.extend_from_slice(&buf[..n.min(remaining)]);
        }
    }
}

fn read_stderr_string(stderr_ring: &Mutex<Vec<u8>>) -> String {
    let g = stderr_ring.lock().unwrap_or_else(PoisonError::into_inner);
    String::from_utf8_lossy(&g).trim().to_owned()
}

fn check_exit_status(
    exit_status: std::io::Result<std::process::ExitStatus>,
    timed_out: &Mutex<bool>,
    timeout: Duration,
    stderr_text: &str,
) -> Result<(), ShimError> {
    if *timed_out.lock().unwrap_or_else(PoisonError::into_inner) {
        return Err(ShimError::Timeout {
            timeout,
            stderr: stderr_text.to_owned(),
        });
    }
    let status = exit_status.map_err(|e| ShimError::SubprocessFailed(format!("wait failed: {e}")))?;
    if !status.success() {
        return Err(ShimError::NonZeroExit {
            code: status.code(),
            stderr: stderr_text.to_owned(),
        });
    }
    Ok(())
}

fn spawn_child(
    prepared: &PreparedCommand,
    tools_dir: Option<&Path>,
    wine_prefix: Option<&Path>,
    pipe_stdio: bool,
) -> Result<Child, ShimError> {
    let mut cmd = Command::new(&prepared.program);
    cmd.args(&prepared.args);
    if let Some(dir) = tools_dir {
        cmd.current_dir(dir);
    }
    if prepared.uses_wine {
        for (key, val) in wine_env_vars(wine_prefix) {
            cmd.env(key, val);
        }
    }
    if pipe_stdio {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
    }
    cmd.stderr(Stdio::piped());
    sys_os::configure_new_process_group(&mut cmd);

    cmd.spawn().map_err(|e| {
        ShimError::SubprocessFailed(format!(
            "failed to spawn {}: {e}",
            prepared.program.display()
        ))
    })
}

fn wait_with_watchdog(
    child: &mut Child,
    last_activity: &Mutex<Instant>,
    timeout: Duration,
    timed_out: &Mutex<bool>,
    cancel: &CancellationToken,
) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if cancel.is_cancelled() {
            sys_os::terminate_process_group(child.id());
            let _ = child.kill();
            return child.wait();
        }
        let idle = {
            let g = last_activity.lock().unwrap_or_else(PoisonError::into_inner);
            g.elapsed()
        };
        if idle >= timeout {
            *timed_out.lock().unwrap_or_else(PoisonError::into_inner) = true;
            sys_os::terminate_process_group(child.id());
            let _ = child.kill();
            return child.wait();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Determines [`IoMode`] for a stage from `arc.ini` first, then built-in FitGirl templates.
#[must_use]
pub fn stage_io_mode(stage: &arc_parser::StageSpec, cfg: &ShimConfig) -> IoMode {
    if let Some(ext) = cfg
        .arc_ini
        .as_deref()
        .and_then(|ini| ini.get_external(&stage.name))
    {
        return ext.io_mode;
    }
    lookup_builtin_template(&stage.name).map_or(IoMode::Stdio, |t| t.io_mode)
}
