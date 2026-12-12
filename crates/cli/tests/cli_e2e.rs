//! End-to-end CLI integration tests for `fg-unpack` (`inspect`, `extract --verify`, `doctor`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use arc_parser::{ArchiveBuilder, BuilderFile, SafeRelPath, SolidBlockSpec};
use codecs_native::deflate::{encode_deflate, encode_zlib};
use codecs_native::lz4::encode_lz4;
use codecs_native::srep::encode_srep3;
use pipeline::HashTeeWriter;
use tempfile::TempDir;

fn locate_mock_shim() -> PathBuf {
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
    let status = Command::new("cargo")
        .args(["build", "--quiet", "-p", "codecs-shim", "--bin", "mock-shim"])
        .current_dir(workspace_root)
        .status()
        .expect("build mock-shim");
    assert!(status.success());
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

fn md5_hex(data: &[u8]) -> String {
    let mut tee = HashTeeWriter::new(std::io::sink());
    tee.write_all(data).unwrap();
    tee.finish().unwrap().1.md5_hex()
}

fn build_synthetic_repack_fixture(
    in_dir: &Path,
    asset: &[u8],
    tool_data: &[u8],
) -> Vec<u8> {
    let asset_md5 = md5_hex(asset);
    let asset_crc = crc32fast::hash(asset);
    let md5_manifest = format!("{asset_md5} *..\\data\\asset.bin\r\n").into_bytes();
    let sfv_manifest = format!("..\\data\\asset.bin {asset_crc:08x}\r\n").into_bytes();

    let mut solid1_raw = Vec::new();
    solid1_raw.extend_from_slice(asset);
    solid1_raw.extend_from_slice(&md5_manifest);
    solid1_raw.extend_from_slice(&sfv_manifest);

    let s1 = encode_deflate(&solid1_raw).unwrap();
    let s2 = encode_srep3(&s1, 32, 256 * 1024);
    let fg01_payload = encode_lz4(&s2).unwrap();

    let mut b1 = ArchiveBuilder::new().with_lzma_metadata(true);
    b1.add_solid_block(SolidBlockSpec {
        compressor: "deflate+srep+lz4".to_owned(),
        payload: fg01_payload,
        files: vec![
            BuilderFile {
                path: SafeRelPath::parse("data").unwrap(),
                orig_size: 0,
                mtime: 100,
                is_dir: true,
                crc32: 0,
            },
            BuilderFile {
                path: SafeRelPath::parse("data/asset.bin").unwrap(),
                orig_size: asset.len() as u64,
                mtime: 100,
                is_dir: false,
                crc32: asset_crc,
            },
            BuilderFile {
                path: SafeRelPath::parse("MD5/check.md5").unwrap(),
                orig_size: md5_manifest.len() as u64,
                mtime: 100,
                is_dir: false,
                crc32: crc32fast::hash(&md5_manifest),
            },
            BuilderFile {
                path: SafeRelPath::parse("MD5/check.sfv").unwrap(),
                orig_size: sfv_manifest.len() as u64,
                mtime: 100,
                is_dir: false,
                crc32: crc32fast::hash(&sfv_manifest),
            },
        ],
    });
    let fg01_bytes = b1.build();
    std::fs::write(in_dir.join("fg-01.bin"), &fg01_bytes).unwrap();

    let z1 = encode_zlib(tool_data).unwrap();
    let fg02_payload: Vec<u8> = z1.iter().map(|b| b ^ 0x5A).collect();
    let mut b2 = ArchiveBuilder::new();
    b2.add_solid_block(SolidBlockSpec {
        compressor: "zlib+lolz".to_owned(),
        payload: fg02_payload,
        files: vec![BuilderFile {
            path: SafeRelPath::parse("bin/tool.dat").unwrap(),
            orig_size: tool_data.len() as u64,
            mtime: 101,
            is_dir: false,
            crc32: crc32fast::hash(tool_data),
        }],
    });
    let fg02_bytes = b2.build();
    std::fs::write(in_dir.join("fg-02.bin"), &fg02_bytes).unwrap();

    let bins_md5 = format!(
        "{} *..\\fg-01.bin\r\n{} *..\\fg-02.bin\r\n",
        md5_hex(&fg01_bytes),
        md5_hex(&fg02_bytes)
    );
    std::fs::write(in_dir.join("MD5/fitgirl-bins.md5"), bins_md5).unwrap();
    fg02_bytes
}

#[test]
fn cli_extract_inspect_doctor_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let in_dir = tmp.path().join("repack");
    let out_dir = tmp.path().join("extracted");
    let tools_dir = tmp.path().join("tools");
    std::fs::create_dir_all(in_dir.join("MD5")).unwrap();
    std::fs::create_dir_all(&tools_dir).unwrap();
    stage_mock_tool(&tools_dir, "mock-lolz");

    let arc_ini_path = tmp.path().join("arc.ini");
    std::fs::write(
        &arc_ini_path,
        "[External compressor:lolz]\nunpackcmd = mock-lolz --mode stdio <stdin> <stdout>\n",
    )
    .unwrap();

    let asset: Vec<u8> = (0usize..48_000).map(|i| ((i * 11) & 0xFF) as u8).collect();
    let tool_data = b"Hybrid ARM64 + Shim Extracted Payload!".to_vec();
    let fg02_bytes = build_synthetic_repack_fixture(&in_dir, &asset, &tool_data);

    let fg_unpack_bin = env!("CARGO_BIN_EXE_fg-unpack");

    let doc_out = Command::new(fg_unpack_bin)
        .args(["doctor", "--tools-dir"])
        .arg(&tools_dir)
        .output()
        .unwrap();
    assert!(doc_out.status.success(), "{doc_out:?}");
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    assert!(doc_stdout.contains("fg-unpack doctor report"));
    assert!(doc_stdout.contains("Unified Memory:"));

    let insp_out = Command::new(fg_unpack_bin)
        .args(["inspect"])
        .arg(in_dir.join("fg-02.bin"))
        .arg("--arc-ini")
        .arg(&arc_ini_path)
        .output()
        .unwrap();
    assert!(insp_out.status.success(), "{insp_out:?}");
    assert!(String::from_utf8_lossy(&insp_out.stdout).contains("Shim codecs:   lolz"));

    // Auto-load <tools-dir>/arc.ini without passing --arc-ini explicitly!
    std::fs::copy(&arc_ini_path, tools_dir.join("arc.ini")).unwrap();
    let auto_insp = Command::new(fg_unpack_bin)
        .args(["inspect"])
        .arg(in_dir.join("fg-02.bin"))
        .arg("--tools-dir")
        .arg(&tools_dir)
        .output()
        .unwrap();
    assert!(auto_insp.status.success(), "{auto_insp:?}");
    assert!(String::from_utf8_lossy(&auto_insp.stdout).contains("Shim codecs:   lolz"));

    let ext_out = Command::new(fg_unpack_bin)
        .args(["extract"])
        .arg(&in_dir)
        .arg("--out")
        .arg(&out_dir)
        .arg("--tools-dir")
        .arg(&tools_dir)
        .args(["--max-ram", "0.5", "--jobs", "2", "--shim-jobs", "1", "--verify"])
        .output()
        .unwrap();
    assert!(
        ext_out.status.success(),
        "extract failed: stderr={}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let ext_stdout = String::from_utf8_lossy(&ext_out.stdout);
    assert!(ext_stdout.contains("pre_verified_bins=2"));
    assert!(ext_stdout.contains("inline_verified_entries=2"));
    assert_eq!(std::fs::read(out_dir.join("data/asset.bin")).unwrap(), asset);
    assert_eq!(std::fs::read(out_dir.join("bin/tool.dat")).unwrap(), tool_data);

    let mut corrupt = fg02_bytes;
    corrupt[0] ^= 0xFF;
    std::fs::write(in_dir.join("fg-02.bin"), corrupt).unwrap();
    let bad_out = Command::new(fg_unpack_bin)
        .args(["extract"])
        .arg(&in_dir)
        .arg("--out")
        .arg(tmp.path().join("bad_out"))
        .arg("--verify")
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("pre-extraction MD5 verification failed"));
}

