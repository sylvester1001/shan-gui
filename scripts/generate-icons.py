#!/usr/bin/env python3
"""Generate unified ShanGui (山鬼) Apple-squircle icon assets from the master silhouette.

Canonical input:
    assets/shan-gui-source.png   (transparent RGBA artwork)

Generated outputs:
    assets/shan-gui.png          (1024x1024 master PNG for docs / web)
    assets/shan-gui-128.png      (128x128 PNG embedded in the Settings window "About" row)
    assets/shan-gui.ico          (9-size PNG-compressed 32-bit RGBA ICO for EXE, installer,
                                  desktop shortcut, Settings window, and system tray)

Usage:
    python scripts/generate-icons.py
"""

from __future__ import annotations

from pathlib import Path
import numpy as np
from PIL import Image

REPO_ROOT = Path(__file__).resolve().parent.parent
SRC_PNG = REPO_ROOT / "assets" / "shan-gui-source.png"
OUT_PNG = REPO_ROOT / "assets" / "shan-gui.png"
OUT_UI_PNG = REPO_ROOT / "assets" / "shan-gui-128.png"
OUT_ICO = REPO_ROOT / "assets" / "shan-gui.ico"

# Apple-style continuous-curvature superellipse (`|x|^n + |y|^n = 1`).
SQUIRCLE_EXPONENT = 4.0
MASTER_SIZE = 1024
SUPERSAMPLE = 2
ART_SCALE = 0.78
ART_OFFSET_Y_RATIO = -0.01
GRAD_TOP_RGB = (255.0, 255.0, 255.0)
GRAD_BOTTOM_RGB = (242.0, 244.0, 241.0)
BORDER_WIDTH_PX = 2.4
BORDER_ALPHA = 0.08
BORDER_RGB = 20.0

# Covers Windows 11 tray / taskbar / Alt+Tab / Explorer across 100%-200% DPI cleanly.
ICO_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
# In-app UI raster: >= 3x the largest logical size we draw (40dp About icon @ 300% DPI).
UI_PNG_SIZE = 128


def make_squircle_mask(size: int, exponent: float, margin_ratio: float = 0.0) -> np.ndarray:
    s = size * SUPERSAMPLE
    half = (s * 0.5) * (1.0 - margin_ratio)
    coords = (np.arange(s, dtype=np.float32) + 0.5 - s * 0.5) / half
    gx, gy = np.meshgrid(coords, coords)
    dist = (np.abs(gx) ** exponent + np.abs(gy) ** exponent) ** (1.0 / exponent)
    aa = 1.0 / half
    mask = np.clip((1.0 - dist) / aa + 0.5, 0.0, 1.0)
    mask_img = Image.fromarray((mask * 255.0).astype(np.uint8), mode="L")
    mask_img = mask_img.resize((size, size), Image.Resampling.LANCZOS)
    return np.array(mask_img, dtype=np.float32) / 255.0


def render_master(src_path: Path) -> Image.Image:
    art_full = Image.open(src_path).convert("RGBA")
    alpha = np.array(art_full)[:, :, 3]
    ys, xs = np.where(alpha > 10)
    if xs.size == 0 or ys.size == 0:
        raise ValueError(f"No opaque artwork found in {src_path}")
    bbox = (int(xs.min()), int(ys.min()), int(xs.max()) + 1, int(ys.max()) + 1)
    art_crop = art_full.crop(bbox)

    size = MASTER_SIZE
    mask = make_squircle_mask(size, SQUIRCLE_EXPONENT)

    t = np.linspace(0.0, 1.0, size, dtype=np.float32)[:, None]
    bg = np.zeros((size, size, 4), dtype=np.float32)
    for ch in range(3):
        bg[:, :, ch] = GRAD_TOP_RGB[ch] + (GRAD_BOTTOM_RGB[ch] - GRAD_TOP_RGB[ch]) * t
    bg[:, :, 3] = 255.0
    canvas = Image.fromarray(np.clip(bg, 0, 255).astype(np.uint8), mode="RGBA")

    cw, ch = art_crop.size
    fit_max = size * ART_SCALE
    scale = min(fit_max / cw, fit_max / ch)
    nw, nh = int(round(cw * scale)), int(round(ch * scale))
    art_resized = art_crop.resize((nw, nh), Image.Resampling.LANCZOS)

    px = int(round((size - nw) * 0.5))
    py = int(round((size - nh) * 0.5 + size * ART_OFFSET_Y_RATIO))
    canvas.alpha_composite(art_resized, (px, py))

    out = np.array(canvas, dtype=np.float32)
    inner_mask = make_squircle_mask(size, SQUIRCLE_EXPONENT, margin_ratio=BORDER_WIDTH_PX * 2.0 / size)
    ring = np.clip(mask - inner_mask, 0.0, 1.0)
    border_a = BORDER_ALPHA * ring
    out[:, :, :3] = out[:, :, :3] * (1.0 - border_a[:, :, None]) + BORDER_RGB * border_a[:, :, None]
    out[:, :, 3] = mask * 255.0
    return Image.fromarray(np.clip(out, 0, 255).astype(np.uint8), mode="RGBA")


def main() -> None:
    master = render_master(SRC_PNG)
    master.save(OUT_PNG, "PNG")
    master.resize((UI_PNG_SIZE, UI_PNG_SIZE), Image.Resampling.LANCZOS).save(
        OUT_UI_PNG, "PNG", optimize=True
    )
    master.resize((256, 256), Image.Resampling.LANCZOS).save(
        OUT_ICO,
        format="ICO",
        sizes=[(s, s) for s in ICO_SIZES],
    )
    print(f"Wrote {OUT_PNG} ({OUT_PNG.stat().st_size} bytes)")
    print(f"Wrote {OUT_UI_PNG} ({OUT_UI_PNG.stat().st_size} bytes)")
    print(f"Wrote {OUT_ICO} ({OUT_ICO.stat().st_size} bytes, sizes={ICO_SIZES})")


if __name__ == "__main__":
    main()
