//! `fg-unpack doctor` subcommand implementation.

use std::path::Path;

use arc_parser::ArcIni;
use codecs_shim::detect::detect_environment;
use pipeline::resolve_arc_ini_path;
use sys_os::{host_profile, install_hints, is_fast_prealloc_fs};

/// Prints host hardware, filesystem pre-allocation, Wine/Proton, translator, `innoextract`, and tools diagnostics.
pub fn run_doctor(tools_dir: Option<&Path>, arc_ini_path: Option<&Path>) -> Result<(), String> {
    let resolved_ini = resolve_arc_ini_path(arc_ini_path, tools_dir);
    let ini = resolved_ini
        .as_deref()
        .map(ArcIni::from_file)
        .transpose()
        .map_err(|e| e.to_string())?;
    let report = detect_environment(tools_dir, ini.as_ref());
    let profile = host_profile();
    let hints = install_hints();

    let def_ram_gb = profile.default_max_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new("/").to_path_buf());
    let fast_fs = is_fast_prealloc_fs(&cwd);

    println!("fg-unpack doctor report");
    println!("-----------------------");
    println!("Architecture:      {}", profile.arch);
    println!("Operating System:  {}", profile.os);
    println!(
        "Unified Memory:    {:.2} GiB (default --max-ram: {:.2} GiB, default --shim-jobs: {})",
        profile.total_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        def_ram_gb,
        profile.default_shim_jobs
    );
    println!(
        "Performance Cores: {} (default --jobs: {})",
        profile.perf_cores, profile.perf_cores
    );
    println!(
        "Fast Prealloc FS:  {}",
        if fast_fs {
            "yes (pre-allocation enabled)"
        } else {
            "no (graceful fallback)"
        }
    );
    println!(
        "x86_64 Execution:  {}",
        report.translator.unwrap_or("unavailable")
    );
    println!(
        "Wine runtime:      {}",
        match (&report.wine_bin, &report.wine_version) {
            (Some(p), Some(v)) => format!("{} ({v})", p.display()),
            (Some(p), None) => p.display().to_string(),
            (None, _) => format!("not found (install: {})", hints.wine),
        }
    );
    println!(
        "innoextract:       {}",
        report.innoextract_bin.as_ref().map_or_else(
            || format!("not found (install: {})", hints.innoextract),
            |p| p.display().to_string()
        )
    );
    println!(
        "Tools dir:         {}",
        tools_dir.map_or_else(|| "not specified".to_owned(), |p| p.display().to_string())
    );
    println!(
        "Found tools:       {}",
        if report.found_tools.is_empty() {
            "none".to_owned()
        } else {
            report.found_tools.join(", ")
        }
    );
    println!(
        "Missing tools:     {}",
        if report.missing_tools.is_empty() {
            "none".to_owned()
        } else {
            report.missing_tools.join(", ")
        }
    );

    Ok(())
}
