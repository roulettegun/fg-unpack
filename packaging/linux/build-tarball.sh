#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
DIST_DIR="${REPO_ROOT}/dist"

VERSION="$(grep -E '^version\s*=' "${REPO_ROOT}/Cargo.toml" | head -n 1 | sed -E 's/.*"([^"]+)".*/\1/')"
ARCH="$(uname -m)"
case "${ARCH}" in
  x86_64|amd64) ARCH_LABEL="x86_64" ;;
  aarch64|arm64) ARCH_LABEL="arm64" ;;
  *) ARCH_LABEL="${ARCH}" ;;
esac

TARGET_TRIPLE="${CARGO_TARGET:-}"
TARGET_FLAG=()
if [[ -n "${TARGET_TRIPLE}" ]]; then
  TARGET_FLAG=(--target "${TARGET_TRIPLE}")
  TARGET_SUBDIR="${TARGET_TRIPLE}/release"
  if [[ "${TARGET_TRIPLE}" == x86_64-* ]]; then
    ARCH_LABEL="x86_64"
  elif [[ "${TARGET_TRIPLE}" == aarch64-* ]]; then
    ARCH_LABEL="arm64"
  fi
else
  TARGET_SUBDIR="release"
fi

echo "==> Building fg-unpack CLI (${TARGET_SUBDIR})"
cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release "${TARGET_FLAG[@]}" --package cli --bin fg-unpack

CLI_BIN="${REPO_ROOT}/target/${TARGET_SUBDIR}/fg-unpack"
if [[ ! -x "${CLI_BIN}" ]]; then
  echo "error: built CLI binary not found at ${CLI_BIN}" >&2
  exit 1
fi

STAGE_NAME="fg-unpack-${VERSION}-linux-${ARCH_LABEL}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/fg-unpack-tar.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT

mkdir -p "${WORK_DIR}/${STAGE_NAME}" "${DIST_DIR}"
cp "${CLI_BIN}" "${WORK_DIR}/${STAGE_NAME}/fg-unpack"
chmod 755 "${WORK_DIR}/${STAGE_NAME}/fg-unpack"
cp "${REPO_ROOT}/LICENSE" "${WORK_DIR}/${STAGE_NAME}/LICENSE" 2>/dev/null || true
cp "${REPO_ROOT}/README.md" "${WORK_DIR}/${STAGE_NAME}/README.md" 2>/dev/null || true

OUT_TAR="${DIST_DIR}/${STAGE_NAME}.tar.gz"
tar -C "${WORK_DIR}" -czf "${OUT_TAR}" "${STAGE_NAME}"
echo "==> Built Linux CLI tarball: ${OUT_TAR}"
ls -lh "${OUT_TAR}"
