#!/usr/bin/env python3
"""Deterministic generator for FG Unpack app logo, drive volume logo, and Retina DMG background."""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
ASSETS_DIR = ROOT / "packaging" / "assets"
TAURI_ICONS_DIR = ROOT / "apps" / "desktop" / "src-tauri" / "icons"

ICON_SVG = """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" fill="none">
  <rect x="64" y="64" width="896" height="896" rx="208" fill="#111318" stroke="#2F3644" stroke-width="16"/>
  <rect x="82" y="82" width="860" height="860" rx="192" stroke="#1E232E" stroke-width="6"/>
  <path d="M512 236L752 374V650L512 788L272 650V374L512 236Z" fill="#181C24" stroke="#F0F4FA" stroke-width="34" stroke-linejoin="round"/>
  <path d="M272 374L512 512L752 374" stroke="#94A0B4" stroke-width="26" stroke-linejoin="round"/>
  <path d="M512 512V788" stroke="#94A0B4" stroke-width="26" stroke-linecap="round"/>
  <path d="M512 304V430M448 374L512 438L576 374" stroke="#2F81F7" stroke-width="38" stroke-linecap="round" stroke-linejoin="round"/>
</svg>
"""


def draw_cube_emblem(
    draw: ImageDraw.ImageDraw,
    cx: float,
    cy: float,
    radius: float,
    stroke_outer: int,
    stroke_inner: int,
    cube_fill: tuple[int, int, int, int] | None = (24, 28, 36, 255),
    outer_color: tuple[int, int, int, int] = (240, 244, 250, 255),
    seam_color: tuple[int, int, int, int] = (148, 160, 180, 255),
    accent_color: tuple[int, int, int, int] = (47, 129, 247, 255),
) -> None:
    """Draws the geometric FG Unpack isometric archive cube + blue unpack arrow centered at (cx, cy)."""
    dx = radius * 0.866
    dy = radius * 0.50
    top = (cx, cy - radius)
    tr = (cx + dx, cy - dy)
    br = (cx + dx, cy + dy)
    bot = (cx, cy + radius)
    bl = (cx - dx, cy + dy)
    tl = (cx - dx, cy - dy)
    mid = (cx, cy + radius * 0.02)

    if cube_fill is not None:
        draw.polygon([top, tr, br, bot, bl, tl], fill=cube_fill)

    draw.line([tl, mid, tr], fill=seam_color, width=stroke_inner, joint="curve")
    draw.line([mid, bot], fill=seam_color, width=stroke_inner)

    pts = [top, tr, br, bot, bl, tl, top]
    draw.line(pts, fill=outer_color, width=stroke_outer, joint="curve")
    for p in pts[:-1]:
        r = stroke_outer / 2.0
        draw.ellipse([p[0] - r, p[1] - r, p[0] + r, p[1] + r], fill=outer_color)

    ax_top = (cx, cy - radius * 0.72)
    ax_tip = (cx, cy - radius * 0.22)
    wing_x = radius * 0.24
    wing_y = cy - radius * 0.43
    al = (cx - wing_x, wing_y)
    ar = (cx + wing_x, wing_y)
    arrow_w = max(stroke_outer, int(stroke_outer * 1.08))
    draw.line([ax_top, ax_tip], fill=accent_color, width=arrow_w)
    draw.line([al, ax_tip, ar], fill=accent_color, width=arrow_w, joint="curve")
    for p in (ax_top, ax_tip, al, ar):
        r = arrow_w / 2.0
        draw.ellipse([p[0] - r, p[1] - r, p[0] + r, p[1] + r], fill=accent_color)


