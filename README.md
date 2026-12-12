# fg-unpack

`fg-unpack` is a cross-platform, native FitGirl Repack (`.bin` / FreeArc) unpacker for **macOS (Apple Silicon & Intel)** and **Linux (x86_64 & ARM64)**.

It eliminates `ISDone.dll`'s multi-gigabyte disk temp-file thrashing by running FreeArc solid-block pipelines through bounded, lock-free in-memory ring buffers, using pure-Rust native codecs whenever possible and isolating closed-source Windows codec stages inside managed Wine workers.

## Features

- **Streaming In-Memory Pipeline**: Executes FreeArc method chains in reverse order over bounded ring buffers tuned to host RAM (`--max-ram` defaults to 45% on <= 8 GiB machines and 60% above, spilling to disk only when a solid block exceeds the RAM budget).
- **100% Native Decoders Where Open**: Pure-Rust implementations of `storing`, `lzma`, `lzma2`, `zstd`, `lz4`, `deflate`/`zlib`, FreeArc `delta`, x86 `exe`/`bcj`, `4x4:<codec>` chunking, and real SREP 3.92 (`srep`) reconstruction.
- **Zero-Friction Tool Bootstrapping**: Automatically extracts `arc.ini`, `.exe`, `.dll`, `.ini`, and `.xtl` helper tools from `setup.exe` via `innoextract` into an isolated cache directory keyed by `setup.exe` size and modification time.
- **Managed Wine / Rosetta 2 / Box64 Shim**: Runs closed-source Windows codecs (`cls-lolz_x64.exe`, `xtool.exe`, `rz`/`razor`, `dispack070`, `oo2core_*.dll`) inside an isolated `WINEPREFIX`, supporting both `<stdin>`/`<stdout>` pipes and `$$arcpackedfile$$`/`$$arcdatafile$$` temp-file modes with automatic `Z:\` path translation and crash recovery.
- **Selective & Optional `.bin` Support**: Automatically classifies `fg-01..NN.bin`, `fg-selective-*.bin`, and `fg-optional-*.bin` archives, allows toggling individual `.bin` packs, and reports deselected optional entries cleanly as `SKIPPED (optional)` during `MD5/fitgirl-bins.md5` verification.
- **Filesystem Pre-Allocation & Safe Cleanup**: Uses `fcntl(F_PREALLOCATE)` on macOS APFS and `posix_fallocate` on Linux ext4/btrfs/xfs, backed by an RAII unlink guard so cancelled or aborted extractions never leak partial multi-GB files.
- **Inline Post-Extraction Verification**: Computes MD5 and CRC32 hashes on output streams while data is hot in memory, validating extracted `.md5`/`.sfv` manifests without a second disk read pass.
- **Desktop GUI + Headless CLI**: Ships both `FG Unpack.app` (Tauri v2 dark interface with native drag-and-drop and live telemetry) and the standalone `fg-unpack` CLI inside one bundle.

## Architecture

```text
+-----------------------------------------------------------------------------+
|  apps/desktop (Tauri v2 GUI)            crates/cli (fg-unpack CLI)          |
|  Drag-and-drop, selective .bin UI,      inspect | extract | bootstrap |     |
|  live telemetry & verify ledger         doctor                              |
+--------------------------------------+--------------------------------------+
                                       |
                                       v
+-----------------------------------------------------------------------------+
|  crates/pipeline                                                            |
|  inspect_repack_dir | AutoBootstrapCache | DAG ring-buffer streaming engine |
|  MemoryBudget spill fallback | PreallocatedFileGuard | HashTeeWriter        |
+------------------+---------------------------------------+------------------+
                   |                                       |
                   v                                       v
+-----------------------------------+   +-------------------------------------+
|  crates/arc-parser                |   |  crates/codecs-native               |
|  FreeArc footer (ArC\x01), VLQ,   |   |  Pure-Rust DecoderStage traits:     |
|  CRC32, solid blocks, arc.ini,    |   |  SREP 3.92, LZMA1/2, Zstd, LZ4,     |
|  method AST, SafeRelPath guard    |   |  Deflate, Delta, BCJ, 4x4           |
+-----------------------------------+   +-------------------------------------+
                   |                                       |
                   +-------------------+-------------------+
                                       |
                                       v
+-----------------------------------+   +-------------------------------------+
|  crates/codecs-shim               |   |  crates/sys-os                      |
|  Wine/Proton subprocess runner    |   |  Isolated unsafe OS boundary:       |
|  Isolated WINEPREFIX & cancel     |   |  macOS F_PREALLOCATE/QoS/Rosetta 2  |
|  Case-insensitive tool lookup     |   |  Linux posix_fallocate/Box64/procfs |
+-----------------------------------+   +-------------------------------------+
```

## Installation

### Prerequisites for Full Repack Support

Open codecs (`lzma`, `srep`, `delta`, `zstd`, `lz4`, `deflate`) run out-of-the-box with zero external dependencies. Repacks compressed with Windows-only tools (`lolz`, `xtool`, `rzs`, `dispack070`) or requiring `setup.exe` auto-extraction need `innoextract` and `wine`:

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

1. Download `fg-unpack-<version>-macos-arm64.dmg` (Apple Silicon) or `fg-unpack-<version>-macos-x86_64.dmg` (Intel) from GitHub Releases.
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

Download the `.AppImage`, `.deb`, or `fg-unpack-<version>-linux-<arch>.tar.gz` CLI tarball from GitHub Releases:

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

## Building from Source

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

# Build standalone macOS .dmg installer (embeds fg-unpack CLI inside FG Unpack.app)
./packaging/macos/build-dmg.sh
```

## FAQ

**Why is Wine required for some archives?**  
While FreeArc containers and filters (`srep`, `lzma`, `delta`, `exe`, `4x4`) are open and implemented natively in Rust inside `fg-unpack`, several repack compressors such as `cls-lolz_x64.exe`, `xtool.exe`, `rz.exe`, and vendor decompression libraries like `oo2core_*.dll` are closed-source x86/x64 Windows binaries without public specifications. Rather than bundling or reverse-engineering proprietary binaries, `fg-unpack` executes those isolated decompression stages cleanly through Wine (and Rosetta 2 on Apple Silicon or Box64 on Linux ARM64) using user-supplied or setup-extracted tools.

**Why does `fg-unpack` cap `--max-ram` at 45% on 8 GiB Macs?**  
macOS reserves unified memory for the kernel, window server, and Rosetta 2 / Wine translation buffers. Limiting the pipeline ring-buffer budget to 45% on <= 8 GiB systems and defaulting `--shim-jobs` to `1` prevents swap thrashing when heavy external decompressors like LOLZ run alongside extraction.

## Legal Disclaimer

`fg-unpack` is an independent open-source clean-room FreeArc archive extraction utility. It does **not** contain, bundle, or distribute any copyrighted game data, proprietary Windows executables, `ISDone.dll`, `unarc.dll`, `cls-lolz`, `xtool`, `oo2core_*.dll`, or FitGirl repack assets. Users are solely responsible for ensuring they have the legal right to access and extract any files processed with this tool.
