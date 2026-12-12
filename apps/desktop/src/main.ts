import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open } from "@tauri-apps/plugin-dialog";
import { ICONS } from "./icons";
import type {
  DoctorStatus,
  DoneEvent,
  ErrorEvent,
  LogEvent,
  ProgressSnapshot,
  RepackInspection,
  VerifyEventEntry,
} from "./ipc";
import { loadPrefs, pushRecentRepack, savePrefs } from "./storage";
import {
  renderPipelineVisualizer,
  renderTelemetrySparkline,
  type TelemetrySample,
} from "./telemetry";
import "./styles.css";

type ScreenPhase = "ready" | "extracting" | "done";
type LogFilter = "all" | "warn" | "error";

const MAX_TELEMETRY_SAMPLES = 60;

interface AppState {
  phase: ScreenPhase;
  repackDir: string;
  outDir: string;
  toolsDir: string;
  autoBootstrap: boolean;
  verify: boolean;
  inspection: RepackInspection | null;
  selectedBins: Set<string>;
  optionalOpen: boolean;
  doctor: DoctorStatus | null;
  maxRamGb: number;
  jobs: number;
  shimJobs: number;
  prefsLoadedRam: boolean;
  prefsLoadedJobs: boolean;
  prefsLoadedShimJobs: boolean;
  recentRepacks: string[];
  settingsOpen: boolean;
  detailsOpen: boolean;
  verifyExpanded: boolean;
  progress: ProgressSnapshot | null;
  telemetry: TelemetrySample[];
  verifyEntries: VerifyEventEntry[];
  logs: LogEvent[];
  logFilter: LogFilter;
  autoScrollLogs: boolean;
  copiedLogs: boolean;
  copiedInstallCmd: boolean;
  dragOver: boolean;
  lastError: string | null;
  lastDone: DoneEvent | null;
}

const initialPrefs = loadPrefs();
const isMacPlatform = navigator.platform.toLowerCase().includes("mac");
if (!isMacPlatform) {
  document.body.classList.add("platform-linux");
}
const modKeyLabel = isMacPlatform ? "Cmd" : "Ctrl";

const state: AppState = {
  phase: "ready",
  repackDir: "",
  outDir: initialPrefs.lastOutDir,
  toolsDir: initialPrefs.toolsDir,
  autoBootstrap: initialPrefs.autoBootstrap,
  verify: initialPrefs.verify,
  inspection: null,
  selectedBins: new Set(),
  optionalOpen: false,
  doctor: null,
  maxRamGb: initialPrefs.maxRamGb ?? 3.6,
  jobs: initialPrefs.jobs ?? 4,
  shimJobs: initialPrefs.shimJobs ?? 1,
  prefsLoadedRam: initialPrefs.maxRamGb !== null,
  prefsLoadedJobs: initialPrefs.jobs !== null,
  prefsLoadedShimJobs: initialPrefs.shimJobs !== null,
  recentRepacks: initialPrefs.recentRepacks,
  settingsOpen: false,
  detailsOpen: false,
  verifyExpanded: false,
  progress: null,
  telemetry: [],
  verifyEntries: [],
  logs: [],
  logFilter: "all",
  autoScrollLogs: true,
  copiedLogs: false,
  copiedInstallCmd: false,
  dragOver: false,
  lastError: null,
  lastDone: null,
};

function syncPrefs(): void {
  savePrefs({
    maxRamGb: state.maxRamGb,
    jobs: state.jobs,
    shimJobs: state.shimJobs,
    toolsDir: state.toolsDir,
    lastOutDir: state.outDir,
    autoBootstrap: state.autoBootstrap,
    verify: state.verify,
    recentRepacks: state.recentRepacks,
  });
}

function fmtBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const mib = bytes / (1024 * 1024);
  if (mib < 1024) return `${mib.toFixed(1)} MiB`;
  return `${(mib / 1024).toFixed(2)} GiB`;
}