def render_app_icon(size: int) -> Image.Image:
    """Renders crisp anti-aliased macOS .app squircle logo via 4x supersampling."""
    ss = 4
    w = size * ss
    img = Image.new("RGBA", (w, w), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    pad = int(w * (68 / 1024))
    radius = int(w * (208 / 1024))
    border_w = max(3, int(w * (16 / 1024)))

    # Soft drop shadow inside canvas bounds
    sh_off = int(w * (12 / 1024))
    draw.rounded_rectangle(
        [pad, pad + sh_off, w - pad, w - pad + sh_off],
        radius=radius,
        fill=(0, 0, 0, 90),
    )

    # Dark slate squircle body + subtle metallic inner rim
    draw.rounded_rectangle(
        [pad, pad, w - pad, w - pad],
        radius=radius,
        fill=(17, 19, 25, 255),
        outline=(52, 60, 76, 255),
        width=border_w,
    )
    in_pad = pad + border_w + max(2, int(w * 0.012))
    draw.rounded_rectangle(
        [in_pad, in_pad, w - in_pad, w - in_pad],
        radius=max(8, radius - border_w),
        outline=(30, 35, 46, 255),
        width=max(2, int(w * 0.006)),
    )

    draw_cube_emblem(
        draw,
        cx=w / 2.0,
        cy=w / 2.0,
        radius=w * 0.275,
        stroke_outer=max(4, int(w * (34 / 1024))),
        stroke_inner=max(3, int(w * (25 / 1024))),
    )

    return img.resize((size, size), Image.Resampling.LANCZOS)


def render_volume_icon(size: int) -> Image.Image:
    """Renders a dedicated macOS DMG Volume Drive icon stamped with the FG Unpack logo."""
    ss = 4
    w = size * ss
    img = Image.new("RGBA", (w, w), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    left = int(w * 0.11)
    right = int(w * 0.89)
    top = int(w * 0.14)
    front_top = int(w * 0.73)
    bottom = int(w * 0.87)
    rad = int(w * 0.11)

    # Drop shadow
    sh = int(w * 0.02)
    draw.rounded_rectangle(
        [left, top + sh, right, bottom + sh],
        radius=rad,
        fill=(0, 0, 0, 95),
    )

    # Lower metallic front bezel of the external drive
    draw.rounded_rectangle(
        [left, top + int(w * 0.08), right, bottom],
        radius=rad,
        fill=(30, 35, 44, 255),
        outline=(68, 77, 94, 255),
        width=max(3, int(w * 0.012)),
    )

    # Upper anodized dark-slate drive deck
    draw.rounded_rectangle(
        [left, top, right, front_top + int(w * 0.04)],
        radius=rad,
        fill=(18, 21, 27, 255),
        outline=(78, 88, 108, 255),
        width=max(3, int(w * 0.013)),
    )

    # Front bezel slot + glowing blue activity LED pill
    led_w = int(w * 0.16)
    led_h = max(4, int(w * 0.022))
    led_y = int((front_top + int(w * 0.04) + bottom) / 2) - led_h // 2
    cx = w // 2
    draw.rounded_rectangle(
        [cx - led_w // 2, led_y, cx + led_w // 2, led_y + led_h],
        radius=led_h // 2,
        fill=(47, 129, 247, 255),
    )

    # FG Unpack cube logo embossed on top of the drive deck
    deck_cy = (top + front_top + int(w * 0.04)) / 2.0
    draw_cube_emblem(
        draw,
        cx=w / 2.0,
        cy=deck_cy,
        radius=w * 0.20,
        stroke_outer=max(4, int(w * (28 / 1024))),
        stroke_inner=max(3, int(w * (20 / 1024))),
    )

    return img.resize((size, size), Image.Resampling.LANCZOS)


def render_dmg_background(scale: int) -> Image.Image:
    """Renders 660x400 (@1x) or 1320x800 (@2x) high-contrast Apple Frosted-Platinum DMG background.

    Note: macOS Finder always draws icon labels in black (#000000) whenever a custom background
    image is active. Using a crisp platinum/white card guarantees razor-sharp Finder label contrast
    while making the dark FG Unpack.app squircle and blue Applications folder pop cleanly.
    """
    w, h = 660 * scale, 400 * scale
    img = Image.new("RGBA", (w, h), (236, 239, 244, 255))
    draw = ImageDraw.Draw(img)

    # Elevated white inner stage card with crisp 1px border
    pad = 22 * scale
    draw.rounded_rectangle(
        [pad, pad, w - pad, h - pad],
        radius=16 * scale,
        fill=(250, 251, 253, 255),
        outline=(212, 219, 230, 255),
        width=max(1, scale),
    )

    # Subtle branded FG Unpack emblem + title at top center
    title_font = load_font(15 * scale, bold=True)
    sub_font = load_font(12 * scale, bold=False)

    title = "FG Unpack"
    tb = draw.textbbox((0, 0), title, font=title_font)
    tw = tb[2] - tb[0]
    emblem_r = 10 * scale
    total_head_w = emblem_r * 2 + 8 * scale + tw
    start_x = (w - total_head_w) / 2.0
    head_y = 54 * scale

    draw_cube_emblem(
        draw,
        cx=start_x + emblem_r,
        cy=head_y + 8 * scale,
        radius=emblem_r,
        stroke_outer=max(2, int(1.9 * scale)),
        stroke_inner=max(1, int(1.4 * scale)),
        cube_fill=(18, 21, 27, 255),
        outer_color=(18, 21, 27, 255),
        seam_color=(110, 122, 142, 255),
        accent_color=(47, 129, 247, 255),
    )
    draw.text(
        (start_x + emblem_r * 2 + 8 * scale, head_y - 1 * scale),
        title,
        fill=(22, 27, 36, 255),
        font=title_font,
    )

    sub = "Drag FG Unpack into Applications to install"
    sb = draw.textbbox((0, 0), sub, font=sub_font)
    sw = sb[2] - sb[0]
    draw.text(((w - sw) / 2.0, 80 * scale), sub, fill=(104, 114, 130, 255), font=sub_font)

    # Crisp accent directional arrow centered between (170, 195) and (490, 195)
    y = 195 * scale
    x_start = 274 * scale
    x_end = 386 * scale
    stroke = max(3, int(3.5 * scale))
    arrow_color = (47, 129, 247, 255)
    draw.line([(x_start, y), (x_end, y)], fill=arrow_color, width=stroke)
    head = 12 * scale
    draw.line(
        [(x_end - head, y - head), (x_end, y), (x_end - head, y + head)],
        fill=arrow_color,
        width=stroke,
        joint="curve",
    )
    for px, py in [(x_start, y), (x_end, y), (x_end - head, y - head), (x_end - head, y + head)]:
        r = stroke / 2.0
        draw.ellipse([px - r, py - r, px + r, py + r], fill=arrow_color)

    return img.convert("RGB")


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ]
        if bold
        else [
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ]
    )
    for c in candidates:
        if Path(c).is_file():
            try:
                return ImageFont.truetype(c, size=size)
            except OSError:
                continue
    return ImageFont.load_default()


def build_icns(master_1024: Image.Image, out_icns: Path) -> None:
    iconset = out_icns.parent / f"{out_icns.stem}.iconset"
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

    # 1. App Logo (.app bundle & Tauri window icons)
    app_master = render_app_icon(1024)
    app_master.save(ASSETS_DIR / "icon.png", format="PNG")

    for sz, fname in [
        (32, "32x32.png"),
        (128, "128x128.png"),
        (256, "128x128@2x.png"),
        (512, "icon.png"),
    ]:
        app_master.resize((sz, sz), Image.Resampling.LANCZOS).save(TAURI_ICONS_DIR / fname, format="PNG")

    app_master.save(
        TAURI_ICONS_DIR / "icon.ico",
        format="ICO",
        sizes=[(16, 16), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )

    icns_path = ASSETS_DIR / "icon.icns"
    build_icns(app_master, icns_path)
    if icns_path.is_file():
        shutil.copy2(icns_path, TAURI_ICONS_DIR / "icon.icns")

    # 2. Dedicated Volume Drive Logo (mounted DMG drive & .dmg file icon)
    vol_master = render_volume_icon(1024)
    vol_master.save(ASSETS_DIR / "volume-icon.png", format="PNG")
    build_icns(vol_master, ASSETS_DIR / "volume-icon.icns")

    # 3. Retina 1x (660x400) + 2x (1320x800) DMG backgrounds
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

    print("Generated app logo, volume drive logo, and Retina DMG background assets cleanly.")


if __name__ == "__main__":
    main()
