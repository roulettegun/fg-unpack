<div align="center">

<img src="packaging/assets/icon.svg" alt="fg-unpack icon" width="72" height="72" />

# fg-unpack

**High-performance native FitGirl Repack (`.bin` / FreeArc) unpacker for macOS and Linux**

[![CI](https://img.shields.io/github/actions/workflow/status/roulettegun/fg-unpack/ci.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/roulettegun/fg-unpack/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/roulettegun/fg-unpack?include_prereleases&style=flat-square&color=2F81F7&label=release)](https://github.com/roulettegun/fg-unpack/releases)
[![License: MIT](https://img.shields.io/github/license/roulettegun/fg-unpack?style=flat-square&color=3FB950)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange?style=flat-square&logo=rust&logoColor=white)](Cargo.toml)
[![Tauri v2](https://img.shields.io/badge/tauri-v2-24C8DB?style=flat-square&logo=tauri&logoColor=white)](apps/desktop/src-tauri/tauri.conf.json)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-14161A?style=flat-square&logo=apple&logoColor=white)](#installation)

<br />

<img src="packaging/assets/preview.svg" alt="FG Unpack Desktop UI" width="720" />

</div>

`fg-unpack` eliminates `ISDone.dll`'s multi-gigabyte disk temp-file thrashing by executing FreeArc solid-block pipelines over bounded, lock-free in-memory ring buffers, running open codecs natively in Rust and isolating closed-source Windows stages inside managed Wine workers.

---

## Features & Native Codecs

![SREP 3.92](https://img.shields.io/badge/SREP%203.92-native%20ARM64%2Fx64-3FB950?style=flat-square)
![LZMA1/2](https://img.shields.io/badge/LZMA%20%2F%20LZMA2-native-3FB950?style=flat-square)
![Zstd](https://img.shields.io/badge/Zstd-native-3FB950?style=flat-square)
![LZ4](https://img.shields.io/badge/LZ4-native-3FB950?style=flat-square)
![Deflate zlib-rs](https://img.shields.io/badge/Deflate%20(zlib--rs)-SIMD%20native-3FB950?style=flat-square)
![Delta / BCJ / 4x4](https://img.shields.io/badge/Delta%20%7C%20BCJ%20%7C%204x4-native-3FB950?style=flat-square)

- **Streaming In-Memory Pipeline**: Runs FreeArc method chains in reverse order over 4 MiB chunked ring buffers tuned to host RAM (`--max-ram` defaults to 45% on <= 8 GiB hosts and 60% above, spilling to disk only when a solid block exceeds the RAM ceiling).
- **Zero-Copy Native Fast Path**: Pure-Rust implementations of `storing`, `lzma`, `lzma2`, `zstd`, `lz4`, `deflate`/`zlib` (`zlib-rs` SIMD), FreeArc `delta`, x86 `exe`/`bcj`, `4x4:<codec>` framing, and SREP 3.92 (`srep`, including `m3f` and `m3yf`).
- **Zero-Stall Cache-Safe Disk I/O**: Offloads file writes and inline MD5/CRC32 hashing onto a bounded async writer thread while applying `fcntl(F_NOCACHE)` (macOS) and `posix_fadvise(POSIX_FADV_DONTNEED)` (Linux) on files >= 4 MiB so large extractions never evict working memory into swap.
- **Selective & Optional `.bin` Manager**: Classifies `fg-01..NN.bin`, `fg-selective-*.bin`, and `fg-optional-*.bin` packs, lets you toggle selective packs, and reports deselected optional archives cleanly as `SKIPPED (optional)` during `MD5/fitgirl-bins.md5` verification.
- **Desktop GUI + Headless CLI**: Ships `FG Unpack.app` (single-screen Tauri v2 dark interface with live throughput sparkline, drag-and-drop, and sleep prevention) alongside the `fg-unpack` CLI inside one bundle.

## Runtime & Shim Isolation

![Wine](https://img.shields.io/badge/Wine-WINEMSYNC%20%2F%20FSYNC-D29922?style=flat-square)
![Rosetta 2](https://img.shields.io/badge/macOS-Rosetta%202-14161A?style=flat-square&logo=apple&logoColor=white)
![Box64](https://img.shields.io/badge/Linux%20ARM64-Box64-14161A?style=flat-square&logo=linux&logoColor=white)
![innoextract](https://img.shields.io/badge/setup.exe-innoextract%20auto--bootstrap-2F81F7?style=flat-square)

- **Warm Persistent `wineserver`**: Keeps an isolated `WINEPREFIX` daemon (`wineserver -p`) warm for the extraction session with `WINEMSYNC=1` (macOS) or `WINEFSYNC=1` / `WINEESYNC=1` (Linux) and `WINEDLLOVERRIDES="mscoree,mshtml="`, terminating cleanly via `wineserver -k` on finish or cancel.
- **Dual-Mode Shim Bridge**: Supports both `<stdin>`/`<stdout>` pipes (2 MiB buffers) and `$$arcpackedfile$$`/`$$arcdatafile$$` temp-file modes with automatic `Z:\` path translation and crash retry recovery.
- **Auto-Bootstrap Cache**: Automatically extracts `arc.ini`, `.exe`, `.dll`, `.ini`, and `.xtl` helper tools from `setup.exe` via `innoextract` into a cached directory keyed by `setup.exe` size and mtime.

## Security & Memory Guarantees

![forbid unsafe](https://img.shields.io/badge/unsafe__code-forbidden%20(6%2F7%20crates)-3FB950?style=flat-square)
![Zip-Slip Guard](https://img.shields.io/badge/path%20traversal-SafeRelPath%20guarded-3FB950?style=flat-square)
![Preallocation](https://img.shields.io/badge/prealloc-F__PREALLOCATE%20%7C%20fallocate-2F81F7?style=flat-square)

- `#![forbid(unsafe_code)]` is enforced on `arc-parser`, `codecs-native`, `codecs-shim`, `pipeline`, `cli`, and `fg-unpack-desktop`; OS syscall wrappers (`F_PREALLOCATE`, `F_NOCACHE`, `posix_fallocate`, `posix_fadvise`, `sysctl`, QoS, process-group signals) are isolated inside `crates/sys-os`.
- `SafeRelPath` rejects `..`, absolute paths, Windows drive prefixes, NUL bytes, and unsafe symlinks before any filesystem write.
- Pre-allocated output files use an RAII `PreallocatedFileGuard` that truncates and unlinks incomplete files if extraction is cancelled or fails CRC32 verification.

## Architecture

```text
+-----------------------------------------------------------------------------+
|  apps/desktop (Tauri v2 GUI)            crates/cli (fg-unpack CLI)          |
|  Single-screen Ready/Extract/Done,      inspect | extract | bootstrap |     |
|  live sparkline & settings drawer       doctor                              |
+--------------------------------------+--------------------------------------+
                                       |
                                       v
+-----------------------------------------------------------------------------+
|  crates/pipeline                                                            |
|  4 MiB Ring Channels | AsyncDemuxWriter | AutoBootstrapCache | HashTee      |
|  MemoryBudget spill fallback | PreallocatedFileGuard | SleepInhibitor       |
+------------------+---------------------------------------+------------------+
                   |                                       |
                   v                                       v
+-----------------------------------+   +-------------------------------------+
|  crates/arc-parser                |   |  crates/codecs-native               |
|  FreeArc footer (ArC\x01), VLQ,   |   |  Pure-Rust DecoderStage traits:     |
|  CRC32, solid blocks, arc.ini,    |   |  SREP 3.92, LZMA1/2, Zstd, LZ4,     |
|  method AST, SafeRelPath guard    |   |  Deflate (zlib-rs), Delta, BCJ, 4x4 |
+-----------------------------------+   +-------------------------------------+
                   |                                       |
                   +-------------------+-------------------+
                                       |
                                       v
+-----------------------------------+   +-------------------------------------+
|  crates/codecs-shim               |   |  crates/sys-os                      |
|  Warm wineserver & WINEPREFIX     |   |  Isolated unsafe OS boundary:       |
|  WINEMSYNC/FSYNC + 2 MiB stdio    |   |  F_PREALLOCATE, F_NOCACHE, QoS      |
|  Case-insensitive tool lookup     |   |  posix_fallocate, fadvise, signals  |
+-----------------------------------+   +-------------------------------------+
```

## Installation

### Prerequisites for Full Repack Support

Open codecs (`lzma`, `srep`, `delta`, `zstd`, `lz4`, `deflate`) run out of the box with zero external dependencies. Repacks compressed with Windows-only tools (`lolz`, `xtool`, `rzs`, `dispack070`) or requiring `setup.exe` auto-extraction need `innoextract` and `wine`:

- **macOS (Homebrew)**:
  ```bash
  brew install innoextract
  brew install --cask wine-stable
  ```
- **Ubuntu / Debian**:
  ```bash
  sudo apt install innoextract wine64
  ```
- **Fedora / Arch**:
  ```bash
  sudo dnf install innoextract wine
  # or
  sudo pacman -S innoextract wine
  ```

### macOS Desktop App (`.dmg`)

![macOS ARM64 & Intel](https://img.shields.io/badge/macOS-ARM64%20%26%20x86__64%20(.dmg)-14161A?style=flat-square&logo=apple&logoColor=white)

1. Download `fg-unpack-<version>-macos-arm64.dmg` (Apple Silicon) or `fg-unpack-<version>-macos-x86_64.dmg` (Intel) from [GitHub Releases](https://github.com/roulettegun/fg-unpack/releases).
2. Drag **FG Unpack.app** into **Applications**.
3. Release artifacts built without an Apple Developer ID certificate are ad-hoc signed. If macOS Gatekeeper blocks the first launch, clear the quarantine attribute on the installed bundle:
   ```bash
   xattr -cr "/Applications/FG Unpack.app"
   ```
4. Optionally symlink the embedded CLI into your `PATH`:
   ```bash
   sudo ln -sf "/Applications/FG Unpack.app/Contents/MacOS/fg-unpack" /usr/local/bin/fg-unpack
   ```

### Linux Desktop & CLI

![Linux Packages](https://img.shields.io/badge/Linux-.AppImage%20%7C%20.deb%20%7C%20.tar.gz-14161A?style=flat-square&logo=linux&logoColor=white)

Download the `.AppImage`, `.deb`, or `fg-unpack-<version>-linux-<arch>.tar.gz` CLI tarball from [GitHub Releases](https://github.com/roulettegun/fg-unpack/releases):

```bash
# Debian / Ubuntu
sudo dpkg -i fg-unpack_*.deb

# AppImage
chmod +x fg-unpack_*.AppImage && ./fg-unpack_*.AppImage
```

## CLI Usage

```bash
# Inspect environment (OS, pre-allocation, Wine/Rosetta 2/Box64, innoextract)
fg-unpack doctor

# Inspect a repack folder or single .bin archive and show native vs shim stages
fg-unpack inspect /path/to/Repack --tools-dir /path/to/tools

# Extract tools from setup.exe manually into a tools directory
fg-unpack bootstrap /path/to/Repack/setup.exe --out ./fg-tools

# Extract all archives with auto-bootstrap and MD5/CRC32 verification
fg-unpack extract /path/to/Repack --out /path/to/Extracted --verify

# Extract core archives while skipping optional/selective .bin packs
fg-unpack extract /path/to/Repack --out /path/to/Extracted --skip-optional --verify
```

## Building from Source & Benchmark

```bash
# Build frontend assets
cd apps/desktop
npm install
npm run typecheck
npm run build
cd ../..

# Run all Rust checks and tests
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Run 256 MiB 3-stage pipeline benchmark (deflate+srep+lz4)
cargo run --release --package pipeline --bin pipeline-bench

# Build standalone macOS .dmg installer (embeds fg-unpack CLI inside FG Unpack.app)
./packaging/macos/build-dmg.sh
```

On Apple Silicon (`pipeline-bench`, 256 MiB 3-stage `deflate+srep+lz4`), the bounded in-memory ring-buffer DAG achieves **1,636.8 MB/s** (`0.156 s`, Peak RSS `163.52 MiB`), a **1.55x** speedup over the disk-piped baseline (`1,057.5 MB/s`, `0.242 s`).

## FAQ

**Why is Wine required for some archives?**  
While FreeArc containers and filters (`srep`, `lzma`, `delta`, `exe`, `4x4`) are open and implemented natively in Rust inside `fg-unpack`, several repack compressors such as `cls-lolz_x64.exe`, `xtool.exe`, `rz.exe`, and vendor decompression libraries like `oo2core_*.dll` are closed-source x86/x64 Windows binaries without public specifications. Rather than bundling or reverse-engineering proprietary binaries, `fg-unpack` executes those isolated decompression stages cleanly through Wine (and Rosetta 2 on Apple Silicon or Box64 on Linux ARM64) using user-supplied or setup-extracted tools.

**Why does `fg-unpack` cap `--max-ram` at 45% on 8 GiB Macs?**  
macOS reserves unified memory for the kernel, window server, and Rosetta 2 / Wine translation buffers. Limiting the pipeline ring-buffer budget to 45% on <= 8 GiB systems and defaulting `--shim-jobs` to `1` prevents swap thrashing when heavy external decompressors like LOLZ run alongside extraction.

## Legal Disclaimer

`fg-unpack` is an independent open-source clean-room FreeArc archive extraction utility. It does **not** contain, bundle, or distribute any copyrighted game data, proprietary Windows executables, `ISDone.dll`, `unarc.dll`, `cls-lolz`, `xtool`, `oo2core_*.dll`, or FitGirl repack assets. Users are solely responsible for ensuring they have the legal right to access and extract any files processed with this tool.
