#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
DIST_DIR="${REPO_ROOT}/dist"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/fg-unpack-dmg.XXXXXX")"
VOL_NAME="FG Unpack"
VOL_PATH="/Volumes/${VOL_NAME}"

# Clear empty APPLE_SIGNING_IDENTITY="" passed by CI when secrets are unset so tauri-bundler ad-hoc signs cleanly.
if [[ -z "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  unset APPLE_SIGNING_IDENTITY || true
fi

cleanup() {
  if [[ -n "${ATTACHED_VOL:-}" ]]; then
    hdiutil detach "${ATTACHED_VOL}" -force >/dev/null 2>&1 || true
  fi
  if [[ -n "${VERIFY_MNT:-}" ]]; then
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

echo "==> Checking icon & Retina DMG background assets"
if [[ ! -f "${REPO_ROOT}/packaging/assets/volume-icon.icns" || ! -f "${REPO_ROOT}/packaging/assets/dmg-bg.tiff" ]]; then
  if command -v python3 >/dev/null 2>&1 && python3 -c "import PIL" >/dev/null 2>&1; then
    python3 "${REPO_ROOT}/packaging/assets/generate_assets.py"
  fi
fi

if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
  echo "==> Building fg-unpack CLI (${TARGET_SUBDIR})"
  cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release "${TARGET_FLAG[@]}" --package cli --bin fg-unpack

  echo "==> Building desktop frontend & FG Unpack.app"
  pushd "${REPO_ROOT}/apps/desktop" >/dev/null
  if [[ ! -d node_modules ]]; then
    npm ci --no-audit --no-fund
  fi
  npm run typecheck
  npm run build
  npx tauri build "${TARGET_FLAG[@]}" --bundles app
  popd >/dev/null
fi

CLI_BIN="${REPO_ROOT}/target/${TARGET_SUBDIR}/fg-unpack"
if [[ ! -x "${CLI_BIN}" ]]; then
  echo "error: built CLI binary not found at ${CLI_BIN}" >&2
  exit 1
fi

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

# Guarantee embedded app icon + CLI binary inside FG Unpack.app and strip Finder detritus before codesign
APP_ICNS="${REPO_ROOT}/packaging/assets/icon.icns"
if [[ -f "${APP_ICNS}" ]]; then
  cp "${APP_ICNS}" "${STAGED_APP}/Contents/Resources/icon.icns"
fi
cp "${CLI_BIN}" "${STAGED_APP}/Contents/MacOS/fg-unpack"
chmod 755 "${STAGED_APP}/Contents/MacOS/fg-unpack" "${STAGED_APP}/Contents/MacOS/fg-unpack-gui"
xattr -cr "${STAGED_APP}" 2>/dev/null || true

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  echo "==> Signing FG Unpack.app with Developer ID (${APPLE_SIGNING_IDENTITY})"
  codesign --force --deep --options runtime --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${STAGED_APP}"
else
  echo "==> Applying ad-hoc signature to FG Unpack.app"
  codesign --force --deep --sign - "${STAGED_APP}"
fi

ln -s /Applications "${STAGE_DIR}/Applications"

BG_TIFF="${REPO_ROOT}/packaging/assets/dmg-bg.tiff"
BG_PNG="${REPO_ROOT}/packaging/assets/dmg-bg.png"
if [[ -f "${BG_TIFF}" ]]; then
  BG_SRC="${BG_TIFF}"
  BG_FILE="dmg-bg.tiff"
elif [[ -f "${BG_PNG}" ]]; then
  BG_SRC="${BG_PNG}"
  BG_FILE="dmg-bg.png"
else
  echo "error: DMG background image not found under ${REPO_ROOT}/packaging/assets/" >&2
  exit 1
fi

VOL_ICNS="${REPO_ROOT}/packaging/assets/volume-icon.icns"
if [[ ! -f "${VOL_ICNS}" ]]; then
  VOL_ICNS="${APP_ICNS}"
fi

OUT_DMG="${DIST_DIR}/fg-unpack-${VERSION}-macos-${ARCH_LABEL}.dmg"
rm -f "${OUT_DMG}"

# Detach any previously mounted "/Volumes/FG Unpack" so Finder resolves the exact new disk
if [[ -d "${VOL_PATH}" ]]; then
  hdiutil detach "${VOL_PATH}" -force >/dev/null 2>&1 || true
fi

if command -v create-dmg >/dev/null 2>&1; then
  echo "==> Packaging DMG with create-dmg"
  create-dmg \
    --volname "${VOL_NAME}" \
    --volicon "${VOL_ICNS}" \
    --background "${BG_SRC}" \
    --window-pos 200 120 \
    --window-size 660 428 \
    --icon-size 104 \
    --text-size 12 \
    --icon "FG Unpack.app" 170 195 \
    --hide-extension "FG Unpack.app" \
    --app-drop-link 490 195 \
    --no-internet-enable \
    "${OUT_DMG}" \
    "${STAGED_APP}"
else
  echo "==> Packaging DMG with native hdiutil + Finder layout"
  RW_DMG="${WORK_DIR}/fg-unpack-rw.dmg"
  hdiutil create \
    -volname "${VOL_NAME}" \
    -srcfolder "${STAGE_DIR}" \
    -ov \
    -format UDRW \
    -fs HFS+ \
    -size 64m \
    "${RW_DMG}" >/dev/null

  # Mount at standard /Volumes/FG Unpack so Finder AppleScript can address disk "FG Unpack"
  hdiutil attach "${RW_DMG}" -readwrite -noverify -noautoopen >/dev/null
  ATTACHED_VOL="${VOL_PATH}"
  if [[ ! -d "${ATTACHED_VOL}" ]]; then
    echo "error: expected mounted volume at ${ATTACHED_VOL}" >&2
    exit 1
  fi

  # Copy hidden background & stamp custom volume drive icon onto the mounted HFS+ volume
  mkdir -p "${ATTACHED_VOL}/.background"
  cp "${BG_SRC}" "${ATTACHED_VOL}/.background/${BG_FILE}"
  if [[ -f "${VOL_ICNS}" ]]; then
    cp "${VOL_ICNS}" "${ATTACHED_VOL}/.VolumeIcon.icns"
    if [[ -x /usr/bin/SetFile ]]; then
      /usr/bin/SetFile -a C "${ATTACHED_VOL}" || true
    fi
  fi
  /usr/bin/chflags -R hidden "${ATTACHED_VOL}/.background" "${ATTACHED_VOL}/.VolumeIcon.icns" 2>/dev/null || true

  GUI_SESSION="$(launchctl managername 2>/dev/null || true)"
  if [[ "${GUI_SESSION}" == "Aqua" ]]; then
    echo "==> Applying Finder DMG background, window bounds, and hidden metadata coordinates"
    osascript <<EOF >/dev/null
tell application "Finder"
  tell disk "${VOL_NAME}"
    open
    delay 0.6
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set the bounds of container window to {200, 120, 860, 548}
    set viewOptions to the icon view options of container window
    set arrangement of viewOptions to not arranged
    set icon size of viewOptions to 104
    set text size of viewOptions to 12
    set background picture of viewOptions to (POSIX file "${ATTACHED_VOL}/.background/${BG_FILE}")
    set position of item "FG Unpack.app" of container window to {170, 195}
    set position of item "Applications" of container window to {490, 195}
    try
      set position of item ".background" of container window to {520, 620}
    end try
    try
      set position of item ".VolumeIcon.icns" of container window to {520, 700}
    end try
    try
      set position of item ".fseventsd" of container window to {520, 780}
    end try
    try
      set position of item ".DS_Store" of container window to {520, 860}
    end try
    try
      set position of item ".Trashes" of container window to {520, 940}
    end try
    close
    open
    update without registering applications
    delay 1.0
    close
  end tell
end tell
EOF
    if [[ ! -s "${ATTACHED_VOL}/.DS_Store" ]]; then
      echo "error: Finder failed to write .DS_Store layout to ${ATTACHED_VOL}" >&2
      exit 1
    fi
  fi

  # Re-apply custom volume icon after Finder layout so HFS+ 'C' bit and .VolumeIcon.icns are guaranteed preserved
  if [[ -f "${VOL_ICNS}" ]] && command -v swift >/dev/null 2>&1; then
    swift -e '
      import AppKit
      let args = CommandLine.arguments
      guard let img = NSImage(contentsOfFile: args[1]) else { exit(1) }
      if !NSWorkspace.shared.setIcon(img, forFile: args[2], options: []) { exit(2) }
    ' "${VOL_ICNS}" "${ATTACHED_VOL}"
    /usr/bin/chflags hidden "${ATTACHED_VOL}/.VolumeIcon.icns" 2>/dev/null || true
  fi

  rm -rf "${ATTACHED_VOL}/.fseventsd" "${ATTACHED_VOL}/.Trashes" 2>/dev/null || true
  sync
  hdiutil detach "${ATTACHED_VOL}" >/dev/null
  unset ATTACHED_VOL

  hdiutil convert "${RW_DMG}" -format UDZO -imagekey zlib-level=9 -o "${OUT_DMG}" >/dev/null
fi

# Stamp custom volume drive icon onto the .dmg file itself in Finder
if [[ -f "${VOL_ICNS}" ]] && command -v swift >/dev/null 2>&1; then
  swift -e '
    import AppKit
    let args = CommandLine.arguments
    if let img = NSImage(contentsOfFile: args[1]) {
      _ = NSWorkspace.shared.setIcon(img, forFile: args[2], options: [])
    }
  ' "${VOL_ICNS}" "${OUT_DMG}" >/dev/null 2>&1 || true
fi

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  codesign --force --timestamp --sign "${APPLE_SIGNING_IDENTITY}" "${OUT_DMG}"
fi

echo "==> Verifying generated DMG contents, signatures, and custom icons"
VERIFY_MNT="${WORK_DIR}/verify"
mkdir -p "${VERIFY_MNT}"
hdiutil attach "${OUT_DMG}" -readonly -nobrowse -noautoopen -mountpoint "${VERIFY_MNT}" >/dev/null

test -x "${VERIFY_MNT}/FG Unpack.app/Contents/MacOS/fg-unpack-gui"
test -x "${VERIFY_MNT}/FG Unpack.app/Contents/MacOS/fg-unpack"
test -f "${VERIFY_MNT}/FG Unpack.app/Contents/Resources/icon.icns"
test -L "${VERIFY_MNT}/Applications"
test -f "${VERIFY_MNT}/.background/${BG_FILE}"
test -f "${VERIFY_MNT}/.VolumeIcon.icns"
if [[ "${GUI_SESSION:-}" == "Aqua" ]]; then
  test -s "${VERIFY_MNT}/.DS_Store"
fi
if [[ -x /usr/bin/GetFileInfo ]]; then
  VOL_ATTRS="$(/usr/bin/GetFileInfo -a "${VERIFY_MNT}")"
  if [[ "${VOL_ATTRS}" != *C* ]]; then
    echo "error: custom volume icon attribute 'C' missing on DMG root (${VOL_ATTRS})" >&2
    exit 1
  fi
fi
codesign --verify --deep --strict "${VERIFY_MNT}/FG Unpack.app"

hdiutil detach "${VERIFY_MNT}" >/dev/null
unset VERIFY_MNT

echo "==> Verified macOS installer: ${OUT_DMG}"
ls -lh "${OUT_DMG}"
