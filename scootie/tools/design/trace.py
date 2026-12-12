#!/usr/bin/env python3
"""Derive the per-frame driving trace from the motion reference video.

The mp4 is the motion oracle, but it is not a state-consistent recording: its
arc is keyframed, not a function of the digits. The harness therefore replays the
video's *measured* state instead of inventing physics.

Output columns (CSV, one row per decoded frame, 25 fps). The first ten are the
ones `scootie-ui-capture --trace` consumes and are **required** by it; the rest
are the measurements the acceptance compares:

  frame, at_ms, dial_present, arc_end_deg, energy_pct, speed_text,
  road_name, speed_limit, hazard, digit_x0, digit_y0, digit_x1, digit_y1,
  halo_green, halo_amber

* `arc_end_deg` — farthest blue pixel angle at the track mid-radius, screen
  degrees about the fitted dial centre (238.79, 244.50); `energy_pct` is that
  angle mapped through the measured scale (`design_arc.rs::KNOT_ANGLE`), after
  removing the terminal round cap's half-angle. A cap-only ring is 0 %.
* `speed_text` — per-glyph OCR of the big speed digits, empty on splash/end
  frames. The glyphs are segmented on the ink columns of the digit band, each
  crop is normalized to a fixed height and decoded with Tesseract PSM 8 under a
  `0123456789P` whitelist (`P` is the parked state, not a digit; the whitelist
  keeps the unit's letters out). An empty or multi-character decode **aborts**
  the run: a wrong value must never enter the trace. `--self-test` asserts the
  known frames and acceleration sequences of the pinned clip. The video never
  shows the road row or a speed-limit sign: those columns are empty, and a
  detector that *does* find a pill/sign aborts instead of silently inventing a
  state.
* `hazard` — the amber halo envelope latched across its blink gaps (the state
  is on while the lamp blinks, not only on the bright frames).

Run against the pinned 480 px frames written by `refs.py` (no re-decoding):

    python3 tools/design/trace.py --frames <gov>/units/DesignUi/ref/video_480 \
            --out <gov>/units/DesignUi/ref/trace.csv
"""

import argparse
import io
import subprocess
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

W = H = 480
FPS = 25
CX, CY = 238.79, 244.50
TRACK_MID_R = 150.75
CAP_HALF_ANGLE = 3.61  # atan(track_w / 2 / r): the terminal round cap
KNOT_PCT = [0.0, 10.0, 25.0, 50.0, 75.0, 90.0, 100.0]
KNOT_ANGLE = [91.13, 130.43, 169.35, 208.16, 247.16, 286.57, 326.47]
# Big digits live here. The crop deliberately excludes the inner tick labels
# (`50`/`75`/`90`/`100`) that touched the old region.
DIGIT_BOX = (165, 190, 295, 285)
INK = 140              # glyph ink threshold: min channel >= 140
GLYPH_MIN_AREA = 150   # a fade residue is a few bright pixels, not a glyph
GLYPH_MIN_W = 8
GLYPH_MIN_H = 40
OCR_HEIGHT = 400       # normalize the ink height; the aspect ratio is kept
OCR_PAD = 20
OCR_WHITELIST = "0123456789P"
# Tesseract confuses the counters of `0`/`8`/`9` on this 480 px BOX-downscaled
# render (the thin `9` tail closes up and the `8` waist opens). Those three are
# resolved against the design face's own glyphs, which is exact for this video.
FAMILY = "089"
FONT = Path(__file__).resolve().parents[2] / "crates/scootie-ui/assets/fonts/Roboto-Thin.ttf"
_templates: dict = {}

# The pinned clip's known states (the corrected OCR must reproduce them).
SELF_TEST_FRAMES = {130: "9", 131: "9", 132: "10", 133: "11", 134: "11",
                    135: "12", 136: "13", 137: "13", 138: "14", 139: "15"}
# State runs (one value per 1-2 frames): 0->40, 40->20, 27->53 and the
# non-contiguous 52->0 descent (the design skips values on the way down).
SELF_TEST_SEQUENCES = (
    (95, 195, [str(v) for v in range(0, 41)]),
    (195, 325, [str(v) for v in range(40, 19, -1)]),
    (439, 497, [str(v) for v in range(27, 54)]),
    (568, 612, ["52", "51", "50", "49", "48", "47", "46", "44", "43", "41",
                "40", "38", "37", "35", "34", "32", "31", "29", "28", "27",
                "25", "24", "22", "21", "19", "18", "17", "15", "14", "13",
                "12", "10", "9", "8", "7", "6", "5", "4", "3", "2", "1", "0"]))


def read_ppm(path: Path) -> np.ndarray:
    data = path.read_bytes()
    head_end = data.index(b"255\n") + 4
    parts = data[:head_end].split()
    if len(parts) != 4 or parts[0] != b"P6":
        sys.exit(f"trace.py: {path}: not a binary PPM")
    return np.frombuffer(data[head_end:], np.uint8).reshape(H, W, 3).astype(np.int16)


