#![forbid(unsafe_code)]
//! Integration tests for `pipeline` (DAG execution, backpressure, spill, crash recovery, inline verification).

use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arc_parser::{
    classify_bin_filename, parse_method_chain, ArchiveBuilder, ArcIni, BinCategory, BuilderFile,
    SafeRelPath, SolidBlockSpec,
};
use codecs_native::bcj::encode_bcj_x86;
use codecs_native::deflate::{encode_deflate, encode_zlib};
use codecs_native::delta::{encode_delta_stride, DeltaTable};
use codecs_native::four_by_four::encode_4x4;
use codecs_native::lz4::encode_lz4;
use codecs_native::lzma::encode_lzma2;
use codecs_native::srep::{encode_srep3, SrepHeader, SREP_FLAG_FUTURE_LZ_VM};
use codecs_native::zstd::encode_zstd;
use codecs_shim::supervisor::CancellationToken;
use codecs_shim::ShimConfig;
use pipeline::{
    bootstrap::cache_dir_for_setup, collect_bootstrap_tools, inspect_repack_dir,
    parse_md5_manifest, run_unpack_session, verify_input_bins, HashTeeWriter, MemoryBudget,
    NullObserver, PipelineConfig, PipelineEngine, UnpackObserver, UnpackOptions,
    VerificationLedger, VerifyEventEntry, VerifyStatus,
};
use tempfile::TempDir;

fn locate_mock_shim() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let target_profile_dir = exe
        .parent()
        .and_then(|p| if p.ends_with("deps") { p.parent() } else { Some(p) })
        .expect("target profile dir");
    let candidate = target_profile_dir.join("mock-shim");
    if candidate.is_file() {
        return candidate;
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let status = std::process::Command::new("cargo")
        .args(["build", "--quiet", "-p", "codecs-shim", "--bin", "mock-shim"])
        .current_dir(workspace_root)
        .status()
        .expect("build mock-shim");
    assert!(status.success(), "failed to build mock-shim");
    assert!(candidate.is_file(), "mock-shim missing at {}", candidate.display());
    candidate
}

fn stage_mock_tool(dir: &Path, name: &str) {
    let mock_bin = locate_mock_shim();
    let dest = dir.join(name);
    std::fs::copy(mock_bin, &dest).expect("copy mock-shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dest).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dest, perms).unwrap();
    }
}

#[test]
fn executes_reverse_order_native_chain_deflate_srep_lzma2() {
    let chunk: Vec<u8> = (0usize..32_768).map(|i| ((i * 13) & 0xFF) as u8).collect();
    let mut original = Vec::new();
    for _ in 0..4 {
        original.extend_from_slice(&chunk);
    }

    // Compression order: deflate -> srep -> lzma2
    let step1 = encode_deflate(&original).unwrap();
    let step2 = encode_srep3(&step1, 32, 256 * 1024);
    let packed = encode_lzma2(&step2).unwrap();

    let method = parse_method_chain("deflate+srep+lzma2", None).unwrap();
    let engine = PipelineEngine::new(PipelineConfig::new(64 * 1024 * 1024, ShimConfig::default()));

    let mut out = Vec::new();
    let stats = engine
        .decompress_solid_block(&method, &mut Cursor::new(&packed), &mut out)
        .expect("3-stage native pipeline");
    assert_eq!(stats.output_bytes, original.len() as u64);
    assert_eq!(out, original);
    assert_eq!(stats.spill_count, 0);
}

#[test]
fn executes_hybrid_chain_lz4_mock_shim_zstd_with_crash_recovery() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-flaky");
    let marker = tmp.path().join("flaky.flag");
    let ini_text = format!(
        "[External compressor:lolz]\nunpackcmd = mock-flaky --mode stdio --fail-once {} <stdin> <stdout>\n",
        marker.display()
    );
    let ini = ArcIni::parse(&ini_text).unwrap();

    let original: Vec<u8> = (0usize..64 * 1024).map(|i| ((i * 29) & 0xFF) as u8).collect();
    // Compression order: lz4 -> lolz (XOR 0x5A) -> zstd
    let s1 = encode_lz4(&original).unwrap();
    let s2: Vec<u8> = s1.iter().map(|b| b ^ 0x5A).collect();
    let packed = encode_zstd(&s2);

    let method = parse_method_chain("lz4+lolz+zstd", Some(&ini)).unwrap();
    let shim_cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(5),
        max_retries: 2,
        ..ShimConfig::default()
    };
    let engine = PipelineEngine::new(PipelineConfig::new(32 * 1024 * 1024, shim_cfg));

    let mut out = Vec::new();
    let stats = engine
        .decompress_solid_block(&method, &mut Cursor::new(&packed), &mut out)
        .expect("hybrid pipeline crash recovery");
    assert!(marker.exists());
    assert_eq!(stats.output_bytes, original.len() as u64);
    assert_eq!(out, original);
}