#[test]
fn failed_crc_aborts_and_unlinks_preallocated_output_file() {
    let tmp = TempDir::new().unwrap();
    let in_dir = tmp.path().join("repack");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&in_dir).unwrap();

    let mut b = ArchiveBuilder::new();
    b.add_solid_block(SolidBlockSpec {
        compressor: "storing".to_owned(),
        payload: b"actual-bytes".to_vec(),
        files: vec![BuilderFile {
            path: SafeRelPath::parse("corrupt_target.bin").unwrap(),
            orig_size: 12,
            mtime: 1,
            is_dir: false,
            crc32: 0xDEAD_BEEF, // wrong CRC!
        }],
    });
    std::fs::write(in_dir.join("bad.bin"), b.build()).unwrap();

    let fg_unpack_bin = env!("CARGO_BIN_EXE_fg-unpack");
    let res = Command::new(fg_unpack_bin)
        .args(["extract"])
        .arg(&in_dir)
        .arg("--out")
        .arg(&out_dir)
        .arg("--verify")
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("CRC32 mismatch"));
    assert!(
        !out_dir.join("corrupt_target.bin").exists(),
        "PreallocatedFileGuard must unlink failed output file"
    );
}

#[test]
fn bootstrap_reports_missing_setup_or_innoextract_hint() {
    let tmp = TempDir::new().unwrap();
    let fg_unpack_bin = env!("CARGO_BIN_EXE_fg-unpack");

    // Non-existent setup.exe must return clean error
    let missing_setup = Command::new(fg_unpack_bin)
        .args(["bootstrap"])
        .arg(tmp.path().join("missing_setup.exe"))
        .arg("--out")
        .arg(tmp.path().join("tools"))
        .output()
        .unwrap();
    assert!(!missing_setup.status.success());

    // Fake setup.exe when innoextract is absent must emit OS install hint
    if codecs_shim::detect::find_innoextract_binary().is_none() {
        let fake_setup = tmp.path().join("setup.exe");
        std::fs::write(&fake_setup, b"MZ").unwrap();
        let res = Command::new(fg_unpack_bin)
            .args(["bootstrap"])
            .arg(&fake_setup)
            .arg("--out")
            .arg(tmp.path().join("tools"))
            .output()
            .unwrap();
        assert!(!res.status.success());
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(stderr.contains("innoextract"), "{stderr}");
    }
}
