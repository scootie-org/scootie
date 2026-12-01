#!/usr/bin/env python3
"""Bake the `ENERGY OUTPUT` caption on the dial's arc.

The caption is text-on-path: twelve Roboto Light glyphs set along a circle at
r ≈ 129.5 px, every glyph rotated to its tangent, tops pointing outward, read
from the 0 tick's side (the reference's two finals agree on the geometry within
0.7 px). Slint's software renderer cannot rotate items (`ItemRenderer::rotate`
is a TODO no-op and `supports_transformations()` is false, i-slint-renderer-
software 1.18.1), so the curved run is rasterised once here from the embedded
face and blitted 1:1.

The source uses Thin in a larger composition. Native-size Light reproduces
its downsampled stroke coverage more closely. The geometry remains measured:

  ink box (480 px, both finals @1374)   x 162.45–227.07, y 346.9–376.94
  radial ink band                       125.1–133.7 (cap ≈ 6 px)
  first/last glyph ink                  angles 125.48° / 95.20°
  ink colour                            #B4B4B4 (the caption grey, §3.3)

    python3 tools/design/arc_text.py --write   # write ui/design/energy-output.png
    python3 tools/design/arc_text.py --measure # print the baked ink metrics
"""

import argparse
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageChops, ImageDraw, ImageFont

REPO = Path(__file__).resolve().parents[3]
FONT = REPO / "scootie/crates/scootie-ui/assets/fonts/Roboto-Light.ttf"
OUT = REPO / "scootie/crates/scootie-ui/ui/design/energy-output.png"

TEXT = "ENERGY OUTPUT"
# Screen geometry: dial centre, the caption's arc radius and the ink colour.
# `SIZE` is the measured cap height / Roboto Light's cap ratio (5.9 / 0.711);
# `START_DEG` is the first glyph's ink edge, `RADIUS` the centre of the glyph
# band.
CX, CY = 238.79, 244.49
RADIUS = 129.6
START_DEG = 125.48
SIZE = 9.5
SPACING = -0.4
INK = (180, 180, 180)

# Baked box: the measured ink box rounded outward to whole pixels. The .slint
# side blits the PNG at this top-left with its exact size.
BOX = (162, 347, 66, 30)  # x, y, w, h
SS = 8  # supersampling factor


def glyph_layer(ch: str, size_px: float, angle_deg: float) -> Image.Image:
    """One glyph, rotated to the tangent at `angle_deg` (screen degrees)."""
    font = ImageFont.truetype(str(FONT), int(round(size_px * SS)))
    pad = int(size_px * SS * 2)
    probe = ImageDraw.Draw(Image.new("L", (1, 1)))
    l, t, r, b = probe.textbbox((0, 0), ch, font=font)
    w, h = r - l, b - t
    im = Image.new("L", (w + 2 * pad, h + 2 * pad), 0)
    d = ImageDraw.Draw(im)
    d.text((pad - l, pad - t), ch, font=font, fill=255)
    # Local +x must point along (sin a, -cos a); rotation in screen coords
    # (y down) is a - 90 degrees, clockwise.
    rot = im.rotate(90.0 - angle_deg, resample=Image.BICUBIC, expand=True)
    return rot, (w, h)


def render() -> Image.Image:
    """Render the whole caption into a 480×480 layer at panel scale."""
    canvas = Image.new("L", (480 * SS, 480 * SS), 0)
    font = ImageFont.truetype(str(FONT), int(round(SIZE * SS)))
    # Pen start: the first glyph's ink-left edge projected on the arc.
    a = START_DEG
    for ch in TEXT:
        if ch == " ":
            a -= (font.getlength(" ") + SPACING * SS) / (RADIUS * SS) * 180.0 / np.pi
            continue
        # Ink centre of this glyph: half its advance along the reading
        # direction (decreasing angle).
        adv = font.getlength(ch) + SPACING * SS
        mid = a - (adv / 2.0) / (RADIUS * SS) * 180.0 / np.pi
        layer, _ = glyph_layer(ch, SIZE, mid)
        x = CX * SS + RADIUS * SS * np.cos(np.radians(mid))
        y = CY * SS + RADIUS * SS * np.sin(np.radians(mid))
        # Coverage is already in the glyph layer. Using it again as a paste
        # mask would square antialiasing coverage and erase thin strokes.
        positioned = Image.new("L", canvas.size, 0)
        positioned.paste(layer, (int(round(x - layer.width / 2)),
                                 int(round(y - layer.height / 2))))
        canvas = ImageChops.lighter(canvas, positioned)
        a = mid - (adv / 2.0) / (RADIUS * SS) * 180.0 / np.pi
    down = canvas.resize((480, 480), Image.LANCZOS)
    return down


def measure(layer: Image.Image) -> None:
    a = np.asarray(layer).astype(int)
    for thr in (30, 60, 90):
        ys, xs = np.where(a >= thr)
        if len(ys):
            print(f"thr{thr}: n={len(ys):4d} bbox=({xs.min()},{ys.min()})-"
                  f"({xs.max()},{ys.max()}) size={xs.max()-xs.min()+1}x"
                  f"{ys.max()-ys.min()+1}")
        else:
            print(f"thr{thr}: empty")
    print("target: (162,347)-(227,377) size=65x30 (reference @1374, union)")
    bb = (162, 347, 227, 377)
    for thr in (30, 60):
        ys, xs = np.where(a >= thr)
        if len(ys):
            print(f"  thr{thr} vs target: left {xs.min()-bb[0]:+d}, top "
                  f"{ys.min()-bb[1]:+d}, right {xs.max()-bb[2]:+d}, bottom "
                  f"{ys.max()-bb[3]:+d}")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--write", action="store_true",
                    help=f"write {OUT.relative_to(REPO)}")
    ap.add_argument("--measure", action="store_true")
    args = ap.parse_args()
    layer = render()
    # Crop to the baked box and turn the luma into the caption grey with alpha.
    x, y, w, h = BOX
    crop = np.asarray(layer.crop((x, y, x + w, y + h))).astype(np.float64)
    # `crop` is the glyph's coverage luma; the blit blends the ink over black,
    # so alpha must carry the *composited* value: 180·a/255 = c, capped at the
    # token's 180 (the reference's caption core is 170-180, not white).
    alpha = np.clip(crop * 255.0 / INK[0], 0.0, 255.0)
    rgba = np.zeros((h, w, 4), np.uint8)
    rgba[..., 0], rgba[..., 1], rgba[..., 2] = INK
    rgba[..., 3] = alpha.round().astype(np.uint8)
    if args.write:
        Image.fromarray(rgba, "RGBA").save(OUT, optimize=True)
        print(f"arc_text.py: wrote {OUT.relative_to(REPO)} ({w}x{h})")
    if args.measure or not args.write:
        measure(layer)
    if not (args.write or args.measure):
        sys.exit("arc_text.py: nothing to do (--write or --measure)")


if __name__ == "__main__":
    main()