#[test]
fn srep_unsupported_mode_falls_back_to_external_srep_shim() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-srep");
    let ini = ArcIni::parse(
        r"
[External compressor:srep]
unpackcmd = mock-srep --mode stdio <stdin> <stdout>
",
    )
    .unwrap();

    // Runtime UnsupportedMode trigger: valid header with SREP_FLAG_FUTURE_LZ_VM, XOR-encoded by mock-srep!
    let hdr = SrepHeader {
        version: 3,
        flags: SREP_FLAG_FUTURE_LZ_VM,
        base_len: 32,
        chunk_size: 65536,
    };
    let raw_bytes = hdr.to_bytes();
    let expected_decoded: Vec<u8> = raw_bytes.iter().map(|b| b ^ 0x5A).collect();

    // Method does NOT specify `m5f`, so DAG tries native SREP first, sees UnsupportedMode,
    // and dynamically falls back to the configured external `srep` shim!
    let method = parse_method_chain("srep", Some(&ini)).unwrap();
    let shim_cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(5),
        ..ShimConfig::default()
    };
    let engine = PipelineEngine::new(PipelineConfig::new(16 * 1024 * 1024, shim_cfg));

    let mut out = Vec::new();
    let stats = engine
        .decompress_solid_block(&method, &mut Cursor::new(&raw_bytes), &mut out)
        .expect("runtime SREP fallback to external shim");
    assert_eq!(stats.output_bytes, expected_decoded.len() as u64);
    assert_eq!(out, expected_decoded);
}

#[test]
fn bounded_ring_backpressure_and_max_ram_spill_fallback() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-xor");
    let ini = ArcIni::parse(
        r"
[External compressor:xtool]
unpackcmd = mock-xor --mode stdio <stdin> <stdout>
",
    )
    .unwrap();

    // 1.5 MiB payload with tiny 64 KiB `--max-ram` budget -> MUST trigger spill fallback
    let original: Vec<u8> = (0usize..1_500_000).map(|i| ((i * 7) & 0xFF) as u8).collect();
    let s1 = encode_zlib(&original).unwrap();
    let packed: Vec<u8> = s1.iter().map(|b| b ^ 0x5A).collect();

    let method = parse_method_chain("zlib+xtool", Some(&ini)).unwrap();
    let shim_cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(10),
        ..ShimConfig::default()
    };
    let mut cfg = PipelineConfig::new(64 * 1024, shim_cfg);
    cfg.ring_slots = 2;
    cfg.budget = MemoryBudget::new(64 * 1024, Some(tmp.path().to_path_buf()));
    let engine = PipelineEngine::new(cfg);

    let mut out = Vec::new();
    let stats = engine
        .decompress_solid_block(&method, &mut Cursor::new(&packed), &mut out)
        .expect("spill fallback pipeline");
    assert!(
        stats.spill_count > 0,
        "expected spill_count > 0 under 64 KiB max_ram"
    );
    assert_eq!(stats.output_bytes, original.len() as u64);
    assert_eq!(out, original);
}

