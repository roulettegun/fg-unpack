#![forbid(unsafe_code)]
//! Reverse-order method-chain DAG streaming engine with SREP fallback and crash recovery.

use std::io::{Read, Write};
use std::sync::Arc;

use arc_parser::{MethodChain, StageSpec};
use codecs_native::{build_wrapped_native_stage, DecoderStage, StageError};
use codecs_shim::{ShimConfig, ShimDecoderStage};

use crate::ring::{ring_pipe, RingMetrics, RingReader, RingWriter};
use crate::spill::{MemoryBudget, SpillBuffer};
use crate::PipelineError;

/// Default number of 4 MiB chunk slots per ring-buffer edge (16 MiB bounded per edge).
pub const DEFAULT_RING_SLOTS: usize = 4;

/// Resolved stage executor inside the DAG.
enum ResolvedStage {
    Native(Box<dyn DecoderStage>),
    Shim(Box<ShimDecoderStage>),
}

impl ResolvedStage {
    fn decode(&mut self, input: &mut (dyn Read + Send), output: &mut (dyn Write + Send)) -> Result<u64, StageError> {
        match self {
            Self::Native(s) => s.decode(input, output),
            Self::Shim(s) => s.decode(input, output),
        }
    }
}

/// Builds reverse-ordered decompression stages for `method`.
fn resolve_stages(
    method: &MethodChain,
    srep_ram_budget: usize,
    shim_cfg: &ShimConfig,
) -> Vec<(StageSpec, ResolvedStage)> {
    method
        .decompression_stages()
        .map(|spec| {
            let wrapper_name = spec.wrapper.as_ref().map(|w| w.name.as_str());
            let stage = if let Some(native) = build_wrapped_native_stage(
                &spec.name,
                &spec.params,
                wrapper_name,
                srep_ram_budget,
            ) {
                ResolvedStage::Native(native)
            } else {
                ResolvedStage::Shim(Box::new(ShimDecoderStage::new(
                    spec.clone(),
                    shim_cfg.clone(),
                )))
            };
            (spec.clone(), stage)
        })
        .collect()
}

/// Executes a multi-stage decompression DAG over `source_bytes` and writes the final
/// decoded byte stream into `sink`.
///
/// Features:
/// - Connects consecutive stages via bounded lock-free [`RingWriter`]/[`RingReader`] pipes
///   (zero intermediate disk files).
/// - Enforces `--max-ram` via `budget`: when a stage returns
///   [`StageError::UnsupportedMode`] with `fallback_eligible == true` (e.g. `srep:m5f`),
///   or when a shim stage crashes on a block, replays cleanly from a [`SpillBuffer`].
pub fn execute_dag_streaming(
    method: &MethodChain,
    source_reader: &mut (dyn Read + Send),
    sink: &mut (dyn Write + Send),
    ring_slots: usize,
    budget: &Arc<MemoryBudget>,
    ring_metrics: &Arc<RingMetrics>,
    shim_cfg: &ShimConfig,
) -> Result<u64, PipelineError> {
    let srep_ram_budget = (budget.max_bytes() / 2).clamp(64 * 1024, 512 * 1024 * 1024) as usize;
    let stages = resolve_stages(method, srep_ram_budget, shim_cfg);

    let has_shim = stages.iter().any(|(_, st)| matches!(st, ResolvedStage::Shim(_)));
    let has_srep = stages.iter().any(|(sp, _)| sp.name == "srep");
    let has_srep_fallback = has_external_srep(shim_cfg);

    // Fast path: pure native chains (including native SREP when no external `srep` shim exists)
    // stream directly from `source_reader` -> ring channels -> `sink` with zero spill overhead.
    if !has_shim && (!has_srep || !has_srep_fallback) {
        return run_stage_chain(stages, source_reader, sink, ring_slots, ring_metrics);
    }

    // When shims or SREP are present, ingest compressed solid input into a RAM-capped
    // `SpillBuffer` (stays 100% in Unified Memory unless > `--max-ram`) so crash recovery
    // and SREP unsupported-mode shim fallback can replay cleanly without corrupting `sink`.
    let mut spill = SpillBuffer::new(Arc::clone(budget));
    spill
        .ingest_reader(source_reader)
        .map_err(|e| PipelineError::Io(format!("solid block ingest failed: {e}")))?;

    let mut last_err: Option<StageError> = None;
    let mut force_srep_shim = false;

    for attempt in 0..=shim_cfg.max_retries {
        if shim_cfg.cancel.is_cancelled() {
            return Err(PipelineError::Cancelled);
        }
        let replay_stages = build_replay_stages(method, srep_ram_budget, shim_cfg, force_srep_shim);
        let mut reader = spill
            .open_reader()
            .map_err(|e| PipelineError::Io(format!("open spill reader failed: {e}")))?;

        let outcome = run_replay_attempt(
            replay_stages,
            &mut reader,
            sink,
            ring_slots,
            budget,
            ring_metrics,
            has_shim && shim_cfg.max_retries > 0,
        );

        match outcome {
            Ok(written) => return Ok(written),
            Err(_) if shim_cfg.cancel.is_cancelled() => return Err(PipelineError::Cancelled),
            Err(PipelineError::Stage(StageError::UnsupportedMode {
                codec,
                fallback_eligible: true,
                ..
            })) if codec == "srep" && !force_srep_shim => {
                force_srep_shim = true;
            }
            Err(PipelineError::Stage(e)) => {
                let retryable = matches!(e, StageError::ShimFailure { .. });
                last_err = Some(e);
                if !retryable || attempt == shim_cfg.max_retries {
                    break;
                }
            }
            Err(other) => return Err(other),
        }
    }

    Err(PipelineError::Stage(last_err.unwrap_or_else(|| {
        StageError::ShimFailure {
            codec: "pipeline".to_owned(),
            detail: "pipeline retries exhausted".to_owned(),
        }
    })))
}