def pct(angle: float) -> float:
    """Inverse of the measured scale (mirror of `design_arc.rs::pct`)."""
    if angle <= KNOT_ANGLE[0]:
        return KNOT_PCT[0]
    for i in range(1, len(KNOT_ANGLE)):
        if angle <= KNOT_ANGLE[i]:
            t = (angle - KNOT_ANGLE[i - 1]) / (KNOT_ANGLE[i] - KNOT_ANGLE[i - 1])
            return KNOT_PCT[i - 1] + t * (KNOT_PCT[i] - KNOT_PCT[i - 1])
    return KNOT_PCT[-1]


def polar(img: np.ndarray):
    ys, xs = np.mgrid[0:H, 0:W]
    rr = np.hypot(xs - CX, ys - CY)
    a = np.degrees(np.arctan2(ys - CY, xs - CX)) % 360.0
    return rr, a


def dial_present(img: np.ndarray, rr: np.ndarray, a: np.ndarray) -> bool:
    """True once the dashboard's dial is on screen. Splash frames, the fade-out
    and the bright end card are not dial states and must not contribute a
    sample. The halo can tint the corners, so the test uses the darkest corner
    and the ring's own grey/blue content."""
    grey = (np.abs(img[:, :, 0] - 66) < 10) & (np.abs(img[:, :, 1] - 66) < 10) \
        & (np.abs(img[:, :, 2] - 66) < 10)
    blue = (img[:, :, 2] - img[:, :, 0] > 60) & (img[:, :, 2] > 120)
    g = int((grey & (rr > 143) & (rr < 158) & (a > 95) & (a < 332)).sum())
    b = int((blue & (rr > 145) & (rr < 157) & (a > 96) & (a < 340)).sum())
    corners = [int(img[y, x].max()) for x, y in
               [(10, 10), (469, 10), (10, 469), (469, 469)]]
    return min(corners) < 120 and (g > 800 or b > 300)


def arc_end(img: np.ndarray, rr: np.ndarray, a: np.ndarray) -> float | None:
    """Farthest blue pixel on the track mid-radius — the value arc's round cap
    edge, in screen degrees."""
    blue = (img[:, :, 2] - img[:, :, 0] > 60) & (img[:, :, 2] > 120)
    m = blue & (np.abs(rr - TRACK_MID_R) < 2.0) & (a > 95) & (a < 345)
    if not m.any():
        return None
    return float(a[m].max())


def _ocr(glyph: np.ndarray) -> str:
    """Decode one segmented glyph. Digit-only PSM 8 on an aspect-preserving
    height-normalized binarization: the video's glyphs are ~85 px tall, and a
    fixed-height canvas is what makes a lone thin `1` (zero ink in a column
    histogram) and the `2`/`7` pair separable. The old tight-crop PSM 10
    returned `""` for `1` and read `9` as `0`; the self-test pins both.
    Raises `ValueError` when the decode is not exactly one whitelisted
    character — the caller turns that into an abort with the frame number."""
    img = Image.fromarray(np.where(glyph > INK, 0, 255).astype(np.uint8))
    w = max(1, round(img.width * OCR_HEIGHT / img.height))
    img = img.resize((w, OCR_HEIGHT), Image.LANCZOS)
    canvas = Image.new("L", (w + 2 * OCR_PAD, OCR_HEIGHT + 2 * OCR_PAD), 255)
    canvas.paste(img, (OCR_PAD, OCR_PAD))
    buf = io.BytesIO()
    canvas.save(buf, "PNG")
    try:
        p = subprocess.run(
            ["tesseract", "stdin", "stdout", "--psm", "8",
             "-c", f"tessedit_char_whitelist={OCR_WHITELIST}"],
            input=buf.getvalue(), capture_output=True, check=True)
    except FileNotFoundError:
        sys.exit("trace.py: tesseract not found (needed to rebuild the trace)")
    text = p.stdout.decode().strip()
    if len(text) != 1 or text not in OCR_WHITELIST:
        raise ValueError(f"unreadable glyph: OCR returned {text!r}")
    return _family(text, glyph) if text in FAMILY else text


def _template(ch: str) -> np.ndarray:
    """The design face's glyph, normalized to the OCR canvas."""
    if ch not in _templates:
        if not FONT.is_file():
            sys.exit(f"trace.py: missing design face {FONT}")
        font = ImageFont.truetype(str(FONT), 116)
        img = Image.new("L", (400, 600), 0)
        ImageDraw.Draw(img).text((50, 50), ch, fill=255, font=font)
        a = np.asarray(img)
        ys, xs = np.nonzero(a > 0)
        a = a[ys.min():ys.max() + 1, xs.min():xs.max() + 1]
        w = max(1, round(a.shape[1] * OCR_HEIGHT / a.shape[0]))
        _templates[ch] = np.asarray(
            Image.fromarray(a).resize((w, OCR_HEIGHT), Image.LANCZOS)
        ).astype(np.float32) / 255
    return _templates[ch]


