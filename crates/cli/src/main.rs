#![forbid(unsafe_code)]
//! Cross-platform ARM64/x86_64 CLI unpacker for FitGirl FreeArc (`.bin`) archives.

pub mod commands;
pub mod progress;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use commands::bootstrap::run_bootstrap;
use commands::doctor::run_doctor;
use commands::extract::{run_extract_cmd, ExtractArgs};
use commands::inspect::run_inspect;

#[derive(Debug, Parser)]
#[command(
    name = "fg-unpack",
    version,
    about = "Cross-platform macOS & Linux unpacker for FitGirl FreeArc (.bin) archives"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect archive metadata, method chains, solid blocks, and native vs shim breakdown.
    Inspect {
        /// Path to the `.bin` / `.arc` archive file or repack directory.
        file: PathBuf,
        /// Optional `arc.ini` configuration file (auto-loaded from `--tools-dir` if omitted).
        #[arg(long)]
        arc_ini: Option<PathBuf>,
        /// Optional external tools directory (auto-loads `<tools-dir>/arc.ini` if present).
        #[arg(long)]
        tools_dir: Option<PathBuf>,
    },
    /// Extract `.bin` archives from an input directory or single `.bin` file.
    Extract {
        /// Input directory containing `.bin` archives, or path to a single `.bin` archive.
        input_dir: PathBuf,
        /// Output directory for extracted files.
        #[arg(long)]
        out: PathBuf,
        /// Optional `arc.ini` configuration file (auto-loaded from `--tools-dir` if omitted).
        #[arg(long)]
        arc_ini: Option<PathBuf>,
        /// Directory containing proprietary external tools (auto-bootstraps from `setup.exe` if omitted).
        #[arg(long)]
        tools_dir: Option<PathBuf>,
        /// Maximum RAM ceiling in GiB (defaults to 45% of RAM on <= 8 GiB hosts, 60% above).
        #[arg(long)]
        max_ram: Option<f64>,
        /// Concurrent `.bin` archive workers across P-cores (default: physical P-core count).
        #[arg(long)]
        jobs: Option<usize>,
        /// Concurrent Wine shim subprocess limit (default: 1 on <= 8 GiB hosts, 2 above).
        #[arg(long)]
        shim_jobs: Option<usize>,
        /// Verify input `.bin` MD5s (if present) and extracted `.md5`/`.sfv` manifests inline.
        #[arg(long)]
        verify: bool,
        /// Skip `fg-selective-*.bin` and `fg-optional-*.bin` archives.
        #[arg(long)]
        skip_optional: bool,
    },
    /// Check host OS, architecture, pre-allocation support, Wine/Proton, translator, and tools.
    Doctor {
        /// Optional external tools directory to probe.
        #[arg(long)]
        tools_dir: Option<PathBuf>,
        /// Optional `arc.ini` configuration file.
        #[arg(long)]
        arc_ini: Option<PathBuf>,
    },
    /// Extract `arc.ini`, `*.exe`, and `*.dll` helper tools from FitGirl's `setup.exe`.
    Bootstrap {
        /// Path to FitGirl `setup.exe`.
        setup_exe: PathBuf,
        /// Destination tools directory (`--tools-dir`).
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Command::Inspect {
            file,
            arc_ini,
            tools_dir,
        } => run_inspect(&file, arc_ini.as_deref(), tools_dir.as_deref()),
        Command::Extract {
            input_dir,
            out,
            arc_ini,
            tools_dir,
            max_ram,
            jobs,
            shim_jobs,
            verify,
            skip_optional,
        } => run_extract_cmd(ExtractArgs {
            input_dir,
            out_dir: out,
            arc_ini,
            tools_dir,
            max_ram_gb: max_ram,
            jobs,
            shim_jobs,
            verify,
            skip_optional,
        }),
        Command::Doctor { tools_dir, arc_ini } => {
            run_doctor(tools_dir.as_deref(), arc_ini.as_deref())
        }
        Command::Bootstrap { setup_exe, out } => run_bootstrap(&setup_exe, &out),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
