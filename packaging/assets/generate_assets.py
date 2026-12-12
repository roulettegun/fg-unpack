#!/usr/bin/env python3
"""Deterministic generator for FG Unpack icons (.svg, .png, .ico, .icns) and Retina DMG background."""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
ASSETS_DIR = ROOT / "packaging" / "assets"
TAURI_ICONS_DIR = ROOT / "apps" / "desktop" / "src-tauri" / "icons"

ICON_SVG = """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" fill="none">
  <rect x="64" y="64" width="896" height="896" rx="208" fill="#111318" stroke="#2B303B" stroke-width="14"/>
  <path d="M512 248L744 382V642L512 776L280 642V382L512 248Z" stroke="#E6EBF2" stroke-width="34" stroke-linejoin="round"/>
  <path d="M280 382L512 516L744 382" stroke="#8C95A4" stroke-width="26" stroke-linejoin="round"/>
  <path d="M512 516V776" stroke="#8C95A4" stroke-width="26" stroke-linecap="round"/>
  <path d="M512 316V432M452 380L512 440L572 380" stroke="#2F81F7" stroke-width="34" stroke-linecap="round" stroke-linejoin="round"/>
</svg>
"""


def render_icon(size: int) -> Image.Image:
    """Renders a crisp anti-aliased app icon at `size x size` by 4x supersampling."""
    ss = 4
    w = size * ss
    img = Image.new("RGBA", (w, w), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    pad = int(w * (64 / 1024))
    radius = int(w * (208 / 1024))
    border_w = max(2, int(w * (14 / 1024)))
    draw.rounded_rectangle(
        [pad, pad, w - pad, w - pad],
        radius=radius,
        fill=(17, 19, 24, 255),
        outline=(43, 48, 59, 255),
        width=border_w,
    )

    cx, cy = w / 2.0, w / 2.0
    top = (cx, w * 248 / 1024)
    tr = (w * 744 / 1024, w * 382 / 1024)
    br = (w * 744 / 1024, w * 642 / 1024)
    bot = (cx, w * 776 / 1024)
    bl = (w * 280 / 1024, w * 642 / 1024)
    tl = (w * 280 / 1024, w * 382 / 1024)
    mid = (cx, w * 516 / 1024)

    inner_w = max(2, int(w * (26 / 1024)))
    outer_w = max(3, int(w * (34 / 1024)))

    # Inner wireframe seams
    draw.line([tl, mid, tr], fill=(140, 149, 164, 255), width=inner_w, joint="curve")
    draw.line([mid, bot], fill=(140, 149, 164, 255), width=inner_w)

    # Outer isometric cube hexagon
    pts = [top, tr, br, bot, bl, tl, top]
    draw.line(pts, fill=(230, 235, 242, 255), width=outer_w, joint="curve")
    for p in pts[:-1]:
        r = outer_w / 2.0
        draw.ellipse([p[0] - r, p[1] - r, p[0] + r, p[1] + r], fill=(230, 235, 242, 255))

    # Downward unpack accent arrow inside top face
    ax_top = (cx, w * 314 / 1024)
    ax_tip = (cx, w * 438 / 1024)
    al = (w * 452 / 1024, w * 382 / 1024)
    ar = (w * 572 / 1024, w * 382 / 1024)
    accent = (47, 129, 247, 255)
    draw.line([ax_top, ax_tip], fill=accent, width=outer_w)
    draw.line([al, ax_tip, ar], fill=accent, width=outer_w, joint="curve")
    for p in (ax_top, ax_tip, al, ar):
        r = outer_w / 2.0
        draw.ellipse([p[0] - r, p[1] - r, p[0] + r, p[1] + r], fill=accent)

    return img.resize((size, size), Image.Resampling.LANCZOS)


def render_dmg_background(scale: int) -> Image.Image:
    """Renders 660x400 (@1x) or 1320x800 (@2x) minimalist dark DMG background."""
    w, h = 660 * scale, 400 * scale
    img = Image.new("RGB", (w, h), (14, 16, 20))
    draw = ImageDraw.Draw(img)

    # Subtle centered hairline frame
    pad = 24 * scale
    draw.rounded_rectangle(
        [pad, pad, w - pad, h - pad],
        radius=16 * scale,
        fill=(18, 20, 26),
        outline=(34, 38, 48),
        width=max(1, scale),
    )

    # Subtle horizontal guide arrow centered between (170, 200) and (490, 200)
    y = 200 * scale
    x_start = 266 * scale
    x_end = 394 * scale
    stroke = 4 * scale
    arrow_color = (128, 138, 154)
    draw.line([(x_start, y), (x_end, y)], fill=arrow_color, width=stroke)
    head = 13 * scale
    draw.line(
        [(x_end - head, y - head), (x_end, y), (x_end - head, y + head)],
        fill=arrow_color,
        width=stroke,
        joint="curve",
    )

    # Minimalist header text at top center
    font = load_font(15 * scale)
    label = "Drag FG Unpack into Applications"
    bbox = draw.textbbox((0, 0), label, font=font)
    tw = bbox[2] - bbox[0]
    draw.text(((w - tw) / 2, 54 * scale), label, fill=(148, 156, 170), font=font)

    return img


def load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = [
        "/System/Library/Fonts/SFNS.ttf",
        "/System/Library/Fonts/HelveticaNeue.ttc",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
    ]
    for c in candidates:
        if Path(c).is_file():
            try:
                return ImageFont.truetype(c, size=size)
            except OSError:
                continue
    return ImageFont.load_default()


def build_icns(master_1024: Image.Image, out_icns: Path) -> None:
    iconset = out_icns.parent / "icon.iconset"
    if iconset.exists():
        shutil.rmtree(iconset)
    iconset.mkdir(parents=True)

    specs = [
        (16, "icon_16x16.png"),
        (32, "icon_16x16@2x.png"),
        (32, "icon_32x32.png"),
        (64, "icon_32x32@2x.png"),
        (128, "icon_128x128.png"),
        (256, "icon_128x128@2x.png"),
        (256, "icon_256x256.png"),
        (512, "icon_256x256@2x.png"),
        (512, "icon_512x512.png"),
        (1024, "icon_512x512@2x.png"),
    ]
    for sz, fname in specs:
        resized = master_1024 if sz == 1024 else master_1024.resize((sz, sz), Image.Resampling.LANCZOS)
        resized.save(iconset / fname, format="PNG")

    if shutil.which("iconutil"):
        subprocess.run(
            ["iconutil", "-c", "icns", str(iconset), "-o", str(out_icns)],
            check=True,
        )
    shutil.rmtree(iconset)


def main() -> None:
    ASSETS_DIR.mkdir(parents=True, exist_ok=True)
    TAURI_ICONS_DIR.mkdir(parents=True, exist_ok=True)

    (ASSETS_DIR / "icon.svg").write_text(ICON_SVG, encoding="utf-8")

    master = render_icon(1024)
    master.save(ASSETS_DIR / "icon.png", format="PNG")

    for sz, fname in [
        (32, "32x32.png"),
        (128, "128x128.png"),
        (256, "128x128@2x.png"),
        (512, "icon.png"),
    ]:
        master.resize((sz, sz), Image.Resampling.LANCZOS).save(TAURI_ICONS_DIR / fname, format="PNG")

    # Multi-size .ico for Tauri bundle metadata
    master.save(
        TAURI_ICONS_DIR / "icon.ico",
        format="ICO",
        sizes=[(16, 16), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )

    icns_path = ASSETS_DIR / "icon.icns"
    build_icns(master, icns_path)
    if icns_path.is_file():
        shutil.copy2(icns_path, TAURI_ICONS_DIR / "icon.icns")

    # Retina 1x (660x400) + 2x (1320x800) DMG backgrounds
    bg1 = render_dmg_background(1)
    bg2 = render_dmg_background(2)
    bg1_path = ASSETS_DIR / "dmg-bg.png"
    bg2_path = ASSETS_DIR / "dmg-bg@2x.png"
    bg1.save(bg1_path, format="PNG", dpi=(72, 72))
    bg2.save(bg2_path, format="PNG", dpi=(144, 144))

    if shutil.which("tiffutil"):
        subprocess.run(
            [
                "tiffutil",
                "-cathidpicheck",
                str(bg1_path),
                str(bg2_path),
                "-out",
                str(ASSETS_DIR / "dmg-bg.tiff"),
            ],
            check=True,
        )

    print("Generated icons and Retina DMG assets cleanly.")


if __name__ == "__main__":
    main()