def _family(text: str, glyph: np.ndarray) -> str:
    """Tie-break the 0/8/9 family by cosine against the face's glyphs.
    `text` is Tesseract's answer; the best-scoring family glyph wins (the
    self-test pins 130 `9`, 144 `18`, 145 `19`, 599 `10`, 603 `6`)."""
    yes = np.where(glyph > INK, 255, 0).astype(np.uint8)
    w = max(1, round(yes.shape[1] * OCR_HEIGHT / yes.shape[0]))
    got = np.asarray(Image.fromarray(yes).resize((w, OCR_HEIGHT), Image.LANCZOS)
                     ).astype(np.float32) / 255
    best, score = text, -1.0
    for ch in FAMILY:
        t = _template(ch)
        t = np.asarray(Image.fromarray((t * 255).astype(np.uint8))
                       .resize((got.shape[1], got.shape[0]), Image.LANCZOS)
                       ).astype(np.float32) / 255
        s = float((got * t).sum()
                  / np.sqrt((got * got).sum() * (t * t).sum()))
        if s > score:
            best, score = ch, s
    return best


def glyph_crops(img: np.ndarray):
    """Segment the digit band into glyphs by their ink columns.

    Column projection (not connected components) keeps a glyph together even
    when a thin stem breaks at the ink threshold; runs separated by <= 2 px are
    merged. Fade residues (a 7 px line with ~20 lit pixels while the run
    cross-fades) are dropped, matching the old trace's empty transition
    frames."""
    x0, y0, _, _ = DIGIT_BOX
    band = img[190:285, x0:295].min(axis=2)
    lit = band > INK
    runs: list[list[int]] = []
    start = None
    for x, on in enumerate(lit.any(axis=0)):
        if on and start is None:
            start = x
        elif not on and start is not None:
            runs.append([start, x - 1])
            start = None
    if start is not None:
        runs.append([start, lit.shape[1] - 1])
    merged: list[list[int]] = []
    for r in runs:
        if merged and r[0] - merged[-1][1] <= 2:
            merged[-1][1] = r[1]
        else:
            merged.append(r)

    out = []
    for a, b in merged:
        col = lit[:, a:b + 1]
        rows = np.nonzero(col.any(axis=1))[0]
        crop = band[rows.min():rows.max() + 1, a:b + 1]
        if int((crop > INK).sum()) < GLYPH_MIN_AREA:
            continue
        if crop.shape[1] < GLYPH_MIN_W or crop.shape[0] < GLYPH_MIN_H:
            continue
        out.append((a + x0, rows.min() + y0, b + x0, rows.max() + y0, crop))
    return out


def digits(img: np.ndarray, frame: int, cache: dict):
    """Big speed digits: bbox + OCR text. Empty when no glyph is on screen
    (splash, boot sweep, fade-out), never empty for a half-read string."""
    crops = glyph_crops(img)
    if not crops:
        return None, ""
    text = ""
    for _, _, _, _, crop in crops:
        key = (crop.shape, crop.tobytes())
        if key not in cache:
            try:
                cache[key] = _ocr(crop)
            except ValueError as e:
                sys.exit(f"trace.py: frame {frame}: {e} — refusing to write a "
                         "trace with a guessed digit")
        text += cache[key]
    bbox = (min(c[0] for c in crops), min(c[1] for c in crops),
            max(c[2] for c in crops), max(c[3] for c in crops))
    return bbox, text


def halo(img: np.ndarray):
    left = img[:, :40].astype(np.int32)
    green = max(0, int((left[:, :, 1] - left[:, :, 0]).mean()))
    amber = max(0, int((left[:, :, 0] - left[:, :, 1]).mean()))
    return green, amber


def assert_no_road_row(img: np.ndarray, i: int) -> None:
    """The video has no road pill and no speed-limit sign. If that changes the
    trace would replay an empty row, so abort instead of guessing."""
    pill = int((img[440:480, 10:300].min(axis=2) > 230).sum())
    if pill > 1000:
        sys.exit(f"trace.py: frame {i}: road pill found but trace.py cannot OCR it; "
                 "extend the road_name/speed_limit extractor")
    red = (img[430:480, 180:300, 0] - img[430:480, 180:300, 1] > 60) & \
          (img[430:480, 180:300, 0] > 120)
    if int(red.sum()) > 150:
        sys.exit(f"trace.py: frame {i}: speed-limit sign found but trace.py cannot "
                 "OCR it; extend the speed_limit extractor")


