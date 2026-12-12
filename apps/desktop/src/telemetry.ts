/** Pure inline-SVG telemetry sparkline & compact codec pipeline visualizer. */

import { ICONS } from "./icons";
import type { PipelineStageNode } from "./ipc";

export interface TelemetrySample {
  ts: number;
  mbps: number;
  ramBytes: number;
  maxRamBytes: number;
}

function esc(raw: string): string {
  return raw
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function fmtShortBytes(bytes: number): string {
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KiB`;
  const mib = bytes / (1024 * 1024);
  if (mib < 1024) return `${mib.toFixed(0)} MiB`;
  return `${(mib / 1024).toFixed(2)} GiB`;
}

export function renderTelemetrySparkline(
  samples: TelemetrySample[],
  maxRamBytes: number
): string {
  const width = 620;
  const height = 84;
  const padX = 4;
  const padY = 8;
  const plotW = width - padX * 2;
  const plotH = height - padY * 2;

  const latest = samples.at(-1);
  const peakMbps = samples.reduce((m, s) => Math.max(m, s.mbps), 0);
  const currentMbps = latest ? latest.mbps : 0;
  const scaleMbps = Math.max(peakMbps * 1.15, 25);

  const ramPct =
    latest && maxRamBytes > 0
      ? Math.min(100, (latest.ramBytes / maxRamBytes) * 100)
      : 0;

  let mbpsPath = "";
  let mbpsArea = "";
  let ramPath = "";

  if (samples.length >= 2) {
    const stepX = plotW / (samples.length - 1);
    const ptsMbps: Array<[number, number]> = samples.map((s, idx) => {
      const x = padX + idx * stepX;
      const ratio = Math.min(1, Math.max(0, s.mbps / scaleMbps));
      const y = padY + plotH - ratio * plotH;
      return [x, y];
    });
    const ptsRam: Array<[number, number]> = samples.map((s, idx) => {
      const x = padX + idx * stepX;
      const cap = s.maxRamBytes > 0 ? s.maxRamBytes : maxRamBytes;
      const ratio = cap > 0 ? Math.min(1, Math.max(0, s.ramBytes / cap)) : 0;
      const y = padY + plotH - ratio * plotH;
      return [x, y];
    });

    mbpsPath = ptsMbps
      .map(([x, y], i) => `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`)
      .join(" ");
    const baseY = (padY + plotH).toFixed(1);
    mbpsArea = `${mbpsPath} L${ptsMbps[ptsMbps.length - 1][0].toFixed(1)},${baseY} L${ptsMbps[0][0].toFixed(1)},${baseY} Z`;

    ramPath = ptsRam
      .map(([x, y], i) => `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`)
      .join(" ");
  } else if (samples.length === 1) {
    const ratio = Math.min(1, Math.max(0, samples[0].mbps / scaleMbps));
    const y = (padY + plotH - ratio * plotH).toFixed(1);
    mbpsPath = `M${padX},${y} L${padX + plotW},${y}`;
  }

  return `
    <div class="sparkline-wrap">
      <div class="sparkline-head">
        <span class="legend-item"><span class="legend-swatch legend-throughput"></span>${currentMbps.toFixed(1)} MB/s <span class="muted">(peak ${peakMbps.toFixed(1)})</span></span>
        <span class="legend-item"><span class="legend-swatch legend-ram"></span>${ramPct.toFixed(0)}% of ${fmtShortBytes(maxRamBytes)} RAM</span>
      </div>
      <svg class="sparkline-svg" viewBox="0 0 ${width} ${height}" preserveAspectRatio="none" aria-label="Live throughput and memory telemetry">
        <defs>
          <linearGradient id="fg-mbps-grad" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#2F81F7" stop-opacity="0.24" />
            <stop offset="100%" stop-color="#2F81F7" stop-opacity="0.01" />
          </linearGradient>
        </defs>
        <line x1="${padX}" y1="${padY}" x2="${padX + plotW}" y2="${padY}" stroke="rgba(210,153,34,0.22)" stroke-dasharray="3 4" stroke-width="1" />
        <line x1="${padX}" y1="${padY + plotH * 0.5}" x2="${padX + plotW}" y2="${padY + plotH * 0.5}" stroke="rgba(255,255,255,0.05)" stroke-width="1" />
        ${ramPath ? `<path d="${ramPath}" fill="none" stroke="rgba(210,153,34,0.6)" stroke-width="1.2" />` : ""}
        ${mbpsArea ? `<path d="${mbpsArea}" fill="url(#fg-mbps-grad)" />` : ""}
        ${mbpsPath ? `<path d="${mbpsPath}" fill="none" stroke="#2F81F7" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" />` : ""}
      </svg>
    </div>
  `;
}

export function renderPipelineVisualizer(
  activeArchive: string,
  stages: PipelineStageNode[],
  fsLabel: string,
  running: boolean
): string {
  if (!activeArchive && stages.length === 0) {
    return `<div class="muted" style="font-size: 11px;">Waiting for active block...</div>`;
  }

  const stageNodes = stages.map((st, idx) => {
    const isShim = st.kind === "shim";
    const pulseCls = running && (isShim || idx === 0) ? "pipeline-node-active" : "";
    const kindCls = isShim ? "badge-shim" : "badge-native";
    return `
      <span class="pipeline-arrow">${ICONS.arrowRight}</span>
      <div class="pipeline-node ${pulseCls}">
        <span class="pipeline-node-name">${esc(st.name)}</span>
        <span class="badge ${kindCls}">${st.kind}</span>
      </div>
    `;
  });

  return `
    <div class="pipeline-flow">
      <div class="pipeline-node">
        <span class="pipeline-node-name">${esc(activeArchive || "archive.bin")}</span>
      </div>
      ${stageNodes.join("")}
      <span class="pipeline-arrow">${ICONS.arrowRight}</span>
      <div class="pipeline-node">
        <span class="pipeline-node-name">${esc(fsLabel)}</span>
      </div>
    </div>
  `;
}
