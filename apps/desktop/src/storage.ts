/** Persistent user preferences and recent repack history backed by localStorage. */

const STORAGE_KEY = "fg-unpack:prefs:v1";
const MAX_RECENT = 5;

export interface PersistedPrefs {
  maxRamGb: number | null;
  jobs: number | null;
  shimJobs: number | null;
  toolsDir: string;
  lastOutDir: string;
  autoBootstrap: boolean;
  verify: boolean;
  recentRepacks: string[];
}

const DEFAULT_PREFS: PersistedPrefs = {
  maxRamGb: null,
  jobs: null,
  shimJobs: null,
  toolsDir: "",
  lastOutDir: "",
  autoBootstrap: true,
  verify: true,
  recentRepacks: [],
};

export function loadPrefs(): PersistedPrefs {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return { ...DEFAULT_PREFS };
    const parsed = JSON.parse(raw) as Partial<PersistedPrefs>;
    return {
      maxRamGb: typeof parsed.maxRamGb === "number" && parsed.maxRamGb > 0 ? parsed.maxRamGb : null,
      jobs: typeof parsed.jobs === "number" && parsed.jobs >= 1 ? Math.floor(parsed.jobs) : null,
      shimJobs:
        typeof parsed.shimJobs === "number" && parsed.shimJobs >= 1
          ? Math.floor(parsed.shimJobs)
          : null,
      toolsDir: typeof parsed.toolsDir === "string" ? parsed.toolsDir : "",
      lastOutDir: typeof parsed.lastOutDir === "string" ? parsed.lastOutDir : "",
      autoBootstrap: typeof parsed.autoBootstrap === "boolean" ? parsed.autoBootstrap : true,
      verify: typeof parsed.verify === "boolean" ? parsed.verify : true,
      recentRepacks: Array.isArray(parsed.recentRepacks)
        ? parsed.recentRepacks.filter((x): x is string => typeof x === "string" && x.length > 0).slice(0, MAX_RECENT)
        : [],
    };
  } catch {
    return { ...DEFAULT_PREFS };
  }
}

export function savePrefs(prefs: PersistedPrefs): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(prefs));
  } catch {
    // Ignore storage quota or private-mode restrictions.
  }
}

export function pushRecentRepack(list: string[], path: string): string[] {
  const cleaned = path.trim();
  if (!cleaned) return list;
  const next = [cleaned, ...list.filter((item) => item !== cleaned)];
  return next.slice(0, MAX_RECENT);
}
