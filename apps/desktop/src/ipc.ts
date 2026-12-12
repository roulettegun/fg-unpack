/** Typed Tauri v2 IPC commands and streaming event payloads. */

export type BinCategory = "core" | "selective" | "optional";

export interface BinArchiveInfo {
  name: string;
  path: string;
  category: BinCategory;
  compressed_bytes: number;
  uncompressed_bytes: number;
  file_count: number;
  native_codecs: string[];
  shim_codecs: string[];
  decode_chains: string[];
}

export interface RepackInspection {
  repack_dir: string;
  archives: BinArchiveInfo[];
  has_setup_exe: boolean;
  has_bins_md5: boolean;
  resolved_arc_ini: string | null;
  total_compressed_bytes: number;
  total_uncompressed_bytes: number;
  dest_free_bytes: number | null;
}

export interface InstallCommands {
  innoextract: string;
  wine: string;
  combined: string;
}

export interface DoctorStatus {
  os: string;
  arch: string;
  total_ram_bytes: number;
  default_max_ram_bytes: number;
  perf_cores: number;
  default_shim_jobs: number;
  prealloc_supported: boolean;
  translator: string | null;
  wine_bin: string | null;
  wine_version: string | null;
  innoextract_bin: string | null;
  install_commands: InstallCommands;
  found_tools: string[];
  missing_tools: string[];
}

export interface ExtractRequest {
  repack_dir: string;
  out_dir: string;
  tools_dir: string | null;
  arc_ini: string | null;
  auto_bootstrap: boolean;
  selected_bins: string[];
  max_ram_gb: number;
  jobs: number;
  shim_jobs: number;
  verify: boolean;
}

export interface PipelineStageNode {
  name: string;
  kind: "native" | "shim";
}

export interface ProgressSnapshot {
  percent: number;
  bytes_done: number;
  bytes_total: number;
  files_done: number;
  files_total: number;
  mb_per_sec: number;
  live_ram_bytes: number;
  max_ram_bytes: number;
  eta_secs: number;
  active_archive: string;
  active_stage: string;
  stage_kind: "native" | "shim";
  active_stages: PipelineStageNode[];
  sleep_inhibited: boolean;
  archive_statuses: Record<string, string>;
}

export type VerifyStatus = "verified" | "skipped_optional" | "mismatch";

export interface VerifyEventEntry {
  phase: "pre" | "post";
  path: string;
  status: VerifyStatus;
  detail: string;
}

export interface LogEvent {
  timestamp_ms: number;
  level: "info" | "warn" | "error";
  message: string;
}

export interface DoneEvent {
  cancelled: boolean;
  files_extracted: number;
  bytes_written: number;
  elapsed_secs: number;
  pre_verified: number;
  pre_skipped_optional: number;
  inline_verified: number;
}

export interface ErrorEvent {
  message: string;
}