fn has_external_srep(cfg: &ShimConfig) -> bool {
    if cfg
        .arc_ini
        .as_deref()
        .is_some_and(|ini| ini.has_external("srep"))
    {
        return true;
    }
    cfg.tools_dir
        .as_deref()
        .is_some_and(|dir| ["srep.exe", "srep"].iter().any(|f| dir.join(f).is_file()))
}

fn build_replay_stages(
    method: &MethodChain,
    srep_ram_budget: usize,
    shim_cfg: &ShimConfig,
    force_srep_shim: bool,
) -> Vec<(StageSpec, ResolvedStage)> {
    if !force_srep_shim {
        return resolve_stages(method, srep_ram_budget, shim_cfg);
    }
    method
        .decompression_stages()
        .map(|spec| {
            let wrapper_name = spec.wrapper.as_ref().map(|w| w.name.as_str());
            let st = if spec.name == "srep" {
                ResolvedStage::Shim(Box::new(ShimDecoderStage::new(
                    spec.clone(),
                    shim_cfg.clone(),
                )))
            } else if let Some(nat) = build_wrapped_native_stage(
                &spec.name,
                &spec.params,
                wrapper_name,
                srep_ram_budget,
            ) {
                ResolvedStage::Native(nat)
            } else {
                ResolvedStage::Shim(Box::new(ShimDecoderStage::new(
                    spec.clone(),
                    shim_cfg.clone(),
                )))
            };
            (spec.clone(), st)
        })
        .collect()
}

fn run_replay_attempt(
    mut replay_stages: Vec<(StageSpec, ResolvedStage)>,
    reader: &mut (dyn Read + Send),
    sink: &mut (dyn Write + Send),
    ring_slots: usize,
    budget: &Arc<MemoryBudget>,
    ring_metrics: &Arc<RingMetrics>,
    stage_output: bool,
) -> Result<u64, PipelineError> {
    if replay_stages.len() == 1 {
        let (_, mut single) = replay_stages.remove(0);
        return single.decode(reader, sink).map_err(PipelineError::Stage);
    }
    if stage_output {
        let mut staged_out = SpillBuffer::new(Arc::clone(budget));
        let written = run_stage_chain(
            replay_stages,
            reader,
            &mut staged_out,
            ring_slots,
            ring_metrics,
        )?;
        let mut out_reader = staged_out
            .open_reader()
            .map_err(|e| PipelineError::Io(format!("reopen staged output: {e}")))?;
        std::io::copy(&mut out_reader, sink)
            .map_err(|e| PipelineError::Io(format!("flush to sink: {e}")))?;
        sink.flush()
            .map_err(|e| PipelineError::Io(format!("sink flush: {e}")))?;
        Ok(written)
    } else {
        run_stage_chain(replay_stages, reader, sink, ring_slots, ring_metrics)
    }
}

