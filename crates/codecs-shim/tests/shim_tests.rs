#![forbid(unsafe_code)]
//! Integration and security tests for `codecs-shim` using compiled offline `mock-shim`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_parser::{parse_method_chain, ArcIni, IoMode};
use codecs_native::{DecoderStage, StageError};
use codecs_shim::command::{
    build_command, lookup_builtin_template, macos_to_wine_path, validate_param_token,
};
use codecs_shim::detect::detect_environment;
use codecs_shim::supervisor::{stage_io_mode, CancellationToken, ShimSemaphore};
use codecs_shim::{ShimConfig, ShimDecoderStage, ShimError};
use tempfile::TempDir;

fn stage_mock_tool(dir: &Path, name: &str) -> PathBuf {
    let mock_bin = Path::new(env!("CARGO_BIN_EXE_mock-shim"));
    let dest = dir.join(name);
    std::fs::copy(mock_bin, &dest).expect("copy mock-shim into tools_dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&dest).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&dest, perms).unwrap();
    }
    dest
}

#[test]
fn translates_macos_paths_to_wine_windows_z_drive() {
    let p = Path::new("/var/folders/test/packed_01.tmp");
    assert_eq!(
        macos_to_wine_path(p).unwrap(),
        r"Z:\var\folders\test\packed_01.tmp"
    );
    let spaced = Path::new("/tmp/FitGirl Repack/fg 01.bin");
    assert_eq!(
        macos_to_wine_path(spaced).unwrap(),
        r"Z:\tmp\FitGirl Repack\fg 01.bin"
    );
    assert!(matches!(
        macos_to_wine_path(Path::new("/tmp/bad\0path")),
        Err(ShimError::InvalidCommand(_))
    ));
}

#[test]
fn rejects_command_injection_and_path_traversal() {
    for bad in [
        ";rm -rf /",
        "$(whoami)",
        "`id`",
        "foo|cat",
        "../escape",
        "a&b",
        "\"quote\"",
        "line\nbreak",
    ] {
        assert!(
            matches!(validate_param_token(bad), Err(ShimError::InvalidCommand(_))),
            "expected rejection for {bad:?}"
        );
    }

    let tmp = TempDir::new().unwrap();
    let ini = ArcIni::parse(
        r"
[External compressor:evil]
unpackcmd = mocktool --bad;rm <stdin> <stdout>
",
    )
    .unwrap();
    stage_mock_tool(tmp.path(), "mocktool");
    let chain = parse_method_chain("evil", Some(&ini)).unwrap();
    let err = build_command(
        &chain.stages[0],
        Some(&ini),
        Some(tmp.path()),
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ShimError::InvalidCommand(_)));
}

#[test]
fn windows_exe_command_translates_temp_paths_for_wine() {
    let tmp = TempDir::new().unwrap();
    let fake_exe = tmp.path().join("cls-lolz_x64.exe");
    std::fs::write(&fake_exe, b"MZ").unwrap();
    let fake_wine = Path::new("/usr/bin/true");
    let ini = ArcIni::parse(
        r"
[External compressor:lolz]
unpackcmd = cls-lolz_x64.exe {options} $$arcpackedfile$$ $$arcdatafile$$
",
    )
    .unwrap();
    let chain = parse_method_chain("lolz:dt:d64m", Some(&ini)).unwrap();
    let packed = Path::new("/tmp/in_01.tmp");
    let data = Path::new("/tmp/out_01.tmp");

    let prepared = build_command(
        &chain.stages[0],
        Some(&ini),
        Some(tmp.path()),
        Some(fake_wine),
        Some(packed),
        Some(data),
    )
    .unwrap();

    assert!(prepared.uses_wine);
    assert_eq!(prepared.program, fake_wine);
    assert!(prepared.args[0].starts_with(r"Z:\"));
    assert!(prepared.args[0].ends_with("cls-lolz_x64.exe"));
    assert_eq!(prepared.args[1], "dt:d64m");
    assert_eq!(prepared.args[2], r"Z:\tmp\in_01.tmp");
    assert_eq!(prepared.args[3], r"Z:\tmp\out_01.tmp");
}

#[test]
fn semaphore_enforces_shim_jobs_concurrency_limit() {
    let sem = ShimSemaphore::new(1);
    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));

    std::thread::scope(|scope| {
        for _ in 0..4 {
            let s = Arc::clone(&sem);
            let act = Arc::clone(&active);
            let max_s = Arc::clone(&max_seen);
            scope.spawn(move || {
                let _permit = s.acquire();
                let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(25));
                act.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    assert_eq!(max_seen.load(Ordering::SeqCst), 1);
}

#[test]
fn mock_shim_stdio_with_noisy_stderr_succeeds_without_deadlock() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-stdio");
    let ini = ArcIni::parse(
        r"
[External compressor:xtool]
unpackcmd = mock-stdio --mode stdio --corrupt-stderr <stdin> <stdout>
",
    )
    .unwrap();
    let chain = parse_method_chain("xtool", Some(&ini)).unwrap();
    let cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(10),
        ..ShimConfig::default()
    };

    let original: Vec<u8> = (0usize..256 * 1024).map(|i| (i & 0xFF) as u8).collect();
    let packed: Vec<u8> = original.iter().map(|b| b ^ 0x5A).collect();

    let mut stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
    let mut out = Vec::new();
    let written = stage
        .decode(&mut std::io::Cursor::new(&packed), &mut out)
        .expect("stdio decode with 160 KiB stderr");
    assert_eq!(written, original.len() as u64);
    assert_eq!(out, original);
}

#[test]
fn mock_shim_tempfile_mode_decodes_and_cleans_up() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-file");
    let ini = ArcIni::parse(
        r"
[External compressor:lolz]
unpackcmd = mock-file --mode file --in $$arcpackedfile$$ --out $$arcdatafile$$
",
    )
    .unwrap();
    let chain = parse_method_chain("lolz", Some(&ini)).unwrap();
    let cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(10),
        ..ShimConfig::default()
    };

    let original = b"FitGirl temp-file mode payload verification 1234567890!".to_vec();
    let packed: Vec<u8> = original.iter().map(|b| b ^ 0x5A).collect();

    let mut stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
    let mut out = Vec::new();
    let written = stage
        .decode(&mut std::io::Cursor::new(&packed), &mut out)
        .expect("temp-file decode");
    assert_eq!(written, original.len() as u64);
    assert_eq!(out, original);
}

