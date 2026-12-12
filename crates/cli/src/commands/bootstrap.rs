//! `fg-unpack bootstrap` subcommand delegating to `pipeline::bootstrap`.

use std::path::Path;

pub use pipeline::{bootstrap_setup_exe, collect_bootstrap_tools, BootstrapSummary};

/// Extracts `arc.ini`, `*.exe`, `*.dll`, and companion files from `setup.exe` into `out_dir`.
pub fn run_bootstrap(setup_exe: &Path, out_dir: &Path) -> Result<(), String> {
    let summary = bootstrap_setup_exe(setup_exe, out_dir)?;
    println!(
        "Bootstrap complete: extracted {} tool files into {} (arc.ini={})",
        summary.copied_files.len(),
        out_dir.display(),
        if summary.has_arc_ini {
            "found"
        } else {
            "not found"
        }
    );
    for f in &summary.copied_files {
        println!("  - {f}");
    }
    Ok(())
}
