# Contributing to fg-unpack

Thank you for contributing to `fg-unpack`.

## Workspace Layout

```text
fg-unpack/
├── crates/
│   ├── sys-os/          Cross-platform macOS & Linux OS primitives (sole crate permitting `unsafe`)
│   ├── arc-parser/      Zero-copy FreeArc (.arc/.bin) parser, `arc.ini`, method-chain AST
│   ├── codecs-native/   Pure-Rust decoders (LZMA1/2, Zstd, LZ4, Deflate, SREP 3.92, Delta, BCJ, 4x4)
│   ├── codecs-shim/     Wine + Rosetta 2 / Box64 worker supervisor and stdio/temp-file bridge
│   ├── pipeline/        Bounded-RAM DAG streaming engine, auto-bootstrap cache, inline verification
│   └── cli/             `fg-unpack` command-line binary
├── apps/desktop/        Tauri v2 + TypeScript minimalist desktop application (`fg-unpack-gui`)
└── packaging/           macOS `.dmg` builder, Linux tarball script, programmatic icon/DMG assets
```

## Development Requirements

- Rust `1.88+` (`.cargo/config.toml` configures MSRV-aware dependency resolution)
- Node.js `20+` and `npm` (for `apps/desktop` TypeScript/Vite frontend)
- On Linux: WebKit2GTK and GTK3 development packages required by Tauri v2 (`libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`)

## Mandatory Verification Gates

Every pull request must pass all checks with zero warnings:

```bash
cd apps/desktop
npm install
npm run typecheck
npm run build
cd ../..

cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Coding Standards

- Preserve `#![forbid(unsafe_code)]` on every crate except `crates/sys-os`. Any syscall wrapper added to `sys-os` must include a `// SAFETY:` justification comment.
- Do not include emojis anywhere in CLI output, GUI copy, comments, tests, or documentation.
- Do not shell out via `sh -c`; always pass argument lists directly to `Command::new`.
- Add unit or integration tests for every parser edge case, decoder, and supervisor fix.
