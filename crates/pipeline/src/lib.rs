#![forbid(unsafe_code)]
//! Streaming DAG decompression pipeline with bounded ring buffers, RAM spill fallback, auto-bootstrap, and inline verification.

pub mod bootstrap;
pub mod dag;
pub mod ring;
pub mod session;
pub mod spill;
pub mod verify;
pub mod writer;

use std::io::{Read, Write};
use std::sync::Arc;

use arc_parser::MethodChain;
use codecs_native::StageError;
use codecs_shim::supervisor::CancellationToken;
use codecs_shim::ShimConfig;
use thiserror::Error;

pub use bootstrap::{auto_bootstrap_cached, bootstrap_setup_exe, collect_bootstrap_tools, BootstrapSummary};
pub use dag::{execute_dag_streaming, DEFAULT_RING_SLOTS};
pub use ring::{ring_pipe, RingMetrics, RingReader, RingWriter, RING_CHUNK_BYTES};
pub use session::{
    discover_bin_files, inspect_repack_dir, resolve_arc_ini_path, run_unpack_session,
    BinArchiveInfo, NullObserver, PipelineStageNode, ProgressSnapshot, RepackInspection,
    UnpackObserver, UnpackOptions, UnpackReport, VerifyEventEntry, VerifyStatus,
};
pub use spill::{MemoryBudget, SpillBuffer, SpillReader};
pub use verify::{
    encode_hex, parse_md5_manifest, parse_sfv_manifest, verify_input_bins, FileHashes,
    HashTeeWriter, ManifestCheckSummary, Md5Entry, PreVerifyReport, SfvEntry, VerificationLedger,
};
pub use writer::{run_with_async_demux, AsyncDemuxWriter, PreallocatedFileGuard, SolidBlockDemuxWriter};

/// Errors emitted by the streaming pipeline engine.
#[derive(Debug, Error)]
pub enum PipelineError {
    /// Underlying codec stage error.
    #[error("stage error: {0}")]
    Stage(#[from] StageError),
    /// Pipeline I/O failure.
    #[error("pipeline I/O error: {0}")]
    Io(String),
    /// Invalid execution plan or empty method chain.
    #[error("invalid execution plan: {0}")]
    InvalidPlan(String),
    /// Extraction cancelled cleanly.
    #[error("pipeline cancelled")]
    Cancelled,
    /// Internal thread panic or channel failure.
    #[error("internal pipeline error: {0}")]
    Internal(String),
}

/// Configuration for [`PipelineEngine`].
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Number of 256 KiB chunk slots per ring buffer edge.
    pub ring_slots: usize,
    /// Shared RAM budget (`--max-ram`) governing spill fallback.
    pub budget: Arc<MemoryBudget>,
    /// Shared ring-buffer telemetry.
    pub ring_metrics: Arc<RingMetrics>,
    /// Shim configuration for external Wine/Proton stages.
    pub shim: ShimConfig,
    /// Cooperative cancellation token.
    pub cancel: CancellationToken,
}

impl PipelineConfig {
    /// Creates a [`PipelineConfig`] with `max_ram_bytes` and `shim` config.
    #[must_use]
    pub fn new(max_ram_bytes: u64, shim: ShimConfig) -> Self {
        let cancel = shim.cancel.clone();
        Self {
            ring_slots: DEFAULT_RING_SLOTS,
            budget: MemoryBudget::new(max_ram_bytes, None),
            ring_metrics: RingMetrics::new(),
            shim,
            cancel,
        }
    }
}

/// Telemetry returned by [`PipelineEngine::decompress_solid_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineStats {
    /// Total uncompressed bytes written to sink.
    pub output_bytes: u64,
    /// Peak bytes held concurrently in ring-buffer channels.
    pub peak_ring_bytes: usize,
    /// Total spill-to-temp-file events triggered by `--max-ram`.
    pub spill_count: usize,
}

/// Streaming DAG decompression engine.
#[derive(Debug, Clone)]
pub struct PipelineEngine {
    config: PipelineConfig,
}

impl PipelineEngine {
    /// Creates a new [`PipelineEngine`].
    #[must_use]
    pub fn new(config: PipelineConfig) -> Self {
        Self { config }
    }

    /// Returns a reference to the shared [`MemoryBudget`].
    #[must_use]
    pub fn budget(&self) -> &Arc<MemoryBudget> {
        &self.config.budget
    }

    /// Returns a reference to the shared [`RingMetrics`].
    #[must_use]
    pub fn ring_metrics(&self) -> &Arc<RingMetrics> {
        &self.config.ring_metrics
    }

    /// Streams a compressed solid block through the reverse-order method-chain DAG into `sink`.
    pub fn decompress_solid_block(
        &self,
        method: &MethodChain,
        input: &mut (dyn Read + Send),
        sink: &mut (dyn Write + Send),
    ) -> Result<PipelineStats, PipelineError> {
        if self.config.cancel.is_cancelled() {
            return Err(PipelineError::Cancelled);
        }
        let output_bytes = execute_dag_streaming(
            method,
            input,
            sink,
            self.config.ring_slots,
            &self.config.budget,
            &self.config.ring_metrics,
            &self.config.shim,
        )?;
        if self.config.cancel.is_cancelled() {
            return Err(PipelineError::Cancelled);
        }
        Ok(PipelineStats {
            output_bytes,
            peak_ring_bytes: self.config.ring_metrics.peak_bytes(),
            spill_count: self.config.budget.spill_count(),
        })
    }
}
