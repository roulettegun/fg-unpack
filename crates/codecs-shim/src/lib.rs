#![forbid(unsafe_code)]
//! Wine + Rosetta 2 / Proton subprocess shim supervisor for closed-source Windows x64 codecs.

pub mod command;
pub mod detect;
pub mod supervisor;

use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_parser::{ArcIni, IoMode, StageSpec};
use codecs_native::{DecoderStage, StageError};
use thiserror::Error;

use crate::command::build_command;
use crate::supervisor::{
    run_stdio_attempt, run_tempfile_attempt, stage_io_mode, CancellationToken, ShimSemaphore,
};

/// Errors specific to Wine/Proton shim resolution and child supervision.
#[derive(Debug, Error)]
pub enum ShimError {
    /// Required external `.exe`/`.dll` tool missing from `--tools-dir`.
    #[error("missing external tool: {0}")]
    MissingTool(String),
    /// Required Wine or translation runtime missing or failed to initialize.
    #[error("missing runtime: {0}")]
    MissingRuntime(String),
    /// Rejected command-line option, unsafe path, or malformed `arc.ini` command template.
    #[error("invalid shim command: {0}")]
    InvalidCommand(String),
    /// Child process exceeded inactivity/wall-clock timeout.
    #[error("shim timed out after {timeout:?}; stderr: {stderr}")]
    Timeout {
        /// Configured timeout duration.
        timeout: Duration,
        /// Captured tail of stderr.
        stderr: String,
    },
    /// Child exited with non-zero status or signal.
    #[error("shim exited with {code:?}; stderr: {stderr}")]
    NonZeroExit {
        /// OS exit code (`None` if terminated by signal).
        code: Option<i32>,
        /// Captured stderr output.
        stderr: String,
    },
    /// Operation cancelled by user or OS signal.
    #[error("shim execution cancelled")]
    Cancelled,
    /// Generic subprocess spawn/pipe failure.
    #[error("shim subprocess error: {0}")]
    SubprocessFailed(String),
}

impl From<ShimError> for StageError {
    fn from(err: ShimError) -> Self {
        Self::ShimFailure {
            codec: "shim".to_owned(),
            detail: err.to_string(),
        }
    }
}

/// Configuration shared across [`ShimDecoderStage`] instances.
#[derive(Debug, Clone)]
pub struct ShimConfig {
    /// Directory containing proprietary tools (`cls-lolz_x64.exe`, `xtool.exe`, etc.).
    pub tools_dir: Option<PathBuf>,
    /// Optional parsed `arc.ini` command mappings.
    pub arc_ini: Option<Arc<ArcIni>>,
    /// Path to Wine binary (auto-detected if `None`).
    pub wine_bin: Option<PathBuf>,
    /// Isolated `WINEPREFIX` directory (defaults to `sys_os::isolated_wine_prefix()`).
    pub wine_prefix: Option<PathBuf>,
    /// Inactivity/execution timeout per shim invocation.
    pub timeout: Duration,
    /// Maximum automatic restart attempts on child crash/timeout when input is replayable.
    pub max_retries: usize,
    /// Shared semaphore enforcing `--shim-jobs` concurrency cap.
    pub semaphore: Arc<ShimSemaphore>,
    /// Shared cancellation token for instant child process-group teardown.
    pub cancel: CancellationToken,
}

impl Default for ShimConfig {
    fn default() -> Self {
        Self {
            tools_dir: None,
            arc_ini: None,
            wine_bin: detect::find_wine_binary(),
            wine_prefix: Some(sys_os::isolated_wine_prefix()),
            timeout: Duration::from_secs(300),
            max_retries: 2,
            semaphore: ShimSemaphore::new(1),
            cancel: CancellationToken::new(),
        }
    }
}

/// [`DecoderStage`] implementation that delegates decoding to an external tool or Wine worker.
#[derive(Debug, Clone)]
pub struct ShimDecoderStage {
    stage: StageSpec,
    config: ShimConfig,
}

impl ShimDecoderStage {
    /// Creates a new [`ShimDecoderStage`] for `stage`.
    #[must_use]
    pub fn new(stage: StageSpec, config: ShimConfig) -> Self {
        Self { stage, config }
    }