function escapeHtml(raw: string): string {
  return raw
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function baseName(path: string): string {
  const parts = path.replaceAll("\\", "/").split("/").filter(Boolean);
  return parts.at(-1) ?? path;
}

function buildStatusText(): string {
  if (state.phase === "extracting") {
    const pct = state.progress ? `${state.progress.percent.toFixed(1)}%` : "0.0%";
    const speed = state.progress ? ` · ${state.progress.mb_per_sec.toFixed(1)} MB/s` : "";
    return `Extracting ${pct}${speed}`;
  }
  if (state.doctor) {
    return `${state.doctor.os}/${state.doctor.arch} · ${fmtBytes(state.doctor.total_ram_bytes)} RAM · max-ram ${state.maxRamGb} GiB`;
  }
  return "Ready";
}

function updateStatusStripDom(): void {
  const textEl = document.getElementById("status-strip-text");
  if (textEl) textEl.textContent = buildStatusText();

  const sleepSlot = document.getElementById("sleep-pill-slot");
  if (sleepSlot) {
    const active = Boolean(state.phase === "extracting" && state.progress?.sleep_inhibited);
    sleepSlot.innerHTML = active
      ? `<span class="sleep-pill">${ICONS.shield} Sleep Prevented</span>`
      : "";
  }
}

async function refreshDoctor(): Promise<void> {
  try {
    const doc = await invoke<DoctorStatus>("run_doctor", {
      toolsDir: state.toolsDir.trim() || null,
    });
    const firstLoad = state.doctor === null;
    state.doctor = doc;
    if (doc.os === "linux") {
      document.body.classList.add("platform-linux");
    } else if (doc.os === "macos") {
      document.body.classList.remove("platform-linux");
    }
    if (firstLoad) {
      if (!state.prefsLoadedRam) {
        state.maxRamGb = Number((doc.default_max_ram_bytes / 1024 ** 3).toFixed(2));
      }
      if (!state.prefsLoadedJobs) {
        state.jobs = doc.perf_cores;
      }
      if (!state.prefsLoadedShimJobs) {
        state.shimJobs = doc.default_shim_jobs;
      }
    }
  } catch (err) {
    state.lastError = String(err);
  }
  render();
}

async function loadRepack(dir: string): Promise<void> {
  if (state.phase === "extracting") return;
  state.repackDir = dir;
  if (!state.outDir) {
    state.outDir = `${dir}/Extracted`;
  }
  state.lastError = null;
  state.lastDone = null;
  state.phase = "ready";
  try {
    const info = await invoke<RepackInspection>("inspect_repack", {
      repackDir: dir,
      toolsDir: state.toolsDir.trim() || null,
      outDir: state.outDir.trim() || null,
    });
    state.inspection = info;
    state.selectedBins = new Set(info.archives.map((a) => a.name));
    state.optionalOpen = false;
    state.recentRepacks = pushRecentRepack(state.recentRepacks, info.repack_dir);
    syncPrefs();
  } catch (err) {
    state.inspection = null;
    state.lastError = String(err);
  }
  render();
}

function canStartExtraction(): boolean {
  return Boolean(
    state.phase === "ready" &&
      state.inspection &&
      state.selectedBins.size > 0 &&
      state.outDir.trim().length > 0
  );
}

async function startExtract(): Promise<void> {
  if (!canStartExtraction()) return;
  state.phase = "extracting";
  state.lastError = null;
  state.lastDone = null;
  state.verifyEntries = [];
  state.logs = [];
  state.telemetry = [];
  state.progress = null;
  state.detailsOpen = false;
  state.verifyExpanded = false;
  syncPrefs();
  render();

  try {
    await invoke("start_extraction", {
      request: {
        repack_dir: state.repackDir,
        out_dir: state.outDir,
        tools_dir: state.toolsDir.trim() || null,
        arc_ini: null,
        auto_bootstrap: state.autoBootstrap,
        selected_bins: Array.from(state.selectedBins),
        max_ram_gb: state.maxRamGb,
        jobs: state.jobs,
        shim_jobs: state.shimJobs,
        verify: state.verify,
      },
    });
  } catch (err) {
    state.phase = "done";
    state.lastError = String(err);
    render();
  }
}

async function cancelExtract(): Promise<void> {
  try {
    await invoke<boolean>("cancel_extraction");
  } catch (err) {
    state.lastError = String(err);
    render();
  }
}

async function openOutputFolder(): Promise<void> {
  if (!state.outDir.trim()) return;
  try {
    await invoke("open_in_file_manager", { path: state.outDir.trim() });
  } catch (err) {
    state.lastError = String(err);
    render();
  }
}

async function notifyIfUnfocused(title: string, body: string): Promise<void> {
  let focused = document.hasFocus();
  try {
    focused = await getCurrentWindow().isFocused();
  } catch {
    // Outside Tauri window.
  }
  if (!focused) {
    await invoke("send_native_notification", { title, body }).catch(() => undefined);
  }
}

async function pickFolder(title: string): Promise<string | null> {
  const res = await open({ directory: true, multiple: false, title });
  return typeof res === "string" ? res : null;
}

function renderFilteredLogs(): string {
  const filtered = state.logs.filter((l) => {
    if (state.logFilter === "warn") return l.level === "warn" || l.level === "error";
    if (state.logFilter === "error") return l.level === "error";
    return true;
  });
  if (filtered.length === 0) {
    return `<span class="muted">No matching log lines yet.</span>`;
  }
  return filtered
    .map((l) => {
      const cls =
        l.level === "error"
          ? "log-line-error"
          : l.level === "warn"
            ? "log-line-warn"
            : "";
      return `<div class="${cls}">[${escapeHtml(l.level)}] ${escapeHtml(l.message)}</div>`;
    })
    .join("");
}

function renderReadyScreen(): string {
  const insp = state.inspection;

  if (!insp) {
    return `
      <div class="stage-center">
        ${state.lastError ? `<div class="err-banner">${escapeHtml(state.lastError)}</div>` : ""}
        <div id="dropzone" class="dropzone ${state.dragOver ? "drag-over" : ""}">
          <div class="dropzone-icon">${ICONS.dropTarget}</div>
          <div class="dropzone-title">Drop FitGirl Repack Folder</div>
          <div class="dropzone-sub">Click or drag anywhere on the window (${modKeyLabel}+O)</div>
        </div>
        ${
          state.recentRepacks.length > 0
            ? `<div class="recent-list">
                ${state.recentRepacks
                  .map(
                    (p) => `
                    <span class="recent-chip" title="${escapeHtml(p)}">
                      <button class="recent-open-btn" data-recent="${escapeHtml(p)}">${ICONS.clock} ${escapeHtml(baseName(p))}</button>
                      <button class="recent-remove-btn" data-remove-recent="${escapeHtml(p)}" aria-label="Remove">${ICONS.xMark}</button>
                    </span>`
                  )
                  .join("")}
              </div>`
            : ""
        }
      </div>
    `;
  }

  const selectedArchives = insp.archives.filter((a) => state.selectedBins.has(a.name));
  const optionalArchives = insp.archives.filter((a) => a.category !== "core");
  const selectedComp = selectedArchives.reduce((s, a) => s + a.compressed_bytes, 0);
  const selectedUncomp = selectedArchives.reduce((s, a) => s + a.uncompressed_bytes, 0);
  const insufficientSpace =
    insp.dest_free_bytes != null && selectedUncomp > insp.dest_free_bytes;

  const missingPrereqs: string[] = [];
  if (state.doctor && !state.doctor.innoextract_bin && insp.has_setup_exe) {
    missingPrereqs.push("innoextract");
  }
  if (
    state.doctor &&
    !state.doctor.wine_bin &&
    selectedArchives.some((a) => a.shim_codecs.length > 0)
  ) {
    missingPrereqs.push("Wine");
  }

  const freeText =
    insp.dest_free_bytes != null ? ` · ${fmtBytes(insp.dest_free_bytes)} free` : "";

  return `
    <div class="stage-center">
      ${state.lastError ? `<div class="err-banner">${escapeHtml(state.lastError)}</div>` : ""}
      ${
        missingPrereqs.length > 0
          ? `<div class="warn-banner row-between">
              <span>Missing runtime dependency: ${escapeHtml(missingPrereqs.join(", "))}</span>
              <button id="open-settings-hint-btn" class="btn btn-sm">Setup</button>
            </div>`
          : ""
      }
      ${
        insufficientSpace && insp.dest_free_bytes != null
          ? `<div class="warn-banner">Insufficient disk space: needs ${fmtBytes(selectedUncomp)}, only ${fmtBytes(insp.dest_free_bytes)} free.</div>`
          : ""
      }

      <div class="card">
        <div class="card-head">
          <div>
            <div class="card-title" title="${escapeHtml(insp.repack_dir)}">${escapeHtml(baseName(insp.repack_dir))}</div>
            <div class="card-sub">${selectedArchives.length} of ${insp.archives.length} archives · ${fmtBytes(selectedComp)} packed -> ${fmtBytes(selectedUncomp)} output${escapeHtml(freeText)}</div>
          </div>
          <button id="change-repack-btn" class="btn btn-sm">Change</button>
        </div>

        <div class="section-sep"></div>

        <div class="field-label">Destination</div>
        <div class="dest-row">
          <input id="out-dir-input" class="dest-input" type="text" value="${escapeHtml(state.outDir)}" placeholder="/path/to/output" />
          <button id="browse-out-btn" class="btn btn-sm">Change</button>
        </div>

        ${
          optionalArchives.length > 0
            ? `<div style="margin-top: 12px;">
                <button id="toggle-optional-btn" class="disclosure-btn">
                  ${state.optionalOpen ? ICONS.chevronDown : ICONS.chevronRight}
                  <span>Optional Files (${optionalArchives.filter((a) => state.selectedBins.has(a.name)).length}/${optionalArchives.length})</span>
                </button>
                ${
                  state.optionalOpen
                    ? `<div class="disclosure-box">
                        ${optionalArchives
                          .map((a) => {
                            const checked = state.selectedBins.has(a.name) ? "checked" : "";
                            return `
                              <label class="optional-row" style="cursor: pointer;">
                                <span class="row" style="gap: 8px;">
                                  <input class="bin-toggle" data-name="${escapeHtml(a.name)}" type="checkbox" ${checked} />
                                  <span>${escapeHtml(a.name)}</span>
                                </span>
                                <span class="muted">${fmtBytes(a.uncompressed_bytes)}</span>
                              </label>
                            `;
                          })
                          .join("")}
                      </div>`
                    : ""
                }
              </div>`
            : ""
        }

        <div class="section-sep"></div>

        <div class="row-between">
          <label class="row" style="font-size: 12px; gap: 7px; cursor: pointer;">
            <input id="chk-verify" type="checkbox" ${state.verify ? "checked" : ""} />
            <span class="muted">Verify checksums</span>
          </label>
          <button id="start-btn" class="btn btn-primary" ${canStartExtraction() ? "" : "disabled"}>
            Extract
          </button>
        </div>
      </div>
    </div>
  `;
}

function renderExtractingScreen(): string {
  const p = state.progress;
  const pct = p ? p.percent.toFixed(1) : "0.0";
  const mbs = p ? `${p.mb_per_sec.toFixed(1)} MB/s` : "0.0 MB/s";
  const eta = p && p.eta_secs > 0 ? `${p.eta_secs}s` : "--";
  const ram = p ? `${fmtBytes(p.live_ram_bytes)} / ${fmtBytes(p.max_ram_bytes)}` : "0 B";
  const maxRamBytes =
    p?.max_ram_bytes ?? Math.round(state.maxRamGb * 1024 * 1024 * 1024);
  const fsLabel = state.doctor?.prealloc_supported
    ? state.doctor.os === "macos"
      ? "APFS"
      : "Extent"
    : "Disk";
  const statuses = p ? Object.entries(p.archive_statuses) : [];

  const activeLine = p
    ? `${p.active_archive || "initializing"} · ${p.active_stage}`
    : "Preparing pipeline...";

  return `
    <div class="stage-center">
      <div class="card">
        <div class="row-between">
          <div>
            <div class="hero-percent">${pct}%</div>
            <div class="card-sub">${p ? `${p.files_done} / ${p.files_total} files` : "Starting"}</div>
          </div>
          <button id="cancel-btn" class="btn btn-danger">Cancel</button>
        </div>

        <div class="progress-track">
          <div class="progress-fill" style="width: ${pct}%;"></div>
        </div>

        <div class="stat-pills">
          <div class="stat-pill">
            <div class="stat-pill-label">Speed</div>
            <div class="stat-pill-val">${mbs}</div>
          </div>
          <div class="stat-pill">
            <div class="stat-pill-label">ETA</div>
            <div class="stat-pill-val">${eta}</div>
          </div>
          <div class="stat-pill">
            <div class="stat-pill-label">RAM</div>
            <div class="stat-pill-val">${ram}</div>
          </div>
        </div>

        ${renderTelemetrySparkline(state.telemetry, maxRamBytes)}

        <div class="stage-line">
          <span style="overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">${escapeHtml(activeLine)}</span>
          ${
            p
              ? `<span class="badge ${p.stage_kind === "shim" ? "badge-shim" : "badge-native"}">${p.stage_kind}</span>`
              : ""
          }
        </div>

        <div class="section-sep"></div>

        <button id="toggle-details-btn" class="disclosure-btn">
          ${state.detailsOpen ? ICONS.chevronDown : ICONS.chevronRight}
          <span>Details &amp; Logs (${state.logs.length})</span>
        </button>

        ${
          state.detailsOpen
            ? `<div class="disclosure-box">
                ${renderPipelineVisualizer(
                  p?.active_archive ?? "",
                  p?.active_stages ?? [],
                  fsLabel,
                  true
                )}
                ${
                  statuses.length > 0
                    ? `<div style="margin-top: 8px; border-top: 1px solid var(--border); padding-top: 6px;">
                        ${statuses
                          .map(
                            ([name, st]) =>
                              `<div class="verify-row"><span>${escapeHtml(name)}</span><span class="badge badge-muted">${escapeHtml(st)}</span></div>`
                          )
                          .join("")}
                      </div>`
                    : ""
                }
                <div class="log-toolbar">
                  <div class="filter-pill-group">
                    <button class="filter-pill ${state.logFilter === "all" ? "active" : ""}" data-log-filter="all">ALL</button>
                    <button class="filter-pill ${state.logFilter === "warn" ? "active" : ""}" data-log-filter="warn">WARN</button>
                    <button class="filter-pill ${state.logFilter === "error" ? "active" : ""}" data-log-filter="error">ERROR</button>
                  </div>
                  <div class="row" style="gap: 8px;">
                    <label class="row" style="font-size: 11px; gap: 4px; cursor: pointer;">
                      <input id="chk-autoscroll" type="checkbox" ${state.autoScrollLogs ? "checked" : ""} />
                      Auto-scroll
                    </label>
                    <button id="copy-logs-btn" class="btn btn-sm">${ICONS.copy} ${state.copiedLogs ? "Copied" : "Copy"}</button>
                  </div>
                </div>
                <div id="log-box" class="log-box">${renderFilteredLogs()}</div>
              </div>`
            : ""
        }
      </div>
    </div>
  `;
}

function renderDoneScreen(): string {
  const d = state.lastDone;
  const err = state.lastError;
  const mismatches = state.verifyEntries.filter((e) => e.status === "mismatch");
  const verified = state.verifyEntries.filter((e) => e.status === "verified");
  const skipped = state.verifyEntries.filter((e) => e.status === "skipped_optional");

  let headingIcon: string = ICONS.checkCircle;
  let headingColor = "var(--native)";
  let headingText = "Extraction Complete";
  let subText = "";

  if (err) {
    headingIcon = ICONS.alertCircle;
    headingColor = "var(--danger)";
    headingText = "Extraction Failed";
    subText = err;
  } else if (d?.cancelled) {
    headingIcon = ICONS.alertCircle;
    headingColor = "var(--shim)";
    headingText = "Extraction Cancelled";
    subText = "Incomplete files were unlinked and helper processes terminated.";
  } else if (d) {
    const avgMbps =
      d.elapsed_secs > 0
        ? (d.bytes_written / (1024 * 1024) / d.elapsed_secs).toFixed(1)
        : "0.0";
    subText = `${d.files_extracted} files (${fmtBytes(d.bytes_written)}) in ${d.elapsed_secs.toFixed(2)}s · ${avgMbps} MB/s average`;
  }

  let verifyBadgeCls = "badge-muted";
  let verifyBadgeText = "Verification Skipped";
  if (mismatches.length > 0) {
    verifyBadgeCls = "badge-danger";
    verifyBadgeText = `Mismatches (${mismatches.length})`;
  } else if (verified.length > 0 || (d && (d.pre_verified > 0 || d.inline_verified > 0))) {
    const count = Math.max(verified.length, (d?.pre_verified ?? 0) + (d?.inline_verified ?? 0));
    verifyBadgeCls = "badge-native";
    verifyBadgeText = skipped.length > 0 ? `Verified (${count}, ${skipped.length} skipped)` : `Verified (${count})`;
  }

  return `
    <div class="stage-center">
      <div class="card">
        <div class="row" style="gap: 10px; align-items: flex-start;">
          <span style="color: ${headingColor}; margin-top: 2px;">${headingIcon}</span>
          <div style="flex: 1;">
            <div class="card-title">${headingText}</div>
            <div class="card-sub">${escapeHtml(subText)}</div>
          </div>
          ${
            state.verifyEntries.length > 0
              ? `<button id="toggle-verify-btn" class="badge badge-btn ${verifyBadgeCls}">${escapeHtml(verifyBadgeText)}</button>`
              : `<span class="badge ${verifyBadgeCls}">${escapeHtml(verifyBadgeText)}</span>`
          }
        </div>

        ${
          state.verifyExpanded && state.verifyEntries.length > 0
            ? `<div class="disclosure-box verify-list" style="margin-top: 12px;">
                ${state.verifyEntries
                  .map((e) => {
                    const cls =
                      e.status === "verified"
                        ? "badge-native"
                        : e.status === "skipped_optional"
                          ? "badge-muted"
                          : "badge-danger";
                    const label =
                      e.status === "verified"
                        ? "VERIFIED"
                        : e.status === "skipped_optional"
                          ? "SKIPPED"
                          : "MISMATCH";
                    return `<div class="verify-row">
                      <span style="overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">${escapeHtml(e.path)}</span>
                      <span class="badge ${cls}">${label}</span>
                    </div>`;
                  })
                  .join("")}
              </div>`
            : ""
        }

        <div class="section-sep"></div>

        <div class="row-between">
          <button id="extract-another-btn" class="btn">Extract Another</button>
          ${
            !err && !d?.cancelled && state.outDir.trim()
              ? `<button id="open-out-btn" class="btn btn-primary">${ICONS.externalLink} Open Folder</button>`
              : `<button id="retry-inspect-btn" class="btn btn-primary">Back</button>`
          }
        </div>
      </div>
    </div>
  `;
}

function renderSettingsSheet(): string {
  if (!state.settingsOpen) return "";
  const d = state.doctor;

  return `
    <div id="sheet-backdrop" class="sheet-backdrop">
      <aside class="sheet-drawer" aria-label="Settings and Environment">
        <div class="sheet-head">
          <span>Settings &amp; Environment</span>
          <button id="close-settings-btn" class="icon-btn" aria-label="Close">${ICONS.xMark}</button>
        </div>
        <div class="sheet-body">
          <div>
            <div class="row-between" style="margin-bottom: 8px;">
              <strong style="font-size: 12px;">Environment</strong>
              <button id="reprobe-btn" class="btn btn-sm">Refresh</button>
            </div>
            ${
              d
                ? `<table class="kv-table">
                    <tr><td class="muted">Platform</td><td>${escapeHtml(d.os)} / ${escapeHtml(d.arch)}</td></tr>
                    <tr><td class="muted">Memory</td><td>${fmtBytes(d.total_ram_bytes)}</td></tr>
                    <tr><td class="muted">Pre-Allocation</td><td><span class="badge ${d.prealloc_supported ? "badge-native" : "badge-muted"}">${d.prealloc_supported ? "Fast" : "Fallback"}</span></td></tr>
                    <tr><td class="muted">x86_64 Layer</td><td><span class="badge ${d.translator ? "badge-native" : "badge-shim"}">${escapeHtml(d.translator ?? "Missing")}</span></td></tr>
                    <tr><td class="muted">Wine</td><td><span class="badge ${d.wine_bin ? "badge-native" : "badge-shim"}">${escapeHtml(d.wine_version ?? (d.wine_bin ? "Found" : "Missing"))}</span></td></tr>
                    <tr><td class="muted">innoextract</td><td><span class="badge ${d.innoextract_bin ? "badge-native" : "badge-shim"}">${d.innoextract_bin ? "Found" : "Missing"}</span></td></tr>
                  </table>
                  ${
                    !d.wine_bin || !d.innoextract_bin
                      ? `<div style="margin-top: 10px;">
                          <div class="field-label">Install Missing Tools</div>
                          <div class="code-copy">
                            <span style="overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">${escapeHtml(d.install_commands.combined)}</span>
                            <button id="copy-cmd-btn" class="btn btn-sm">${ICONS.copy} ${state.copiedInstallCmd ? "Copied" : "Copy"}</button>
                          </div>
                        </div>`
                      : ""
                  }`
                : `<div class="muted">Checking system capabilities...</div>`
            }
          </div>

          <div class="section-sep" style="margin: 0;"></div>

          <div style="display: grid; gap: 11px;">
            <strong style="font-size: 12px;">Engine Preferences</strong>
            <label class="row" style="font-size: 12px; gap: 8px; cursor: pointer;">
              <input id="chk-auto-boot" type="checkbox" ${state.autoBootstrap ? "checked" : ""} />
              <span>Auto-bootstrap tools from setup.exe</span>
            </label>
            <div>
              <div class="field-label">Tools Directory Override</div>
              <div class="row" style="gap: 6px;">
                <input id="tools-dir-input" class="input" type="text" value="${escapeHtml(state.toolsDir)}" placeholder="Auto-bootstrap when blank" />
                <button id="browse-tools-btn" class="btn btn-sm">Browse</button>
              </div>
            </div>
            <div class="settings-grid">
              <div>
                <div class="field-label">Max RAM (GiB)</div>
                <input id="max-ram-input" class="input" type="number" step="0.25" min="0.25" value="${state.maxRamGb}" />
              </div>
              <div>
                <div class="field-label">Native Jobs</div>
                <input id="jobs-input" class="input" type="number" min="1" max="64" value="${state.jobs}" />
              </div>
              <div>
                <div class="field-label">Wine Jobs</div>
                <input id="shim-jobs-input" class="input" type="number" min="1" max="8" value="${state.shimJobs}" />
              </div>
            </div>
          </div>
        </div>
      </aside>
    </div>
  `;
}

function render(): void {
  const root = document.getElementById("app");
  if (!root) return;

  const body =
    state.phase === "ready"
      ? renderReadyScreen()
      : state.phase === "extracting"
        ? renderExtractingScreen()
        : renderDoneScreen();

  const missingToolsDot =
    state.doctor && (!state.doctor.wine_bin || !state.doctor.innoextract_bin);
  const sleepActive = Boolean(state.phase === "extracting" && state.progress?.sleep_inhibited);

  root.innerHTML = `
    <div class="shell">
      <header class="titlebar" data-tauri-drag-region>
        <div class="brand" data-tauri-drag-region>
          ${ICONS.archive}
          <span>FG Unpack</span>
        </div>
        <div class="titlebar-spacer" data-tauri-drag-region></div>
        <button id="settings-btn" class="icon-btn" title="Settings &amp; Environment (${modKeyLabel}+,)" aria-label="Settings &amp; Environment">
          ${ICONS.settings}
          ${missingToolsDot ? `<span class="status-dot"></span>` : ""}
        </button>
      </header>
      <main class="content">${body}</main>
      <footer class="status-strip">
        <div class="row" style="gap: 8px;">
          <span id="status-strip-text">${escapeHtml(buildStatusText())}</span>
          <span id="sleep-pill-slot">${
            sleepActive ? `<span class="sleep-pill">${ICONS.shield} Sleep Prevented</span>` : ""
          }</span>
        </div>
        <span>v0.1.0</span>
      </footer>
    </div>
    ${renderSettingsSheet()}
    ${
      state.dragOver
        ? `<div class="drop-overlay">
            <div class="drop-overlay-frame">
              <div style="color: var(--accent);">${ICONS.dropTarget}</div>
              <div class="dropzone-title">Release to Load Repack Folder</div>
              <div class="dropzone-sub">Archives and setup.exe tools will be detected automatically</div>
            </div>
          </div>`
        : ""
    }
  `;

  bindEvents();

  if (state.phase === "extracting" && state.detailsOpen && state.autoScrollLogs) {
    const box = document.getElementById("log-box");
    if (box) box.scrollTop = box.scrollHeight;
  }
}

function bindEvents(): void {
  const titlebar = document.querySelector<HTMLElement>(".titlebar");
  titlebar?.addEventListener("dblclick", (e) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest("button, input, a, select, textarea")) return;
    void getCurrentWindow().toggleMaximize().catch(() => undefined);
  });

  document.getElementById("settings-btn")?.addEventListener("click", () => {
    state.settingsOpen = true;
    render();
  });
  document.getElementById("open-settings-hint-btn")?.addEventListener("click", () => {
    state.settingsOpen = true;
    render();
  });
  document.getElementById("close-settings-btn")?.addEventListener("click", () => {
    state.settingsOpen = false;
    render();
  });
  document.getElementById("sheet-backdrop")?.addEventListener("click", (e) => {
    if (e.target === e.currentTarget) {
      state.settingsOpen = false;
      render();
    }
  });

  const pickRepack = async () => {
    const dir = await pickFolder("Select FitGirl Repack Folder");
    if (dir) await loadRepack(dir);
  };
  document.getElementById("dropzone")?.addEventListener("click", () => void pickRepack());
  document.getElementById("change-repack-btn")?.addEventListener("click", () => void pickRepack());

  document.querySelectorAll<HTMLButtonElement>("[data-recent]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const dir = btn.dataset.recent;
      if (dir) void loadRepack(dir);
    });
  });

  document.querySelectorAll<HTMLButtonElement>("[data-remove-recent]").forEach((btn) => {
    btn.addEventListener("click", (e) => {
      e.stopPropagation();
      const dir = btn.dataset.removeRecent;
      if (!dir) return;
      state.recentRepacks = state.recentRepacks.filter((item) => item !== dir);
      syncPrefs();
      render();
    });
  });

  document.getElementById("browse-out-btn")?.addEventListener("click", async () => {
    const dir = await pickFolder("Select Destination Folder");
    if (dir) {
      state.outDir = dir;
      syncPrefs();
      if (state.repackDir) {
        await loadRepack(state.repackDir);
      } else {
        render();
      }
    }
  });

  document.getElementById("out-dir-input")?.addEventListener("input", (e) => {
    state.outDir = (e.target as HTMLInputElement).value;
    syncPrefs();
    const startBtn = document.getElementById("start-btn") as HTMLButtonElement | null;
    if (startBtn) startBtn.disabled = !canStartExtraction();
  });

  document.getElementById("toggle-optional-btn")?.addEventListener("click", () => {
    state.optionalOpen = !state.optionalOpen;
    render();
  });

  document.querySelectorAll<HTMLInputElement>(".bin-toggle").forEach((chk) => {
    chk.addEventListener("change", () => {
      const name = chk.dataset.name;
      if (!name) return;
      if (chk.checked) {
        state.selectedBins.add(name);
      } else {
        state.selectedBins.delete(name);
      }
      render();
    });
  });

  document.getElementById("chk-verify")?.addEventListener("change", (e) => {
    state.verify = (e.target as HTMLInputElement).checked;
    syncPrefs();
  });

  document.getElementById("start-btn")?.addEventListener("click", () => void startExtract());
  document.getElementById("cancel-btn")?.addEventListener("click", () => void cancelExtract());

  document.getElementById("toggle-details-btn")?.addEventListener("click", () => {
    state.detailsOpen = !state.detailsOpen;
    render();
  });

  document.querySelectorAll<HTMLButtonElement>("[data-log-filter]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.logFilter = (btn.dataset.logFilter as LogFilter) ?? "all";
      render();
    });
  });

  document.getElementById("chk-autoscroll")?.addEventListener("change", (e) => {
    state.autoScrollLogs = (e.target as HTMLInputElement).checked;
    render();
  });

  document.getElementById("copy-logs-btn")?.addEventListener("click", async () => {
    const text = state.logs.map((l) => `[${l.level}] ${l.message}`).join("\n");
    await navigator.clipboard.writeText(text);
    state.copiedLogs = true;
    render();
    window.setTimeout(() => {
      state.copiedLogs = false;
      render();
    }, 1500);
  });

  document.getElementById("toggle-verify-btn")?.addEventListener("click", () => {
    state.verifyExpanded = !state.verifyExpanded;
    render();
  });
  document.getElementById("open-out-btn")?.addEventListener("click", () => void openOutputFolder());
  document.getElementById("extract-another-btn")?.addEventListener("click", () => {
    state.phase = "ready";
    state.inspection = null;
    state.repackDir = "";
    state.lastError = null;
    state.lastDone = null;
    render();
  });
  document.getElementById("retry-inspect-btn")?.addEventListener("click", () => {
    state.phase = "ready";
    state.lastError = null;
    state.lastDone = null;
    render();
  });

  // Settings drawer bindings
  document.getElementById("reprobe-btn")?.addEventListener("click", () => void refreshDoctor());
  document.getElementById("copy-cmd-btn")?.addEventListener("click", async () => {
    if (state.doctor) {
      await navigator.clipboard.writeText(state.doctor.install_commands.combined);
      state.copiedInstallCmd = true;
      render();
      window.setTimeout(() => {
        state.copiedInstallCmd = false;
        render();
      }, 1500);
    }
  });
  document.getElementById("chk-auto-boot")?.addEventListener("change", (e) => {
    state.autoBootstrap = (e.target as HTMLInputElement).checked;
    syncPrefs();
  });
  document.getElementById("browse-tools-btn")?.addEventListener("click", async () => {
    const dir = await pickFolder("Select Tools Directory");
    if (dir) {
      state.toolsDir = dir;
      syncPrefs();
      await refreshDoctor();
      if (state.repackDir) await loadRepack(state.repackDir);
    }
  });
  document.getElementById("tools-dir-input")?.addEventListener("input", (e) => {
    state.toolsDir = (e.target as HTMLInputElement).value;
    syncPrefs();
  });
  document.getElementById("max-ram-input")?.addEventListener("change", (e) => {
    const v = Number((e.target as HTMLInputElement).value);
    if (Number.isFinite(v) && v > 0) {
      state.maxRamGb = v;
      state.prefsLoadedRam = true;
      syncPrefs();
      updateStatusStripDom();
    }
  });
  document.getElementById("jobs-input")?.addEventListener("change", (e) => {
    const v = Number((e.target as HTMLInputElement).value);
    if (Number.isFinite(v) && v >= 1) {
      state.jobs = Math.floor(v);
      state.prefsLoadedJobs = true;
      syncPrefs();
    }
  });
  document.getElementById("shim-jobs-input")?.addEventListener("change", (e) => {
    const v = Number((e.target as HTMLInputElement).value);
    if (Number.isFinite(v) && v >= 1) {
      state.shimJobs = Math.floor(v);
      state.prefsLoadedShimJobs = true;
      syncPrefs();
    }
  });
}

