#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
DIST_DIR="${REPO_ROOT}/dist"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/fg-unpack-dmg.XXXXXX")"

cleanup() {
  if [[ -n "${MOUNT_POINT:-}" ]] && mount | grep -Fq "on ${MOUNT_POINT} "; then
    hdiutil detach "${MOUNT_POINT}" -force >/dev/null 2>&1 || true
  fi
  if [[ -n "${VERIFY_MNT:-}" ]] && mount | grep -Fq "on ${VERIFY_MNT} "; then
    hdiutil detach "${VERIFY_MNT}" -force >/dev/null 2>&1 || true
  fi
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

VERSION="$(grep -E '^version\s*=' "${REPO_ROOT}/Cargo.toml" | head -n 1 | sed -E 's/.*"([^"]+)".*/\1/')"
ARCH="$(uname -m)"
if [[ "${ARCH}" == "arm64" ]]; then
  ARCH_LABEL="arm64"
else
  ARCH_LABEL="${ARCH}"
fi

TARGET_TRIPLE="${TAURI_TARGET:-}"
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

echo "==> Building desktop frontend & FG Unpack.app"
pushd "${REPO_ROOT}/apps/desktop" >/dev/null
if [[ ! -d node_modules ]]; then
  npm ci --no-audit --no-fund
fi
npm run typecheck
npm run build
npx tauri build "${TARGET_FLAG[@]}" --bundles app
popd >/dev/null

APP_BUNDLE_CANDIDATES=(
  "${REPO_ROOT}/target/${TARGET_SUBDIR}/bundle/macos/FG Unpack.app"
  "${REPO_ROOT}/apps/desktop/src-tauri/target/${TARGET_SUBDIR}/bundle/macos/FG Unpack.app"
)
APP_BUNDLE=""
for candidate in "${APP_BUNDLE_CANDIDATES[@]}"; do
  if [[ -d "${candidate}" ]]; then
    APP_BUNDLE="${candidate}"
    break
  fi
done

if [[ -z "${APP_BUNDLE}" ]]; then
  echo "error: FG Unpack.app bundle not found in any expected target path:" >&2
  printf '  - %s\n' "${APP_BUNDLE_CANDIDATES[@]}" >&2
  exit 1
fi

echo "==> Staging FG Unpack.app from ${APP_BUNDLE}"
STAGE_DIR="${WORK_DIR}/stage"
mkdir -p "${STAGE_DIR}" "${DIST_DIR}"
ditto "${APP_BUNDLE}" "${STAGE_DIR}/FG Unpack.app"
STAGED_APP="${STAGE_DIR}/FG Unpack.app"

cp "${CLI_BIN}" "${STAGED_APP}/Contents/MacOS/fg-unpack"
chmod 755 "${STAGED_APP}/Contents/MacOS/fg-unpack" "${STAGED_APP}/Contents/MacOS/fg-unpack-gui"

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  echo "==> Signing FG Unpack.app with Developer ID (${APPLE_SIGNING_IDENTITY})"
  codesign --force --deep --options runtime --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${STAGED_APP}"
else
  echo "==> Applying ad-hoc signature to FG Unpack.app"
  codesign --force --deep --sign - "${STAGED_APP}"
fi

ln -s /Applications "${STAGE_DIR}/Applications"

mkdir -p "${STAGE_DIR}/.background"
BG_TIFF="${REPO_ROOT}/packaging/assets/dmg-bg.tiff"
BG_PNG="${REPO_ROOT}/packaging/assets/dmg-bg.png"
if [[ -f "${BG_TIFF}" ]]; then
  cp "${BG_TIFF}" "${STAGE_DIR}/.background/dmg-bg.tiff"
  BG_FILE="dmg-bg.tiff"
elif [[ -f "${BG_PNG}" ]]; then
  cp "${BG_PNG}" "${STAGE_DIR}/.background/dmg-bg.png"
  BG_FILE="dmg-bg.png"
else
  echo "error: DMG background image not found under ${REPO_ROOT}/packaging/assets/" >&2
  exit 1
fi

OUT_DMG="${DIST_DIR}/fg-unpack-${VERSION}-macos-${ARCH_LABEL}.dmg"
rm -f "${OUT_DMG}"

if command -v create-dmg >/dev/null 2>&1; then
  echo "==> Packaging DMG with create-dmg"
  create-dmg \
    --volname "FG Unpack" \
    --volicon "${STAGED_APP}/Contents/Resources/icon.icns" \
    --background "${STAGE_DIR}/.background/${BG_FILE}" \
    --window-pos 200 120 \
    --window-size 660 400 \
    --icon-size 112 \
    --icon "FG Unpack.app" 170 200 \
    --hide-extension "FG Unpack.app" \
    --app-drop-link 490 200 \
    --no-internet-enable \
    "${OUT_DMG}" \
    "${STAGED_APP}"
else
  echo "==> Packaging DMG with native hdiutil"
  RW_DMG="${WORK_DIR}/fg-unpack-rw.dmg"
  hdiutil create \
    -volname "FG Unpack" \
    -srcfolder "${STAGE_DIR}" \
    -ov \
    -format UDRW \
    -fs HFS+ \
    "${RW_DMG}" >/dev/null

  MOUNT_POINT="${WORK_DIR}/mnt"
  mkdir -p "${MOUNT_POINT}"
  hdiutil attach "${RW_DMG}" -readwrite -noverify -noautoopen -mountpoint "${MOUNT_POINT}" >/dev/null

  GUI_SESSION="$(launchctl managername 2>/dev/null || true)"
  if [[ "${GUI_SESSION}" == "Aqua" ]] && [[ -z "${CI:-}" ]]; then
    echo "==> Applying Finder DMG layout via AppleScript"
    osascript >/dev/null 2>&1 <<EOF || true
tell application "Finder"
  tell disk "FG Unpack"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set the bounds of container window to {200, 120, 860, 520}
    set viewOptions to the icon view options of container window
    set arrangement of viewOptions to not arranged
    set icon size of viewOptions to 112
    set background picture of viewOptions to file ".background:${BG_FILE}"
    set position of item "FG Unpack.app" of container window to {170, 200}
    set position of item "Applications" of container window to {490, 200}
    update without registering applications
    delay 1
    close
  end tell
end tell
EOF
  fi

  sync
  hdiutil detach "${MOUNT_POINT}" >/dev/null
  unset MOUNT_POINT

  hdiutil convert "${RW_DMG}" -format UDZO -imagekey zlib-level=9 -o "${OUT_DMG}" >/dev/null
fi

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  codesign --force --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${OUT_DMG}"
fi

echo "==> Verifying generated DMG contents"
VERIFY_MNT="${WORK_DIR}/verify"
mkdir -p "${VERIFY_MNT}"
hdiutil attach "${OUT_DMG}" -readonly -nobrowse -noautoopen -mountpoint "${VERIFY_MNT}" >/dev/null

test -x "${VERIFY_MNT}/FG Unpack.app/Contents/MacOS/fg-unpack-gui"
test -x "${VERIFY_MNT}/FG Unpack.app/Contents/MacOS/fg-unpack"
test -L "${VERIFY_MNT}/Applications"
test -f "${VERIFY_MNT}/.background/${BG_FILE}"
codesign --verify --deep --strict "${VERIFY_MNT}/FG Unpack.app"

hdiutil detach "${VERIFY_MNT}" >/dev/null
unset VERIFY_MNT

echo "==> Verified macOS installer: ${OUT_DMG}"
ls -lh "${OUT_DMG}"