    /// Executes a replayable buffered slice with full crash recovery (`max_retries`).
    pub fn decode_buffered_with_retry(
        &self,
        input_bytes: &[u8],
        output: &mut dyn Write,
    ) -> Result<u64, StageError> {
        if self.config.cancel.is_cancelled() {
            return Err(StageError::ShimFailure {
                codec: self.stage.name.clone(),
                detail: ShimError::Cancelled.to_string(),
            });
        }
        let _permit = self.config.semaphore.acquire();
        let io_mode = stage_io_mode(&self.stage, &self.config);
        let mut last_err: Option<ShimError> = None;

        for attempt in 0..=self.config.max_retries {
            if self.config.cancel.is_cancelled() {
                last_err = Some(ShimError::Cancelled);
                break;
            }
            let mut staged_out = Vec::new();
            let res = match io_mode {
                IoMode::Stdio => {
                    let prepared = build_command(
                        &self.stage,
                        self.config.arc_ini.as_deref(),
                        self.config.tools_dir.as_deref(),
                        self.config.wine_bin.as_deref(),
                        None,
                        None,
                    )?;
                    run_stdio_attempt(
                        &prepared,
                        self.config.tools_dir.as_deref(),
                        self.config.wine_prefix.as_deref(),
                        self.config.timeout,
                        &self.config.cancel,
                        &mut Cursor::new(input_bytes),
                        &mut staged_out,
                    )
                }
                IoMode::TempFiles => run_tempfile_attempt(
                    &self.stage,
                    &self.config,
                    &mut Cursor::new(input_bytes),
                    &mut staged_out,
                ),
            };

            match res {
                Ok(n) => {
                    output
                        .write_all(&staged_out)
                        .map_err(|source| StageError::Io {
                            codec: self.stage.name.clone(),
                            source,
                        })?;
                    output.flush().map_err(|source| StageError::Io {
                        codec: self.stage.name.clone(),
                        source,
                    })?;
                    return Ok(n);
                }
                Err(ShimError::Cancelled) => {
                    last_err = Some(ShimError::Cancelled);
                    break;
                }
                Err(err) => {
                    let retryable = matches!(
                        err,
                        ShimError::Timeout { .. }
                            | ShimError::NonZeroExit { .. }
                            | ShimError::SubprocessFailed(_)
                    );
                    last_err = Some(err);
                    if !retryable || attempt == self.config.max_retries {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                }
            }
        }

        Err(StageError::ShimFailure {
            codec: self.stage.name.clone(),
            detail: last_err.map_or_else(|| "unknown shim failure".to_owned(), |e| e.to_string()),
        })
    }
}

impl DecoderStage for ShimDecoderStage {
    fn name(&self) -> &str {
        &self.stage.name
    }

    fn decode(
        &mut self,
        input: &mut (dyn Read + Send),
        output: &mut (dyn Write + Send),
    ) -> Result<u64, StageError> {
        if self.config.cancel.is_cancelled() {
            return Err(StageError::ShimFailure {
                codec: self.stage.name.clone(),
                detail: ShimError::Cancelled.to_string(),
            });
        }
        let _permit = self.config.semaphore.acquire();
        let io_mode = stage_io_mode(&self.stage, &self.config);
        let res = match io_mode {
            IoMode::Stdio => {
                let prepared = build_command(
                    &self.stage,
                    self.config.arc_ini.as_deref(),
                    self.config.tools_dir.as_deref(),
                    self.config.wine_bin.as_deref(),
                    None,
                    None,
                )
                .map_err(|e| StageError::ShimFailure {
                    codec: self.stage.name.clone(),
                    detail: e.to_string(),
                })?;
                run_stdio_attempt(
                    &prepared,
                    self.config.tools_dir.as_deref(),
                    self.config.wine_prefix.as_deref(),
                    self.config.timeout,
                    &self.config.cancel,
                    input,
                    output,
                )
            }
            IoMode::TempFiles => run_tempfile_attempt(&self.stage, &self.config, input, output),
        };

        res.map_err(|e| StageError::ShimFailure {
            codec: self.stage.name.clone(),
            detail: e.to_string(),
        })
    }
}
