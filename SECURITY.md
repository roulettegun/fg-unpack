# Security Policy

## Architectural Guarantees

`fg-unpack` treats `.bin` (FreeArc) archive metadata, embedded file tables, `arc.ini` configurations, and repack manifests as untrusted inputs:

1. **Path Traversal (Zip-Slip) Prevention**
   - Every archive entry path is normalized into `SafeRelPath` inside `crates/arc-parser`.
   - Entries containing `..` segments, leading slashes, Windows drive prefixes, NUL bytes, or unsafe symlinks are rejected cleanly with `Err(...)` before any filesystem write occurs.

2. **Bounds Checks and Memory Safety**
   - `#![forbid(unsafe_code)]` is enforced on `arc-parser`, `codecs-native`, `codecs-shim`, `pipeline`, `cli`, and `apps/desktop/src-tauri`.
   - Platform-specific OS syscalls (`F_PREALLOCATE`, `posix_fallocate`, `sysctl`, QoS, POSIX process-group control) are isolated inside `crates/sys-os` with documented `// SAFETY:` invariants.
   - All VLQ integer decoding, footer offsets, and metadata sizes use `checked_add`/`checked_mul` arithmetic and explicit allocation caps to prevent OOM panics on corrupted headers.
   - Solid-block pipelines enforce `--max-ram` using bounded lock-free ring buffers and temporary spill files rather than unbounded heap buffering.

3. **Shell-Free Subprocess Execution & Isolation**
   - External Windows codec stages (`lolz`, `xtool`, `rz`, `dispack070`, etc.) and `innoextract` are always spawned via `std::process::Command` argument vectors with zero shell interpolation (`sh -c` and `cmd /c` are never invoked).
   - Wine workers run inside an isolated `WINEPREFIX` (`fg-unpack` cache directory), allowing cooperative cancellation (`killpg` + `wineserver -k`) to terminate child trees cleanly without touching unrelated Wine prefixes.

4. **Atomic Cleanup**
   - Pre-allocated output files use an RAII `PreallocatedFileGuard` that unlinks incomplete files if extraction is cancelled or aborted due to error.

## Reporting a Vulnerability

If you discover a security vulnerability (parser panic/OOM, path traversal, or unsafe subprocess handling), please open a private GitHub Security Advisory on this repository with a minimal reproduction case rather than disclosing it in a public issue.
