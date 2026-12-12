//! `fg-unpack inspect` subcommand implementation.

use std::path::Path;

use pipeline::inspect_repack_dir;

/// Inspects a `.bin` FreeArc archive (or repack folder) and prints metadata, solid blocks, and codec breakdown.
pub fn run_inspect(
    file: &Path,
    arc_ini_path: Option<&Path>,
    tools_dir: Option<&Path>,
) -> Result<(), String> {
    let info = inspect_repack_dir(file, tools_dir, arc_ini_path, None)?;

    if file.is_file() {
        let Some(arc) = info.archives.first() else {
            return Err(format!("no archive metadata found in {}", file.display()));
        };
        println!("Archive: {}", arc.path);
        println!(
            "Archive size: {} bytes ({:.2} MiB)",
            arc.compressed_bytes,
            arc.compressed_bytes as f64 / (1024.0 * 1024.0)
        );
        println!(
            "Entries: {} files ({} uncompressed bytes)",
            arc.file_count, arc.uncompressed_bytes
        );
        println!(
            "Native codecs: {}",
            if arc.native_codecs.is_empty() {
                "none".to_owned()
            } else {
                arc.native_codecs.join(", ")
            }
        );
        println!(
            "Shim codecs:   {}",
            if arc.shim_codecs.is_empty() {
                "none".to_owned()
            } else {
                arc.shim_codecs.join(", ")
            }
        );
        println!("Solid blocks ({}):", arc.decode_chains.len());
        for (idx, chain) in arc.decode_chains.iter().enumerate() {
            println!("  #{idx}: decode_order=[{chain}]");
        }
        return Ok(());
    }

    println!("Repack directory: {}", info.repack_dir);
    println!(
        "setup.exe: {} | MD5/fitgirl-bins.md5: {}",
        if info.has_setup_exe { "present" } else { "absent" },
        if info.has_bins_md5 { "present" } else { "absent" }
    );
    if let Some(ini) = info.resolved_arc_ini {
        println!("Resolved arc.ini: {ini}");
    }
    println!(
        "Archives ({}): {:.2} MiB compressed -> {:.2} MiB uncompressed",
        info.archives.len(),
        info.total_compressed_bytes as f64 / (1024.0 * 1024.0),
        info.total_uncompressed_bytes as f64 / (1024.0 * 1024.0)
    );
    for arc in &info.archives {
        println!(
            "  - {} [{:?}] ({} files, native=[{}], shim=[{}])",
            arc.name,
            arc.category,
            arc.file_count,
            arc.native_codecs.join(", "),
            arc.shim_codecs.join(", ")
        );
    }

    Ok(())
}