#[test]
fn order_independent_inline_verification_and_fitgirl_md5_manifest() {
    let ledger = VerificationLedger::new();
    let data = b"GTA VI Asset Stream Verification Payload";

    // Stream file BEFORE its manifest arrives (proves order independence!)
    let mut sink = Vec::new();
    let mut tee = HashTeeWriter::new(&mut sink);
    tee.write_all(data).unwrap();
    let (_, hashes) = tee.finish().unwrap();
    assert_eq!(hashes.size, data.len() as u64);
    ledger.record_file(SafeRelPath::parse("data/game.pak").unwrap(), hashes);

    // Now capture .md5 and .sfv manifests placed in `MD5/` (using `../data/game.pak`)
    let md5_text = format!("{} *..\\data\\game.pak\r\n", hashes.md5_hex());
    let sfv_text = format!("; comment\r\n..\\data\\game.pak {:08x}\r\n", hashes.crc32);
    ledger.record_manifest_bytes(
        SafeRelPath::parse("MD5/check.md5").unwrap(),
        md5_text.into_bytes(),
    );
    ledger.record_manifest_bytes(
        SafeRelPath::parse("MD5/check.sfv").unwrap(),
        sfv_text.into_bytes(),
    );

    let summary = ledger.verify_manifests().unwrap();
    assert_eq!(summary.manifests_found, 2);
    assert_eq!(summary.entries_checked, 2);
    assert!(summary.failures.is_empty(), "{:?}", summary.failures);

    // Inject a corrupted expected MD5 -> must detect mismatch cleanly
    ledger.record_manifest_bytes(
        SafeRelPath::parse("MD5/bad.md5").unwrap(),
        b"00000000000000000000000000000000 *../data/game.pak\n".to_vec(),
    );
    let summary_bad = ledger.verify_manifests().unwrap();
    assert_eq!(summary_bad.failures.len(), 1);

    // Pre-extraction FitGirl MD5 verification test
    let tmp = TempDir::new().unwrap();
    let md5_dir = tmp.path().join("MD5");
    std::fs::create_dir_all(&md5_dir).unwrap();
    std::fs::write(tmp.path().join("fg-01.bin"), b"bin1-ok").unwrap();
    std::fs::write(tmp.path().join("fg-02.bin"), b"corrupt").unwrap();

    let h1 = {
        let mut t = HashTeeWriter::new(std::io::sink());
        t.write_all(b"bin1-ok").unwrap();
        t.finish().unwrap().1.md5_hex()
    };
    let manifest_body = format!(
        "; If you miss selective download files - that's OK\r\n\
         {h1} *..\\fg-01.bin\r\n\
         ffffffffffffffffffffffffffffffff *..\\fg-02.bin\r\n\
         11111111111111111111111111111111 *..\\fg-optional.bin\r\n"
    );
    assert_eq!(parse_md5_manifest(&manifest_body).unwrap().len(), 3);
    let manifest_file = md5_dir.join("fitgirl-bins.md5");
    std::fs::write(&manifest_file, manifest_body).unwrap();

    let report = verify_input_bins(tmp.path(), &manifest_file).unwrap();
    assert_eq!(report.verified, vec!["../fg-01.bin"]);
    assert_eq!(report.missing_optional, vec!["../fg-optional.bin"]);
    assert_eq!(report.mismatched.len(), 1);
    assert!(report.mismatched[0].contains("fg-02.bin"));
}

#[test]
fn executes_native_builtin_filters_and_4x4_wrapper_without_shims() {
    let mut payload = vec![0x90u8; 64 * 1024];
    for pos in (32..64_000).step_by(41) {
        payload[pos] = 0xE8;
        let disp: i32 = -64;
        payload[pos + 1..pos + 5].copy_from_slice(&disp.to_le_bytes());
    }

    // Compression order: exe -> delta:4 -> srep -> 4x4:lz4
    let s_exe = encode_bcj_x86(&payload);
    let _ = DeltaTable {
        start: 0,
        len: 0,
        width: 1,
    };
    let s_delta = encode_delta_stride(&s_exe, 4).unwrap();
    let s_srep = encode_srep3(&s_delta, 32, 256 * 1024);
    let packed = encode_4x4(&s_srep, 16 * 1024, encode_lz4).unwrap();

    // Intentionally pass empty tools_dir=None so any shim call would fail!
    let method = parse_method_chain("exe+delta+srep+4x4:b16k:lz4", None).unwrap();
    let engine = PipelineEngine::new(PipelineConfig::new(32 * 1024 * 1024, ShimConfig::default()));

    let mut out = Vec::new();
    let stats = engine
        .decompress_solid_block(&method, &mut Cursor::new(&packed), &mut out)
        .expect("pure-native exe+delta+srep+4x4:lz4 pipeline");
    assert_eq!(stats.output_bytes, payload.len() as u64);
    assert_eq!(out, payload);
}

struct RecObs(std::sync::Mutex<Vec<VerifyEventEntry>>);
impl UnpackObserver for RecObs {
    fn on_verify_entry(&self, entry: VerifyEventEntry) {
        self.0.lock().unwrap().push(entry);
    }
}

