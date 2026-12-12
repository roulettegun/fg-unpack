#![forbid(unsafe_code)]
//! Throughput and peak RSS benchmark comparing the bounded in-memory ring-buffer DAG
//! pipeline against a disk-piped temp-file baseline (`ISDone.dll` model) on a 256 MiB payload.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use arc_parser::parse_method_chain;
use codecs_native::deflate::{encode_deflate, RawDeflateDecoderStage};
use codecs_native::lz4::{encode_lz4, Lz4Decoder};
use codecs_native::srep::{encode_srep3, SrepDecoder};
use codecs_native::DecoderStage;
use codecs_shim::ShimConfig;
use crc32fast::Hasher;
use pipeline::{PipelineConfig, PipelineEngine};
use tempfile::TempDir;

const PAYLOAD_BYTES: usize = 256 * 1024 * 1024;

struct CrcNullSink {
    hasher: Hasher,
    written: u64,
}

impl CrcNullSink {
    fn new() -> Self {
        Self {
            hasher: Hasher::new(),
            written: 0,
        }
    }

    fn finish(self) -> (u64, u32) {
        (self.written, self.hasher.finalize())
    }
}

impl Write for CrcNullSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.written = self.written.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn generate_synthetic_256mib_payload() -> (Vec<u8>, u32) {
    // 1 MiB semi-compressible pattern repeated 256 times with per-block variation so SREP3,
    // Deflate, and LZ4 all engage realistically.
    let mut block_template = Vec::with_capacity(1024 * 1024);
    for i in 0usize..(1024 * 1024) {
        let byte = if i % 64 < 32 {
            ((i * 13 + (i >> 7)) & 0xFF) as u8
        } else {
            b'A' + ((i / 17) % 26) as u8
        };
        block_template.push(byte);
    }

    let mut payload = Vec::with_capacity(PAYLOAD_BYTES);
    for idx in 0usize..256 {
        let start = payload.len();
        payload.extend_from_slice(&block_template);
        // Inject per-block variance every 16th block so SREP deduplicates across 16 MiB+ ranges.
        payload[start] = (idx & 0xFF) as u8;
        payload[start + 1] = ((idx >> 4) & 0xFF) as u8;
    }
    let crc = crc32fast::hash(&payload);
    (payload, crc)
}

fn run_ring_worker(compressed_path: &Path) -> (u64, u32, f64) {
    let method = parse_method_chain("deflate+srep+lz4", None).expect("valid method");
    let engine = PipelineEngine::new(PipelineConfig::new(
        1024 * 1024 * 1024,
        ShimConfig::default(),
    ));
    let f = File::open(compressed_path).expect("open compressed payload");
    let mut reader = BufReader::with_capacity(4 * 1024 * 1024, f);
    let mut sink = CrcNullSink::new();

    let t0 = Instant::now();
    let stats = engine
        .decompress_solid_block(&method, &mut reader, &mut sink)
        .expect("ring pipeline decode");
    let elapsed = t0.elapsed().as_secs_f64();
    let (written, crc) = sink.finish();
    assert_eq!(written, stats.output_bytes);
    (written, crc, elapsed)
}

fn run_disk_baseline_worker(compressed_path: &Path, work_dir: &Path) -> (u64, u32, f64) {
    // Modeling Windows setup.exe + ISDone.dll temp-file pipeline:
    // stage 1 (lz4) -> temp1.bin -> stage 2 (srep) -> temp2.bin -> stage 3 (deflate) -> sink.
    let temp1 = work_dir.join("stage1_lz4.tmp");
    let temp2 = work_dir.join("stage2_srep.tmp");

    let t0 = Instant::now();

    {
        let mut r = BufReader::with_capacity(256 * 1024, File::open(compressed_path).unwrap());
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(&temp1).unwrap());
        Lz4Decoder.decode(&mut r, &mut w).expect("disk lz4");
        w.flush().unwrap();
    }
    {
        let mut r = BufReader::with_capacity(256 * 1024, File::open(&temp1).unwrap());
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(&temp2).unwrap());
        SrepDecoder::new(512 * 1024 * 1024)
            .decode(&mut r, &mut w)
            .expect("disk srep");
        w.flush().unwrap();
    }
    let mut sink = CrcNullSink::new();
    {
        let mut r = BufReader::with_capacity(256 * 1024, File::open(&temp2).unwrap());
        RawDeflateDecoderStage
            .decode(&mut r, &mut sink)
            .expect("disk deflate");
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let (written, crc) = sink.finish();
    let _ = std::fs::remove_file(&temp1);
    let _ = std::fs::remove_file(&temp2);
    (written, crc, elapsed)
}