#[test]
fn mock_shim_crash_recovery_retries_and_succeeds() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-flaky");
    let marker = tmp.path().join("failed_once.flag");
    let ini_text = format!(
        "[External compressor:flaky]\nunpackcmd = mock-flaky --mode stdio --fail-once {} <stdin> <stdout>\n",
        marker.display()
    );
    let ini = ArcIni::parse(&ini_text).unwrap();
    let chain = parse_method_chain("flaky", Some(&ini)).unwrap();
    let cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(5),
        max_retries: 2,
        ..ShimConfig::default()
    };

    let original = b"crash recovery must replay cleanly without corrupt output".to_vec();
    let packed: Vec<u8> = original.iter().map(|b| b ^ 0x5A).collect();
    let stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
    let mut out = Vec::new();
    let written = stage
        .decode_buffered_with_retry(&packed, &mut out)
        .expect("crash recovery should succeed on attempt 2");
    assert!(marker.exists());
    assert_eq!(written, original.len() as u64);
    assert_eq!(out, original);
}

#[test]
fn mock_shim_timeout_kills_and_reaps_child_promptly() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-hang");
    let ini = ArcIni::parse(
        r"
[External compressor:hang]
unpackcmd = mock-hang --mode stdio --sleep-ms 4000 <stdin> <stdout>
",
    )
    .unwrap();
    let chain = parse_method_chain("hang", Some(&ini)).unwrap();
    let cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_millis(150),
        max_retries: 0,
        ..ShimConfig::default()
    };

    let start = Instant::now();
    let stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
    let err = stage
        .decode_buffered_with_retry(b"abc", &mut Vec::new())
        .unwrap_err();
    let elapsed = start.elapsed();
    assert!(matches!(err, StageError::ShimFailure { .. }));
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout watchdog took too long: {elapsed:?}"
    );
}

#[test]
fn missing_tool_and_environment_detection_diagnostics() {
    let tmp = TempDir::new().unwrap();
    let report = detect_environment(Some(tmp.path()), None);
    assert!(!report.missing_tools.is_empty());

    let chain = parse_method_chain("lolz", None).unwrap();
    let err = build_command(&chain.stages[0], None, Some(tmp.path()), None, None, None).unwrap_err();
    assert!(matches!(err, ShimError::MissingTool(msg) if msg.contains("cls-lolz_x64.exe")));
}

