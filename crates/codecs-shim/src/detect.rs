#![forbid(unsafe_code)]
//! Cross-platform runtime detection and isolated `WINEPREFIX` pre-warming.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_parser::ArcIni;

/// Known proprietary Windows tool filenames used by FitGirl FreeArc repacks.
pub const KNOWN_PROPRIETARY_TOOLS: &[&str] = &[
    "cls-lolz_x64.exe",
    "xtool.exe",
    "srep.exe",
    "rz.exe",
    "dispack070.exe",
    "oo2core_9_win64.dll",
];

/// Detected host runtime capabilities (Wine/Proton, Rosetta 2/Box64, `innoextract`, and external tools).
#[derive(Debug, Clone)]
pub struct EnvironmentReport {
    /// Path to Wine executable if detected.
    pub wine_bin: Option<PathBuf>,
    /// Reported `wine --version` output.
    pub wine_version: Option<String>,
    /// Whether x86_64 execution is available (`Rosetta 2`, `Box64`, or `Native x86_64`).
    pub translator: Option<&'static str>,
    /// Legacy alias for macOS Rosetta 2 availability checks.
    pub rosetta2_available: bool,
    /// Path to `innoextract` if present.
    pub innoextract_bin: Option<PathBuf>,
    /// External tools found in `--tools-dir`.
    pub found_tools: Vec<String>,
    /// Expected external tools missing from `--tools-dir`.
    pub missing_tools: Vec<String>,
}

/// Probes host environment for Wine/Proton, x86_64 translation, `innoextract`, and `--tools-dir` binaries.
#[must_use]
pub fn detect_environment(tools_dir: Option<&Path>, arc_ini: Option<&ArcIni>) -> EnvironmentReport {
    let wine_bin = find_wine_binary();
    let wine_version = wine_bin.as_deref().and_then(query_wine_version);
    let translator = sys_os::detect_x86_translator();
    let rosetta2_available = translator.is_some();
    let innoextract_bin = find_innoextract_binary();

    let mut expected: BTreeSet<String> = KNOWN_PROPRIETARY_TOOLS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if let Some(ini) = arc_ini {
        for ext in ini.externals() {
            if let Some(tok) = ext.unpack_cmd.split_whitespace().next() {
                let clean = tok.trim_matches(['"', '\'']);
                if !clean.is_empty() {
                    expected.insert(clean.to_owned());
                }
            }
        }
    }

    let mut found_tools = Vec::new();
    let mut missing_tools = Vec::new();
    if let Some(dir) = tools_dir {
        for tool in expected {
            if tool.contains('*') {
                if has_glob_prefix(dir, &tool) {
                    found_tools.push(tool);
                } else {
                    missing_tools.push(tool);
                }
            } else if dir.join(&tool).is_file() {
                found_tools.push(tool);
            } else {
                missing_tools.push(tool);
            }
        }
    } else {
        missing_tools.extend(expected);
    }

    EnvironmentReport {
        wine_bin,
        wine_version,
        translator,
        rosetta2_available,
        innoextract_bin,
        found_tools,
        missing_tools,
    }
}

fn has_glob_prefix(dir: &Path, pattern: &str) -> bool {
    let Some((prefix, suffix)) = pattern.split_once('*') else {
        return dir.join(pattern).is_file();
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(prefix) && s.ends_with(suffix) && entry.path().is_file() {
            return true;
        }
    }
    false
}

/// Locates a Wine / Proton / CrossOver / Whisky runtime binary.
#[must_use]
pub fn find_wine_binary() -> Option<PathBuf> {
    sys_os::detect_wine_binary()
}

/// Locates `innoextract` in `PATH` or common package manager prefixes.
#[must_use]
pub fn find_innoextract_binary() -> Option<PathBuf> {
    sys_os::detect_innoextract_binary()
}

/// Searches `PATH` for `bin_name` without invoking a shell.
#[must_use]
pub fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    sys_os::find_in_path(bin_name)
}

fn query_wine_version(wine_bin: &Path) -> Option<String> {
    let out = Command::new(wine_bin)
        .arg("--version")
        .env("WINEDEBUG", "-all")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        None
    }
}

/// Synchronized once-per-prefix initializer preventing concurrent `wineserver` prefix lock races.
#[derive(Debug, Default)]
pub struct WinePrefixGuard {
    warmed: Mutex<BTreeSet<PathBuf>>,
}

impl WinePrefixGuard {
    /// Returns the process-wide [`WinePrefixGuard`].
    #[must_use]
    pub fn global() -> &'static Self {
        static GUARD: OnceLock<WinePrefixGuard> = OnceLock::new();
        GUARD.get_or_init(Self::default)
    }

    /// Ensures `WINEPREFIX` (or default prefix) is initialized once before concurrent Wine workers spawn.
    pub fn ensure_prewarmed(
        &self,
        wine_bin: &Path,
        prefix: Option<&Path>,
        timeout: Duration,
    ) -> Result<(), String> {
        let key = prefix.map_or_else(|| PathBuf::from("<default-prefix>"), Path::to_path_buf);
        let mut guard = self
            .warmed
            .lock()
            .map_err(|_| "WinePrefixGuard mutex poisoned".to_owned())?;
        if guard.contains(&key) {
            return Ok(());
        }

        if let Some(dir) = prefix {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("failed to create WINEPREFIX {}: {e}", dir.display()))?;
        }

        let mut cmd = Command::new(wine_bin);
        cmd.args(["wineboot", "--init"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, val) in crate::supervisor::wine_env_vars(prefix) {
            cmd.env(key, val);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn wineboot pre-warm: {e}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_status)) => {
                    guard.insert(key);
                    return Ok(());
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "wineboot --init timed out after {}s",
                            timeout.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("wait wineboot failed: {e}"));
                }
            }
        }
    }
}

/// RAII guard keeping an isolated `wineserver -p` daemon warm for the entire extraction session.
///
/// Eliminates repeated `wineserver` cold-start latency between solid blocks and archives, and
/// guarantees `wineserver -k` cleanup in [`Drop`] on finish, error, or cancellation.
#[derive(Debug)]
pub struct PersistentWineServerGuard {
    wine_bin: PathBuf,
    prefix: PathBuf,
    active: bool,
}

impl PersistentWineServerGuard {
    /// Pre-warms `prefix` and launches `wineserver -p` inside the isolated `WINEPREFIX`.
    #[must_use]
    pub fn start(wine_bin: &Path, prefix: &Path) -> Self {
        let mut active = false;
        if WinePrefixGuard::global()
            .ensure_prewarmed(wine_bin, Some(prefix), Duration::from_secs(30))
            .is_ok()
        {
            if let Some(wineserver) = sys_os::detect_wineserver_binary(wine_bin) {
                let mut cmd = Command::new(wineserver);
                cmd.arg("-p")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                for (key, val) in crate::supervisor::wine_env_vars(Some(prefix)) {
                    cmd.env(key, val);
                }
                if cmd.spawn().is_ok() {
                    active = true;
                }
            }
        }
        Self {
            wine_bin: wine_bin.to_path_buf(),
            prefix: prefix.to_path_buf(),
            active,
        }
    }

    /// Returns `true` if a persistent `wineserver -p` daemon was started cleanly.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for PersistentWineServerGuard {
    fn drop(&mut self) {
        if self.active {
            sys_os::kill_isolated_wineserver(&self.wine_bin, &self.prefix);
        }
    }
}