def self_test(frames: Path) -> None:
    """Assert the decoder against the pinned clip's known states."""
    cache: dict = {}
    problems = []

    def decode(i: int) -> str:
        path = frames / f"{i:04d}.ppm"
        if not path.is_file():
            sys.exit(f"trace.py: self-test: missing frame {path}")
        return digits(read_ppm(path), i, cache)[1]

    for i, want in SELF_TEST_FRAMES.items():
        got = decode(i)
        if got != want:
            problems.append(f"frame {i}: got {got!r}, want {want!r}")
        print(f"  frame {i:3d}  {got!r:5s} want {want!r:5s} "
              f"{'ok' if got == want else 'WRONG'}")
    for start, end, expected in SELF_TEST_SEQUENCES:
        seen = []
        for i in range(start, end + 1):
            got = decode(i)
            if not got:
                problems.append(f"frame {i}: empty inside the {expected[0]}->"
                                f"{expected[-1]} run")
                break
            if not seen or seen[-1] != got:
                seen.append(got)
        if seen != expected:
            problems.append(f"frames {start}-{end}: got {' '.join(seen)}, "
                            f"want {' '.join(expected)}")
        print(f"  sequence {start}-{end}: {expected[0]}->{expected[-1]} "
              f"({'ok' if seen == expected else 'WRONG'})")
    # An unreadable glyph must raise, never decode to a guess.
    try:
        _ocr(np.zeros((40, 20), np.int16))
    except ValueError:
        print("  unreadable glyph: aborts  ok")
    else:
        problems.append("a blank glyph did not raise")
        print("  unreadable glyph: aborts  WRONG")
    if problems:
        sys.exit("trace.py: self-test FAILED\n  " + "\n  ".join(problems))
    print(f"trace.py: self-test PASS ({len(SELF_TEST_FRAMES)} frames, "
          f"{len(SELF_TEST_SEQUENCES)} sequences, unreadable abort)")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--frames", required=True)
    ap.add_argument("--out")
    ap.add_argument("--fps", type=int, default=FPS)
    ap.add_argument("--self-test", action="store_true",
                    help="assert the known frames/sequences of the pinned clip")
    args = ap.parse_args()

    frames = sorted(Path(args.frames).glob("*.ppm"))
    if not frames:
        sys.exit(f"trace.py: no frames under {args.frames}")
    if args.self_test:
        self_test(Path(args.frames))
        return
    if not args.out:
        ap.error("--out is required unless --self-test")

    rr, a = polar(np.zeros((H, W, 3), np.int16))
    cache: dict = {}
    rows = []
    ambers = []
    for i, path in enumerate(frames):
        img = read_ppm(path)
        present = dial_present(img, rr, a)
        if not present:
            rows.append({"i": i, "present": 0, "end": None, "pct": 0.0,
                         "speed": "", "bbox": None, "halo": halo(img)})
            ambers.append(rows[-1]["halo"][1])
            continue
        assert_no_road_row(img, i)
        end = arc_end(img, rr, a)
        bbox, speed = digits(img, i, cache)
        value = 0.0
        if end is not None and end > 100.5:
            value = pct(end - CAP_HALF_ANGLE)
        rows.append({"i": i, "present": 1, "end": end, "pct": value,
                     "speed": speed, "bbox": bbox, "halo": halo(img)})
        ambers.append(rows[-1]["halo"][1])

    # Latch the hazard state across its blink gaps (the amber halo pulses):
    # fill the short off-periods between pulses, but do not extend the state
    # past the last pulse.
    hazard = np.zeros(len(rows), bool)
    pulses = [i for i, v in enumerate(ambers) if v > 8]
    if pulses:
        start = prev = pulses[0]
        for i in pulses[1:]:
            if i - prev > 12:
                hazard[start:prev + 1] = True
                start = i
            prev = i
        hazard[start:prev + 1] = True

    lines = ["frame,at_ms,dial_present,arc_end_deg,energy_pct,speed_text,"
             "road_name,speed_limit,hazard,digit_x0,digit_y0,digit_x1,digit_y1,"
             "halo_green,halo_amber"]
    for r in rows:
        i = r["i"]
        bbox = r["bbox"] or ("", "", "", "")
        g, am = r["halo"]
        lines.append(",".join([
            str(i), str(round(i * 1000 / args.fps)),
            str(r["present"]),
            "" if r["end"] is None else f"{r['end']:.2f}",
            f"{r['pct']:.1f}" if r["present"] else "",
            r["speed"], "", "",
            "1" if hazard[i] else "0",
            *[str(v) for v in bbox],
            str(g), str(am),
        ]))
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text("\n".join(lines) + "\n")
    print(f"trace.py: {len(frames)} frames -> {out} "
          f"(dial {sum(r['present'] for r in rows)}, hazard {int(hazard.sum())})")


if __name__ == "__main__":
    main()
