#![forbid(unsafe_code)]
//! Integration tests against real FitGirl FreeArc `.bin` files.

use std::path::Path;

use arc_parser::Archive;

const REPACK_DIR: &str = "/Users/revanveroka/Music/Leonida/Grand Theft Auto VI [FitGirl XSX Repack]";

#[test]
fn real_fitgirl_fg06_and_bin_headers_parse_cleanly() {
    let repack_dir = Path::new(REPACK_DIR);
    if !repack_dir.exists() {
        eprintln!(
            "Skipping real FitGirl wire test: {} not present",
            repack_dir.display()
        );
        return;
    }

    // Full parse verification on fg-06.bin (2.3 MiB, 14 files, dispack070+delta+rzs).
    let fg06_path = repack_dir.join("fg-06.bin");
    let fg06 = Archive::open(&fg06_path, None).expect("parse real fg-06.bin");
    let summary = fg06.summary();
    assert_eq!(summary.file_count, 14);
    assert_eq!(summary.dir_count, 2);
    assert_eq!(fg06.solid_blocks.len(), 2);
    assert_eq!(fg06.solid_blocks[1].compressor, "dispack070+delta+rzs");
    assert_eq!(fg06.solid_blocks[1].offset, 31);
    assert_eq!(fg06.solid_blocks[1].comp_size, 2_306_552);

    let file_names: Vec<&str> = fg06
        .entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.path.as_str())
        .collect();
    assert!(file_names.contains(&"xt3/arc-bpku.dll"));
    assert!(file_names.contains(&"xt3a/preflate_dll.dll"));
    assert!(file_names.contains(&"awc.exe"));
    assert!(file_names.contains(&"xt3/xtool.ini"));

    let fg06_s = fg06.summary();
    assert!(fg06_s.native_codecs.contains(&"delta".to_owned()));
    assert!(!fg06_s.shim_codecs.contains(&"delta".to_owned()));

    // O(metadata) parse verification across fg-01.bin..fg-05.bin.
    for (name, expected_files) in [
        ("fg-01.bin", 20usize),
        ("fg-02.bin", 57),
        ("fg-03.bin", 1),
        ("fg-04.bin", 1),
        ("fg-05.bin", 33),
    ] {
        let p = repack_dir.join(name);
        if !p.exists() {
            continue;
        }
        let arc = Archive::open(&p, None).unwrap_or_else(|e| panic!("failed {name}: {e}"));
        let s = arc.summary();
        assert_eq!(s.file_count, expected_files, "file count mismatch for {name}");
        assert!(!arc.solid_blocks.is_empty(), "{name} missing solid blocks");
        assert!(
            !s.shim_codecs.contains(&"delta".to_owned()),
            "{name} misrouted built-in delta filter to shim"
        );
    }
}