#[test]
fn builtin_fitgirl_templates_resolve_without_arc_ini_and_allow_overrides() {
    let tmp = TempDir::new().unwrap();
    let fake_wine = Path::new("/usr/bin/true");
    let packed = Path::new("/tmp/in_02.tmp");
    let data = Path::new("/tmp/out_02.tmp");

    for (codec, exe_name, expected_mode) in [
        ("lolz", "cls-lolz_x64.exe", IoMode::TempFiles),
        ("rzs", "rz.exe", IoMode::TempFiles),
        ("xtool", "xtool.exe", IoMode::Stdio),
        ("dispack070", "dispack070.exe", IoMode::TempFiles),
        ("srep", "srep.exe", IoMode::Stdio),
    ] {
        assert_eq!(lookup_builtin_template(codec).unwrap().io_mode, expected_mode);
        std::fs::write(tmp.path().join(exe_name), b"MZ").unwrap();

        let chain = parse_method_chain(codec, None).unwrap();
        let cfg = ShimConfig {
            tools_dir: Some(tmp.path().to_path_buf()),
            wine_bin: Some(fake_wine.to_path_buf()),
            ..ShimConfig::default()
        };
        assert_eq!(stage_io_mode(&chain.stages[0], &cfg), expected_mode);

        let cmd = build_command(
            &chain.stages[0],
            None,
            Some(tmp.path()),
            Some(fake_wine),
            Some(packed),
            Some(data),
        )
        .unwrap();
        assert!(cmd.uses_wine);
        assert_eq!(cmd.io_mode, expected_mode);
        assert!(cmd.args[0].starts_with(r"Z:\"));
        assert!(cmd.args[0].ends_with(exe_name));
        if expected_mode == IoMode::TempFiles {
            assert!(cmd.args.iter().any(|a| a == r"Z:\tmp\in_02.tmp"));
            assert!(cmd.args.iter().any(|a| a == r"Z:\tmp\out_02.tmp"));
        }
    }

    // arc.ini override must take precedence over built-in template.
    stage_mock_tool(tmp.path(), "custom-rz");
    let ini = ArcIni::parse(
        r"
[External compressor:rzs]
unpackcmd = custom-rz --mode stdio <stdin> <stdout>
",
    )
    .unwrap();
    let chain = parse_method_chain("rzs", Some(&ini)).unwrap();
    let cmd = build_command(&chain.stages[0], Some(&ini), Some(tmp.path()), None, None, None).unwrap();
    assert!(!cmd.uses_wine);
    assert_eq!(cmd.io_mode, IoMode::Stdio);
    assert!(cmd.program.ends_with("custom-rz"));
}

#[test]
fn case_insensitive_lookup_comma_sections_and_suffix_placeholders() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "MockMixedTool");
    let ini = ArcIni::parse(
        r"
[External compressor:magic2, xt3azp]
packedfile = $$arcpackedfile$$.tmp
datafile = $$arcdatafile$$.tmp
unpackcmd = mockmixedtool --mode file --in $$arcpackedfile$$.tmp --out $$arcdatafile$$.tmp
",
    )
    .unwrap();

    for name in ["magic2", "xt3azp"] {
        let chain = parse_method_chain(name, Some(&ini)).unwrap();
        let cfg = ShimConfig {
            tools_dir: Some(tmp.path().to_path_buf()),
            arc_ini: Some(Arc::new(ini.clone())),
            timeout: Duration::from_secs(5),
            ..ShimConfig::default()
        };
        let original = b"case-insensitive & suffix-preserving tempfile payload".to_vec();
        let packed: Vec<u8> = original.iter().map(|b| b ^ 0x5A).collect();
        let stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
        let mut out = Vec::new();
        stage.decode_buffered_with_retry(&packed, &mut out).unwrap();
        assert_eq!(out, original);
    }
}

#[test]
fn cancellation_token_kills_running_shim_subprocess_immediately() {
    let tmp = TempDir::new().unwrap();
    stage_mock_tool(tmp.path(), "mock-sleep");
    let ini = ArcIni::parse(
        r"
[External compressor:sleeper]
unpackcmd = mock-sleep --mode stdio --sleep-ms 10000 <stdin> <stdout>
",
    )
    .unwrap();
    let chain = parse_method_chain("sleeper", Some(&ini)).unwrap();
    let cancel = CancellationToken::new();
    let cfg = ShimConfig {
        tools_dir: Some(tmp.path().to_path_buf()),
        arc_ini: Some(Arc::new(ini)),
        timeout: Duration::from_secs(30),
        max_retries: 2,
        cancel: cancel.clone(),
        ..ShimConfig::default()
    };

    let cancel_trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        cancel_trigger.cancel();
    });

    let started = Instant::now();
    let stage = ShimDecoderStage::new(chain.stages[0].clone(), cfg);
    let err = stage
        .decode_buffered_with_retry(b"abc", &mut Vec::new())
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(err, StageError::ShimFailure { .. }));
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );
}

#[test]
fn wine_env_vars_injects_sync_and_dll_overrides() {
    let prefix = Path::new("/tmp/fg-test-wineprefix");
    let vars: std::collections::BTreeMap<&str, String> =
        codecs_shim::supervisor::wine_env_vars(Some(prefix))
            .into_iter()
            .collect();

    assert_eq!(vars.get("WINEDEBUG").map(String::as_str), Some("-all"));
    assert_eq!(
        vars.get("WINEDLLOVERRIDES").map(String::as_str),
        Some("mscoree,mshtml=")
    );
    assert_eq!(
        vars.get("WINEPREFIX").map(String::as_str),
        Some("/tmp/fg-test-wineprefix")
    );
    #[cfg(target_os = "macos")]
    assert_eq!(vars.get("WINEMSYNC").map(String::as_str), Some("1"));
    #[cfg(target_os = "linux")]
    {
        assert_eq!(vars.get("WINEFSYNC").map(String::as_str), Some("1"));
        assert_eq!(vars.get("WINEESYNC").map(String::as_str), Some("1"));
    }
}