fn run_stage_chain(
    mut stages: Vec<(StageSpec, ResolvedStage)>,
    source_reader: &mut (dyn Read + Send),
    sink: &mut (dyn Write + Send),
    ring_slots: usize,
    ring_metrics: &Arc<RingMetrics>,
) -> Result<u64, PipelineError> {
    if stages.is_empty() {
        return Err(PipelineError::InvalidPlan("empty stage chain".to_owned()));
    }
    if stages.len() == 1 {
        let (_, mut st) = stages.remove(0);
        return st.decode(source_reader, sink).map_err(PipelineError::Stage);
    }

    let n = stages.len();
    let mut writers: Vec<Option<RingWriter>> = Vec::with_capacity(n - 1);
    let mut readers: Vec<Option<RingReader>> = Vec::with_capacity(n - 1);
    for _ in 0..(n - 1) {
        let (w, r) = ring_pipe(ring_slots, Arc::clone(ring_metrics));
        writers.push(Some(w));
        readers.push(Some(r));
    }

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n - 1);

        // Spawn stages `0 .. n-1` (first stage reads `source_reader`; intermediate stages
        // read from `readers[i-1]` and write to `writers[i]`).
        let mut iter = stages.into_iter().enumerate();
        let (_, (_, mut first_stage)) = iter.next().expect("non-empty stages");
        let mut first_writer = writers[0].take().expect("writer 0");
        handles.push(scope.spawn(move || -> Result<u64, StageError> {
            let res = first_stage.decode(source_reader, &mut first_writer);
            drop(first_writer);
            res
        }));

        // Collect remaining stages; spawn `1 .. n-1`, run last stage `n-1` on caller thread.
        let rest: Vec<(usize, (StageSpec, ResolvedStage))> = iter.collect();
        let last_idx = rest.len() - 1;
        for (pos, (stage_idx, (_, mut stage))) in rest.into_iter().enumerate() {
            let mut stage_reader = readers[stage_idx - 1].take().expect("stage reader");
            if pos < last_idx {
                let mut stage_writer = writers[stage_idx].take().expect("stage writer");
                handles.push(scope.spawn(move || -> Result<u64, StageError> {
                    let res = stage.decode(&mut stage_reader, &mut stage_writer);
                    drop(stage_writer);
                    res
                }));
            } else {
                // Final stage writes directly into `sink`.
                let final_res = stage.decode(&mut stage_reader, sink);
                drop(stage_reader);
                let mut stage_err: Option<StageError> = final_res.cloned_err();
                for h in handles {
                    match h.join() {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            // Prefer UnsupportedMode or ShimFailure root error over BrokenPipe.
                            if stage_err.is_none()
                                || matches!(
                                    e,
                                    StageError::UnsupportedMode { .. }
                                        | StageError::ShimFailure { .. }
                                )
                            {
                                stage_err = Some(e);
                            }
                        }
                        Err(_) => {
                            return Err(PipelineError::Internal(
                                "pipeline stage worker panicked".to_owned(),
                            ));
                        }
                    }
                }
                return match (final_res, stage_err) {
                    (Ok(written), None) => Ok(written),
                    (Err(e), None) | (_, Some(e)) => Err(PipelineError::Stage(e)),
                };
            }
        }
        unreachable!("last stage always executes above")
    })
}

trait CloneErrExt {
    fn cloned_err(&self) -> Option<StageError>;
}

impl CloneErrExt for Result<u64, StageError> {
    fn cloned_err(&self) -> Option<StageError> {
        match self {
            Ok(_) => None,
            Err(StageError::UnsupportedMode {
                codec,
                detail,
                fallback_eligible,
            }) => Some(StageError::UnsupportedMode {
                codec: codec.clone(),
                detail: detail.clone(),
                fallback_eligible: *fallback_eligible,
            }),
            Err(StageError::ShimFailure { codec, detail }) => Some(StageError::ShimFailure {
                codec: codec.clone(),
                detail: detail.clone(),
            }),
            Err(StageError::CorruptStream { codec, detail }) => Some(StageError::CorruptStream {
                codec: codec.clone(),
                detail: detail.clone(),
            }),
            Err(StageError::LimitExceeded { codec, detail }) => Some(StageError::LimitExceeded {
                codec: codec.clone(),
                detail: detail.clone(),
            }),
            Err(StageError::Io { codec, source }) => Some(StageError::Io {
                codec: codec.clone(),
                source: std::io::Error::new(source.kind(), source.to_string()),
            }),
        }
    }
}