#[test]
fn selective_optional_classification_and_skip_verification() {
    assert_eq!(classify_bin_filename("fg-01.bin"), BinCategory::Core);
    assert_eq!(
        classify_bin_filename("fg-selective-english.bin"),
        BinCategory::Selective
    );
    assert_eq!(
        classify_bin_filename("fg-optional-4k-videos.bin"),
        BinCategory::Optional
    );

    let tmp = TempDir::new().unwrap();
    let in_dir = tmp.path().join("repack");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(in_dir.join("MD5")).unwrap();

    let core_payload = b"core-game-data".to_vec();
    let mut b_core = ArchiveBuilder::new();
    b_core.add_solid_block(SolidBlockSpec {
        compressor: "storing".to_owned(),
        payload: core_payload.clone(),
        files: vec![BuilderFile {
            path: SafeRelPath::parse("core.dat").unwrap(),
            orig_size: core_payload.len() as u64,
            mtime: 1,
            is_dir: false,
            crc32: crc32fast::hash(&core_payload),
        }],
    });
    let core_bin = b_core.build();
    std::fs::write(in_dir.join("fg-01.bin"), &core_bin).unwrap();

    let mut b_opt = ArchiveBuilder::new();
    b_opt.add_solid_block(SolidBlockSpec {
        compressor: "storing".to_owned(),
        payload: b"bonus".to_vec(),
        files: vec![BuilderFile {
            path: SafeRelPath::parse("bonus.dat").unwrap(),
            orig_size: 5,
            mtime: 1,
            is_dir: false,
            crc32: crc32fast::hash(b"bonus"),
        }],
    });
    std::fs::write(in_dir.join("fg-optional-bonus.bin"), b_opt.build()).unwrap();

    let core_md5 = {
        let mut t = HashTeeWriter::new(std::io::sink());
        t.write_all(&core_bin).unwrap();
        t.finish().unwrap().1.md5_hex()
    };
    std::fs::write(
        in_dir.join("MD5/fitgirl-bins.md5"),
        format!(
            "{core_md5} *..\\fg-01.bin\r\n00000000000000000000000000000000 *..\\fg-selective-french.bin\r\n"
        ),
    )
    .unwrap();

    let inspected = inspect_repack_dir(&in_dir, None, None, Some(&out_dir)).unwrap();
    assert_eq!(inspected.archives.len(), 2);
    assert_eq!(inspected.archives[0].category, BinCategory::Core);
    assert_eq!(inspected.archives[1].category, BinCategory::Optional);

    let obs = RecObs(std::sync::Mutex::new(Vec::new()));

    let report = run_unpack_session(
        &UnpackOptions {
            input_path: in_dir,
            out_dir: out_dir.clone(),
            arc_ini: None,
            tools_dir: None,
            auto_bootstrap: false,
            selected_bins: None,
            skip_optional: true,
            max_ram_bytes: 16 * 1024 * 1024,
            jobs: 1,
            shim_jobs: 1,
            verify: true,
            cancel: CancellationToken::new(),
        },
        &obs,
    )
    .unwrap();

    assert_eq!(report.archives_processed, 1);
    assert_eq!(report.pre_verified_bins, 1);
    assert_eq!(report.pre_skipped_optional, 1);
    assert!(out_dir.join("core.dat").is_file());
    assert!(!out_dir.join("bonus.dat").exists());
    let events = obs.0.lock().unwrap();
    assert!(events
        .iter()
        .any(|e| e.status == VerifyStatus::SkippedOptional));
}

#[test]
fn bootstrap_cache_and_tool_collection_work_cleanly() {
    let tmp = TempDir::new().unwrap();
    let staging = tmp.path().join("staging");
    let out = tmp.path().join("tools");
    std::fs::create_dir_all(staging.join("sub")).unwrap();
    std::fs::write(staging.join("arc.ini"), b"[External compressor:lolz]\n").unwrap();
    std::fs::write(staging.join("sub/xtool.exe"), b"MZ").unwrap();
    std::fs::write(staging.join("sub/zlib.xtl"), b"XTL").unwrap();
    std::fs::write(staging.join("sub/notes.txt"), b"skip").unwrap();

    let summary = collect_bootstrap_tools(&staging, &out).unwrap();
    assert!(summary.has_arc_ini);
    assert_eq!(summary.copied_files, vec!["arc.ini", "xtool.exe", "zlib.xtl"]);

    let setup_fake = tmp.path().join("setup.exe");
    std::fs::write(&setup_fake, b"MZ-setup").unwrap();
    let cache_dir = cache_dir_for_setup(&setup_fake).unwrap();
    assert!(cache_dir.to_string_lossy().contains("tools"));

    // Verify pre-cancelled session exits immediately with zero output files written.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = run_unpack_session(
        &UnpackOptions {
            input_path: tmp.path().join("nonexistent"),
            out_dir: tmp.path().join("out"),
            arc_ini: None,
            tools_dir: None,
            auto_bootstrap: false,
            selected_bins: None,
            skip_optional: false,
            max_ram_bytes: 1024 * 1024,
            jobs: 1,
            shim_jobs: 1,
            verify: false,
            cancel,
        },
        &NullObserver,
    )
    .unwrap_err();
    assert!(err.contains("cancelled"));
}
