#![forbid(unsafe_code)]
//! Offline compiled mock worker binary simulating closed-source external shims for integration tests.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut mode = "stdio".to_owned();
    let mut in_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut fail_once_path: Option<PathBuf> = None;
    let mut sleep_ms: u64 = 0;
    let mut slow_chunk_ms: u64 = 0;
    let mut corrupt_stderr = false;
    let mut xor_key: u8 = 0x5A;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode.clone_from(&args[i + 1]);
                i += 2;
            }
            "--in" if i + 1 < args.len() => {
                in_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--fail-once" if i + 1 < args.len() => {
                fail_once_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--sleep-ms" if i + 1 < args.len() => {
                sleep_ms = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--slow-chunk-ms" if i + 1 < args.len() => {
                slow_chunk_ms = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--xor" if i + 1 < args.len() => {
                xor_key = args[i + 1].parse().unwrap_or(0x5A);
                i += 2;
            }
            "--corrupt-stderr" => {
                corrupt_stderr = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    if let Some(marker) = fail_once_path {
        if OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .is_ok()
        {
            eprintln!("mock-shim simulated transient crash on first attempt");
            std::process::exit(42);
        }
    }

    if sleep_ms > 0 {
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }

    if corrupt_stderr {
        let noisy = vec![b'E'; 160 * 1024];
        let mut err = io::stderr().lock();
        let _ = err.write_all(&noisy);
        let _ = err.write_all(b"\n");
        let _ = err.flush();
    }

    let mut reader: Box<dyn Read> = if mode == "file" {
        let p = in_path.expect("missing --in for file mode");
        Box::new(File::open(p).expect("open --in"))
    } else {
        Box::new(io::stdin().lock())
    };

    let mut writer: Box<dyn Write> = if mode == "file" {
        let p = out_path.expect("missing --out for file mode");
        Box::new(File::create(p).expect("create --out"))
    } else {
        Box::new(io::stdout().lock())
    };

    let mut buf = [0u8; 4096];
    loop {
        let n = reader.read(&mut buf).expect("read input");
        if n == 0 {
            break;
        }
        for b in &mut buf[..n] {
            *b ^= xor_key;
        }
        writer.write_all(&buf[..n]).expect("write output");
        if slow_chunk_ms > 0 {
            let _ = writer.flush();
            std::thread::sleep(Duration::from_millis(slow_chunk_ms));
        }
    }
    writer.flush().expect("flush output");
}