fn spawn_timed_worker(exe: &Path, mode: &str, compressed_path: &Path, work_dir: &Path) -> (f64, u64, u32, u64) {
    let out = Command::new("/usr/bin/time")
        .arg("-l")
        .arg(exe)
        .args(["--worker", mode])
        .arg(compressed_path)
        .arg(work_dir)
        .output()
        .expect("spawn /usr/bin/time -l");
    assert!(
        out.status.success(),
        "worker {mode} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let mut written = 0u64;
    let mut crc = 0u32;
    let mut secs = 0.0f64;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("RESULT ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            written = parts[0].parse().unwrap();
            crc = u32::from_str_radix(parts[1], 16).unwrap();
            secs = parts[2].parse().unwrap();
        }
    }

    let mut max_rss_bytes = 0u64;
    for line in stderr.lines() {
        if line.contains("maximum resident set size") {
            if let Some(num) = line.split_whitespace().next() {
                max_rss_bytes = num.parse().unwrap_or(0);
            }
        }
    }
    (secs, written, crc, max_rss_bytes)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() >= 4 && args[0] == "--worker" {
        let mode = args[1].as_str();
        let compressed_path = Path::new(&args[2]);
        let work_dir = Path::new(&args[3]);
        let (written, crc, secs) = match mode {
            "ring" => run_ring_worker(compressed_path),
            "disk" => run_disk_baseline_worker(compressed_path, work_dir),
            other => panic!("unknown worker mode: {other}"),
        };
        println!("RESULT {written} {crc:08x} {secs:.6}");
        return;
    }

    println!("Generating 256 MiB synthetic payload and encoding 3-stage chain (deflate+srep+lz4)...");
    let (payload, expected_crc) = generate_synthetic_256mib_payload();
    let s1 = encode_deflate(&payload).expect("encode deflate");
    let s2 = encode_srep3(&s1, 64, 8 * 1024 * 1024);
    let compressed = encode_lz4(&s2).expect("encode lz4");
    drop(s1);
    drop(s2);
    drop(payload);

    let tmp = TempDir::new().expect("tempdir");
    let compressed_path = tmp.path().join("bench_payload.bin");
    std::fs::write(&compressed_path, &compressed).expect("write compressed fixture");
    println!(
        "Compressed fixture ready: {:.2} MiB -> 256.00 MiB uncompressed (CRC32 {expected_crc:08x})",
        compressed.len() as f64 / (1024.0 * 1024.0)
    );

    let exe = std::env::current_exe().expect("current_exe");

    let (ring_s, ring_bytes, ring_crc, ring_rss) =
        spawn_timed_worker(&exe, "ring", &compressed_path, tmp.path());
    assert_eq!(ring_bytes, PAYLOAD_BYTES as u64);
    assert_eq!(ring_crc, expected_crc);

    let (disk_s, disk_bytes, disk_crc, disk_rss) =
        spawn_timed_worker(&exe, "disk", &compressed_path, tmp.path());
    assert_eq!(disk_bytes, PAYLOAD_BYTES as u64);
    assert_eq!(disk_crc, expected_crc);

    let mb = PAYLOAD_BYTES as f64 / (1024.0 * 1024.0);
    let ring_mbs = mb / ring_s;
    let disk_mbs = mb / disk_s;
    let speedup = disk_s / ring_s;

    println!("\n=== Pipeline Benchmark (256 MiB, 3-stage: deflate+srep+lz4) ===");
    println!(
        "In-Memory Ring-Buffer DAG : {ring_s:6.3} s | {ring_mbs:7.1} MB/s | Peak RSS: {:6.2} MiB",
        ring_rss as f64 / (1024.0 * 1024.0)
    );
    println!(
        "Disk-Piped Temp Baseline  : {disk_s:6.3} s | {disk_mbs:7.1} MB/s | Peak RSS: {:6.2} MiB",
        disk_rss as f64 / (1024.0 * 1024.0)
    );
    println!("Speedup (Ring vs Disk)    : {speedup:.2}x");
}