function registerKeyboardShortcuts(): void {
  window.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && state.settingsOpen) {
      state.settingsOpen = false;
      render();
      return;
    }

    const mod = isMacPlatform ? e.metaKey : e.ctrlKey;
    if (!mod || e.altKey) return;

    const key = e.key.toLowerCase();
    if (key === ",") {
      e.preventDefault();
      state.settingsOpen = !state.settingsOpen;
      render();
    } else if (key === "o" && state.phase !== "extracting") {
      e.preventDefault();
      void pickFolder("Select FitGirl Repack Folder").then((dir) => {
        if (dir) void loadRepack(dir);
      });
    } else if (key === "enter" && canStartExtraction()) {
      e.preventDefault();
      void startExtract();
    } else if (e.key === "." && state.phase === "extracting") {
      e.preventDefault();
      void cancelExtract();
    }
  });
}

async function init(): Promise<void> {
  render();
  registerKeyboardShortcuts();
  await refreshDoctor();

  try {
    await getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type === "over") {
        if (!state.dragOver) {
          state.dragOver = true;
          render();
        }
      } else if (event.payload.type === "leave") {
        if (state.dragOver) {
          state.dragOver = false;
          render();
        }
      } else if (event.payload.type === "drop") {
        state.dragOver = false;
        const firstPath = event.payload.paths[0];
        if (firstPath && state.phase !== "extracting") {
          void loadRepack(firstPath);
        } else {
          render();
        }
      }
    });
  } catch {
    // Running outside Tauri webview.
  }

  await listen<ProgressSnapshot>("unpack://progress", (e) => {
    state.progress = e.payload;
    state.telemetry.push({
      ts: Date.now(),
      mbps: e.payload.mb_per_sec,
      ramBytes: e.payload.live_ram_bytes,
      maxRamBytes: e.payload.max_ram_bytes,
    });
    if (state.telemetry.length > MAX_TELEMETRY_SAMPLES) {
      state.telemetry.shift();
    }
    if (state.phase === "extracting" && !state.settingsOpen) {
      render();
    } else {
      updateStatusStripDom();
    }
  });

  await listen<VerifyEventEntry>("unpack://verify", (e) => {
    state.verifyEntries.push(e.payload);
  });

  await listen<LogEvent>("unpack://log", (e) => {
    state.logs.push(e.payload);
    if (state.logs.length > 500) state.logs.shift();
    if (state.phase === "extracting" && state.detailsOpen) {
      const box = document.getElementById("log-box");
      if (box) {
        box.innerHTML = renderFilteredLogs();
        if (state.autoScrollLogs) box.scrollTop = box.scrollHeight;
      }
    }
  });

  await listen<DoneEvent>("unpack://done", (e) => {
    state.phase = "done";
    state.lastDone = e.payload;
    render();
    if (!e.payload.cancelled) {
      void notifyIfUnfocused(
        "FG Unpack Complete",
        `Extracted ${e.payload.files_extracted} files (${fmtBytes(e.payload.bytes_written)}) in ${e.payload.elapsed_secs.toFixed(1)}s.`
      );
    }
  });

  await listen<ErrorEvent>("unpack://error", (e) => {
    state.phase = "done";
    state.lastError = e.payload.message;
    render();
    void notifyIfUnfocused("FG Unpack Failed", e.payload.message);
  });
}

void init();
