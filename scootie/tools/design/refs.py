#!/usr/bin/env python3
"""Pin the design references and derive the 480 px comparison bytes.

What it does
------------
* re-hashes every shipped source against the values measured by the planner and
  **aborts on any mismatch** (a silently replaced reference must not enter a
  comparison);
* BOX-downscales the two `Final_*.png` oracles and every video frame to 480×480
  and writes binary PPMs — the exact bytes the diff harness compares;
* writes `masks.json` (text runs per view + the dial-annulus ROI + the
  video-only delta rectangles) and `MANIFEST.sha256` (sources *and* derived
  bytes).

Only Pillow + numpy are used (no scipy/OpenCV); the video is decoded by ffmpeg.
Everything is local and read-only towards the repository; output lives under scootie/target/design-reference.

    python3 tools/design/refs.py                # verify + regenerate everything
    python3 tools/design/refs.py --verify-only  # just re-hash sources and outputs
"""

import argparse
import io
import hashlib
import json
import subprocess
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageCms

REPO = Path(__file__).resolve().parents[3]
UNIT = REPO / "scootie/target/design-reference"
REF = UNIT / "ref"
SRC = REPO / "design-template/ui"

W = H = 480
VIDEO = "Final Tacho (09-18-26).mp4"

# sha256 of every pinned design reference file.
SOURCES = {
    "V1 .png": "79cc3eccd5ccaaf79e7b4fb204660a610b76d36da51a781aad45251ccefe7ba5",
    "V2.png": "7a8ba172b80f1e763af5b90449ff8fbafc22d1497c3b8264262fa8f3d0015142",
    "V3 .png": "81db223b232bc58d09372162eb00a5b8d358aa0fe9426550e7c64a47b378e9bb",
    "V4.png": "60716e68b4d760247fcf7d191be380c5f843ce0ca7780a99450e5b96840e9186",
    "V5.png": "6bb1ae5fdc3052dc6a19030332b3959664b69370e51430dea7ee8518e60c0c37",
    "V6.png": "19904fd254a2bff60ff07c9684c12036403ce6189a9d6d59dbb460c4a997e263",
    "V7.png": "d35a733e880a77f2982dff1052741b25ab1e737795f0dd7a33d182a58821eb10",
    "V8.png": "34bfa4f73bd70e861da3a3542f9b778bf87b4b809256dd15d6970700a4ec5daa",
    "V9.png": "9ff8295b67df38107a07b17211e7d8ffcb9898af379082bd43760272ea3957e6",
    "Final_Nostreet.png": "479bf922d6a99a35759a87c2a5de8ac0f9d50cd088a6fe5108c8d870322cd347",
    "Final_Street.png": "6ef7321db7aeeaa9897df2d4a7afd642539a7c0a06125685d97cf3afd1ecf5a8",
    VIDEO: "84edbf98cee93cdef3c9cdcd7cf68287cf6280a8a89cff5c5bdd2990fa21f5ed",
    "Tacho Unu Scooter Pro.aep": "d4e87fc6b0d44e66ecd1f7427f174fe74a566673471e610779475addc06e23a3",
    "*Funktionsbeschreibung.pdf": "3012c0315d230b4f5653746ece5c5b70ab39b36e8e99114b6e33cefb928c8e26",
    "Images/14111.png": "6249f3f2f6faa4a561d4557addf3636de1a778d6dd6e0c88c839473a47a058f9",
    "Images/14292340-blitz-icon-set-blitzsymbole-flash-icons-sammlung-bolzen-logo-elektrische-symbole-symbole-fur-elektrische-blitze-blitzlichtzeichen-kostenlos-vektor.jpg": "15436d0a9e13318d6e994da9df835bb94d181a695fe94e00b13f795b28aff8e6",
    "Images/Bildschirmfoto 2026-07-01 um 10.11.47.png": "6907fb1a889b08d71173ddd2a163a825e4aedcf388eab8361a8de3e9b0a5f4b4",
    "Images/Bildschirmfoto 2026-07-01 um 10.12.36.png": "3fe7f020196545e0c8e7b04073a2a97341ce88e36db4f146e68a56d228b50fd8",
    "Images/Bildschirmfoto 2026-07-01 um 10.13.00.png": "bf28b2e850c6caac37d50b806c760a6ce5ac1f4c530da6f62a6d926fa44194c8",
    "Images/Bildschirmfoto 2026-07-01 um 10.23.15.png": "4b043dbff333022cdccfe5c35efbade45a0dbb0afafbfd336b993778190f52a8",
    "Images/Bildschirmfoto 2026-07-01 um 10.34.32.png": "acd28e2a40d8e5d0a381d58a2cdc82956e13ae1e6ac161280bd576d460d293cb",
    "Images/Bildschirmfoto 2026-07-04 um 00.05.19.png": "c2416a66c75c5f7b595c4ec3a035da04139bac63a7aa39eb9e18655936b838af",
    "Images/Bildschirmfoto 2026-09-23 um 09.10.48.png": "995481b7fc8ee752dee4bf8bc754d5062a9c56305ed41fa3ef203afb68a1af83",
    "Images/Bildschirmfoto 2026-09-23 um 09.14.47.png": "9d0330b00b4574cfe6d743a45126f763d2bba1af3cd04502cf48f10d8089e704",
    "Images/Gemini_Generated_Image_8r4d1s8r4d1s8r4d.jpg": "f46b542c08411a6aa64a9b06f4548462d9ccc546d8a13cb6ea40f01bf8436a29",
    "Images/IMG_1710.heic": "77da1fd6ead21a55c4c7cb62a7b2c1048795d7e10ae0bb1158cffb807033ed8e",
    "Images/Turtle-bold-Animal-symbol.png": "60759223bcfee562050216a9b7c23c57a739654157bd1931c2754d81939bc4f7",
    "Images/Unubg.png": "bed96baeee0ff367325d18692f05b515885193482cc4412e179cfcec23c40e4c",
    "Images/antennensymbol-funkantennensymbol-funkturmsymbol_564974-1309-569257852.jpg": "f4c44bd16001123898f5f1d0884ecdeb6f276a17570f167c2422c3776df3e5a3",
    "Images/editable-icon-function-settings-illustration-sign-automated-system-symbol-development-logo-vector.jpg": "fd16d8623385d24e4abd0fd58d765898c7a77f53853bc34c168be3cb4bddcd11",
    "Images/koda.jpg": "ef88a2d900542cc12865f46ed924c6408f02dbbcad1db6086a1178067bd0dc8f",
}

# Derived 480 px views: name -> (source, view id used by --design-state).
VIEWS = {
    "driving": "Final_Nostreet.png",
    "driving-street": "Final_Street.png",
}

# ---------------------------------------------------------------- masks ----
# Authored against the 480 px references (§2.4/§5.4): every text run gets a
# rectangle; glyph rendering inside it is not scored, only its geometry.
# Rectangles are [x0, y0, x1, y1) and deliberately include a 2 px margin so
# BOX-filter ringing around glyphs cannot leak into the strict comparison.
TEXT = {
    # Measured ink bounds of both speed runs (tightened to exclude 75/90 ticks).
    "speed_digits": [175, 188, 285, 292],
    "kmh": [212, 294, 266, 316],
    # S3 tightened both boxes to the measured ink + 2 px: the old energy box
    # also excluded the 10 label's ink and 17 px of reference-black gap (which
    # is now inside the scored region), and the old 0 % box included the 0
    # tick's dash.
    "energy_output": [160, 344, 230, 380],
    "energy_zero_pct": [231, 342, 259, 359],
}
# S6 implements the bottom row, so nothing is deferred any more: the old
# `range` and `trip_total_values` rects (and the street-only
# `road_pill_text`) leave `TEXT` for the `bottom`/`road` sections below and are
# scored by text/geometry rows. `text_deferred_empty` has no rect left and was
# removed from the gate table.

# ------------------------------------------------- bottom row (S6) ----
# The bottom row has two layouts (PDF p.2, "Layout bei Straßennamen"):
#   * street name always (lower board, `Final_Street`): two-line `RANGE` +
#     value at the left, `TRIP`/`TOTAL` at the right, three warning lamps above
#     the right-hand pair, the road pill at the bottom;
#   * `limit only` / `overspeed` (upper board, `Final_Nostreet`): one line
#     `RANGE: 86 KM`, the same TRIP/TOTAL pair, the lamps at the left above the
#     range line and the speed-limit sign alone.
# The rects are the measured ink boxes at 480 + 3-4 px margins; they avoid the
# dial hairline (which crosses y 378-397 at x >= 138 and y 392-397 at x <= 318)
# and the reference's dashed street placeholder below y 466.
BOTTOM_RECTS = {
    "range_line": [10, 430, 200, 464],
    "range_caption": [20, 378, 130, 402],
    "range_value": [30, 400, 120, 428],
    "trip_caption": [304, 433, 346, 453],
    "total_caption": [386, 433, 436, 453],
    "trip_value": [300, 452, 350, 475],
    "total_value": [352, 452, 472, 475],
}
# The runs each view's layout draws (masks.json carries only these).
BOTTOM_VIEW = {
    "driving": ("range_line", "trip_caption", "total_caption",
                "trip_value", "total_value"),
    "driving-street": ("range_caption", "range_value", "trip_caption",
                       "total_caption", "trip_value", "total_value"),
}
# `ink` is the bbox threshold that resolves the run in the 480 px reference:
# the light runs are BOX-downscaled thin strokes (measured peaks 111-255), the
# pill address and the sign digits are dark ink on white and use `dark`.
# `ink_rgb` documents the measured 1374 px core (p99 for light, p10 of the max
# channel for dark); the ink rows are chroma-only (§5.4 crispness is not
# scored) and the bbox detector enforces the luma *direction*.
# `ink_box` is the same run's ink box measured on the 1374 px finals, rounded
# to the nearest 480 px coordinate — the size oracle (the 480 px reference's
# BOX ramp spreads a thin run by >= 1 px per edge, so it cannot be the size
# oracle; §5.4 crispness is not scored). Order is [x0, y0, x1, y1].
# `centre` is the same run's bbox centre measured on the 1374 px finals — the
# position oracle, for the same reason S4 pinned the battery runs' centroids:
# the 480 px reference is a partial-coverage ramp whose bbox moves with the
# threshold (the TOTAL caption's 480 bbox shifts 5 px between the two finals).
BOTTOM_SPEC = {
    "range_line":    {"ink": 90, "ink_rgb": [255, 255, 255],
                      "ink_box": [16, 438, 170, 457],
                      "centre": [93.1, 447.5]},
    "range_caption": {"ink": 60, "ink_rgb": [106, 106, 106],
                      "ink_box": [44, 385, 98, 397],
                      "centre": [70.9, 390.7]},
    "range_value":   {"ink": 90, "ink_rgb": [235, 235, 235],
                      "ink_box": [37, 405, 103, 423],
                      "centre": [70.0, 413.8]},
    "trip_caption":  {"ink": 60, "ink_rgb": [103, 103, 103],
                      "ink_box": [310, 438, 341, 448],
                      "centre": [325.4, 443.0]},
    "total_caption": {"ink": 60, "ink_rgb": [103, 103, 103],
                      "ink_box": [389, 437, 434, 449],
                      "centre": [411.5, 443.0]},
    "trip_value":    {"ink": 60, "ink_rgb": [230, 230, 230],
                      "ink_box": [307, 456, 344, 471],
                      "centre": [325.4, 463.6]},
    "total_value":   {"ink": 60, "ink_rgb": [237, 237, 237],
                      "ink_box": [358, 456, 465, 471],
                      "centre": [411.4, 463.6]},
}

# -------------------------------------------------- road row (S6) ----
# `Final_Street` only. Measured geometry (480 px unless stated):
#   pill      x 17.8-281.2, y 443.7-464.3, fully rounded (r = h/2), #FFFFFF
#   pill text "Marie-Elisabeth-von-Humboldt-Straße" ink 27.2-240.7 x
#             449.3-458.7 (cap 9.4 px = Roboto Regular 13.3 px), core #6A6A6A
#   sign      centre (260.79, 454.50), outer r 14.9, red ring 3.2 px
#             (#EA3E32), white disc, `50` ink 253.6-268.7 x 450.0-460.1
#   lamps     engine 315.8-345.5 x 397.2-417.1, hazard 356.3-383.2 x
#             394.4-418.2, turtle 395.8-416.8 x 394.1-417.1; colours
#             orange #E88A35 / red #BD2920 / orange #E08533 at 1374 px
ROAD = {
    "pill": [12, 440, 286, 469],
    "pill_text": [24, 446, 243, 463],
    "sign": [240, 438, 280, 472],
    "sign_digits": [250, 447, 272, 462],
    "lamps": {
        "engine": [306, 388, 348, 424],
        "hazard": [350, 388, 388, 424],
        "turtle": [390, 388, 422, 424],
    },
    # Absence regions for the view that draws no road row. The `driving`
    # reference is black there except the designer's dashed street placeholder
    # (x 12-171, y 466-470) and the one-line RANGE run (x 16-170, y 438-456),
    # so the road rect starts right of both and covers the pill's right half
    # plus the sign slot; the lamp band is empty in that export.
    "absent": {"road": [178, 436, 296, 472], "lamps": [304, 388, 424, 424]},
}
ROAD_SPEC = {
    "pill": {"white": 180, "ink_rgb": [255, 255, 255]},
    "pill_text": {"ink": 60, "dark": True, "ink_rgb": [106, 106, 106],
                  "ink_box": [27, 449, 241, 459], "centre": [134.0, 454.0]},
    "sign": {"ink_rgb": [234, 62, 50]},
    # The sign digits are dark on white with 2 px strokes, so their 480 px
    # bbox is stable and is the pinned box; the centre is the 1374 centre.
    "sign_digits": {"ink": 60, "dark": True, "ink_rgb": [46, 46, 46],
                    "ink_box": [254, 451, 268, 461], "centre": [261.1, 455.0]},
    # Lamp core colours are the 1374 px p99/fill values; their 480 px core is
    # a partial-coverage blend (measured engine 197.8/116.8/43.5, hazard
    # 160.0/33.4/26.1, turtle 218.6/129.7/49.1), so the ink rows hold chroma
    # with the measured identity floor + 1.0.
    "lamps": {
        "engine": {"chroma": 25, "ink_rgb": [232, 138, 53], "chroma_tol": 8.62},
        "hazard": {"chroma": 25, "ink_rgb": [189, 41, 32], "chroma_tol": 9.58},
        "turtle": {"chroma": 25, "ink_rgb": [224, 133, 51], "chroma_tol": 2.03},
    },
}

# --------------------------------------------------- top strip (S5) ----
# The clock and the six status icons. `TOP_TEXT` leaves `TEXT` entirely: the
# clock is implemented (S5), so it is scored like the speed readout (centroid
# ±1 px, ink bbox size ±1 px, ink token). The icon rects are the measured 480
# ink + 4 px and never contain a neighbour's ink (the runs are separated by
# >= 2 px of black).
TOP_TEXT = {"time": [8, 4, 88, 40]}
# Ink box measured on the 1374 px finals, union of both (they agree: Nostreet
# x46..228 y30..85, Street x46..228 y28..83 -> 480 x16..80 y10..30).
TOP_TEXT_SPEC = {"time": {"ink_box": [16, 10, 80, 30], "ink": 90,
                          "ink_rgb": [255, 255, 255]}}

# Same-view ink bboxes at threshold min>=90, measured on the pinned 480 PPMs:
#   driving        snow 321-338 11-29 | temp 344-353 15-23 | compass 362-381 10-29
#                  bt 392-406 12-28 | cloud 417-437 13-27 | modem 444-464 12-29
#   driving-street the same x, 1 px higher (the finals' 4 px height difference).
# The rects below are those boxes + 4 px so a 1.5 px control shift never clips.
TOP_ICONS = {
    "snow": [316, 6, 341, 34],
    "temp": [342, 10, 357, 28],
    "compass": [358, 5, 385, 34],
    "bt": [387, 7, 411, 33],
    "cloud": [412, 8, 441, 32],
    "modem": [441, 7, 469, 34],
}
# Ink tokens are the p99 core of the 1374 px runs (both finals agree):
# snow (252,253,252); temp (171,176,166) — the `7°` run is the secondary grey,
# not white; compass/modem/clock 255; bt (249,249,249); cloud (210,210,210).
# The tokens are pinned, not the 480 BOX ramp (§5.4: crispness not scored).
TOP_ICON_SPEC = {
    "snow": {"ink": 90, "ink_rgb": [252, 253, 252]},
    "temp": {"ink": 90, "ink_rgb": [171, 176, 166]},
    "compass": {"ink": 90, "ink_rgb": [255, 255, 255]},
    "bt": {"ink": 90, "ink_rgb": [249, 249, 249]},
    "cloud": {"ink": 90, "ink_rgb": [210, 210, 210]},
    "modem": {"ink": 90, "ink_rgb": [255, 255, 255]},
}
# Conditional CBB/Aux glyphs + fault lamp (shown only on a problem). They are
# absent in both finals (max channel 1 in every rect), so the scoring views
# gate their absence; the `fault-aux` state gates presence in state_metrics.
# The boxes are the 24 px slots left of the measured weather icon (right
# aligned with the row, 4 px gap) and the ink boxes below are the asset's
# 144 viewBox ink (rsvg-convert) scaled into the slot.
CONDITIONAL = {
    "aux": [234, 8, 258, 32],
    "cbb": [262, 8, 286, 32],
    "fault": [290, 8, 314, 32],
}
TOP = {"text": TOP_TEXT}
CONDITIONAL_SPEC = {
    "aux": {"ink": 30, "ink_rgb": [255, 255, 255],
            "ink_box": [237, 10, 255, 30]},
    "cbb": {"ink": 30, "ink_rgb": [255, 255, 255],
            "ink_box": [265, 10, 283, 30]},
    "fault": {"ink": 30, "ink_rgb": [255, 234, 0],
              "ink_box": [291, 10, 313, 29]},
}
# Tick-label ink boxes measured from both finals (union, 480 px, +3 px margin).
# These are text, so they are geometry-gated, never pixel-scored.
# Tight ink boxes (measured union of both finals, +1 px). They must not touch
# the neighbouring tick dashes: those are gated separately, and a crisp render
# would otherwise leak into a washed-out label's box.
LABELS = {
    "label_10": [161, 319, 178, 334],
    "label_25": [123, 256, 141, 270],
    "label_50": [133, 184, 152, 199],
    "label_75": [191, 137, 207, 152],
    "label_90": [258, 133, 277, 148],
    "label_100": [307, 181, 335, 196],
}
# S3 text measurement (§5.3 text metrics). `ink_box` is the ink box measured
# on the 1374 px finals (union of both, which agree within 0.7 px); the 480 px
# reference is a BOX-downscaled partial-coverage ramp and cannot be the size
# oracle. `clip` restricts the arc-set caption to its measured band, and `ink`
# is the bbox threshold that resolves the run.
TEXT_SPEC = {
    "energy_output": {"ink_box": [162, 347, 227, 377], "ink": 60,
                      "clip": {"r0": 124.0, "r1": 136.0,
                               "a0": 93.0, "a1": 128.0}},
    "energy_zero_pct": {"ink_box": [233, 344, 257, 357], "ink": 90},
}
# Caption grey (§3.3): the finals' caption core measures 170-180, the same
# token as the tick labels.
CAPTION_INK_RGB = [180, 180, 180]

# Battery cluster text runs inside the ring's hole, so text metrics never see
# the arc. They live in their own section, NOT in `TEXT`.
BATTERY_TEXT = {
    "power_kw": [322, 268, 383, 290],
    "power_chevron": [383, 273, 396, 287],
    "battery_pct_big": [322, 288, 402, 330],
    "battery_pct_small": [340, 333, 377, 351],
}
# `ink_box` is the ink box measured on the 1374 px finals (floor of the max
# edge, the harness's convention); `ink` is the threshold that resolves the
# run in the 480 px reference. The power run is faint even at 1374 (peak min
# 106), the small run peaks at 195, the big digits at 255.
BATTERY_TEXT_SPEC = {
    "power_kw": {"ink_box": [330, 273, 378, 285], "ink": 20},
    "power_chevron": {"ink_box": [385, 275, 392, 284], "ink": 25},
    "battery_pct_big": {"ink_box": [326, 291, 398, 325], "ink": 20},
    "battery_pct_small": {"ink_box": [342, 335, 374, 348], "ink": 20},
}
# Position oracles: intensity centroid measured on the 1374 px finals with the
# same (min-10) weight as the render. The 480 px references cannot be the
# oracle here: their text is washed out (the power run has no pixel above 85)
# and the centroid moves up to 8 px with the threshold. S3's precedent (pinned
# ink box) is extended to the centroid.
BATTERY_TEXT_CENTRE = {
    "power_kw": [354.55, 279.47],
    "power_chevron": [389.23, 279.57],
    "battery_pct_big": [358.72, 310.42],
    "battery_pct_small": [357.55, 341.58],
}
# Ink tokens. The power run is a 1.5 px stroke, so its 480 px core is a
# token is the measured core, mean of both views (60.35,128.10,80.75) /
# (58.40,124.40,78.20). The percentage runs are neutral (big white, small
# #C3C3C3); their luma is coverage and is not scored (§5.4).
BATTERY_INK_RGB = {
    "power_kw": [59, 126, 79],
    "battery_pct_big": [255, 255, 255],
    "battery_pct_small": [195, 195, 195],
}
# Measured ring geometry (both 1374 finals; see measure_battery.py). `search`
# bounds the fit/measurement region; the mid radii are where the angular 50 %
# crossings are sampled.
BATTERY = {
    "search": [295, 235, 425, 385],
    "cx": 359.41, "cy": 310.51,
    "soc_r": 60.11, "soc_w": 8.0,
    "reku_r": 67.82, "reku_w": 3.18,
    "soc_fill": {"visible_rise_80": 299.86, "visible_fall": 149.82,
                 "deg_per_pct": 2.5295, "path_end": 146.02},
    "track": {"path_start": 269.05, "path_end": 146.02},
    "reku": {"visible_start": 265.25, "visible_end": 145.55,
             "path_start": 266.59, "path_end": 144.21},
    "fit_1374": {"cx": 359.411, "cy_nostreet": 310.863,
                 "cy_street": 310.164, "r": 67.818,
                 "residual_max": 0.52, "residual_mean": 0.259},
    "text": BATTERY_TEXT,
    "text_spec": BATTERY_TEXT_SPEC,
    "text_centre": BATTERY_TEXT_CENTRE,
    "ink_rgb": BATTERY_INK_RGB,
}
BATTERY_SOC_GREEN = [48, 120, 96]
BATTERY_ACCENT = [63, 141, 247]

# Scale angles from the measured tick dashes (design_arc.rs::KNOT_ANGLE).
KNOT_ANGLE = [91.13, 130.43, 169.35, 208.16, 247.16, 286.57, 326.47]
# Tick-label ink colour: caption grey token #B4B4B4 (`tokens.slint`). The
# BOX-downscaled reference cannot serve as the colour oracle (its 2 px strokes
# are partial-coverage ramps), so the token is pinned here and gated by
# `diff.py` (label_ink, ΔE76 <= 3).
LABEL_INK_RGB = [180, 180, 180]

# Dial annulus (§2.2): the band containing track, gap and hairline, restricted
# to the drawn arc (the bottom-right gap holds the battery cluster, not the
# dial). Centre/radius are the circle fit on the outer hairline (both finals
# agree to 0.02 px). Angles are screen degrees, increasing clockwise; the 2°
# margin covers the round end cap.
ANNULUS = {"cx": 238.79, "cy": 244.49, "r0": 139.0, "r1": 170.0,
           "a0": 86.0, "a1": 336.0}
# S1 per-pixel region. The references are BOX-downscaled from the 1374 px
# export, so every *thin* stroke is a 1–3 px partial-coverage ramp: a 480-native
# rasteriser cannot reproduce those values (the two finals do not even agree
# with each other there). Those bands are excluded from the pixel metric and
# carried by the structure gates below instead:
#   * track: flat interior is scored; inner/outer edge radii + colour gated;
#   * hairline: radius/span/brightness/neutrality gated;
#   * ticks: per-dash presence/angle/extent/neutrality gated;
#   * cap: flat interior is scored; bbox/blue count/colour gated;
#   * labels: ink-bbox geometry gated.
# This is the whole exclusion, so the gate still rejects a recoloured track,
# a green cap, a deleted hairline/ticks and a 1 px shifted dial (see
# `diff.py --self-test`).
EDGE_BANDS = [[139.0, 143.0], [158.5, 162.0], [164.5, 170.0]]
CAP_RECT = [214, 383, 248, 406]
CAP_INTERIOR = [224, 389, 237, 401]
# Measurement geometry only. Thresholds live in exactly one place:
# `diff.py::GATE_TABLE` (metric, method, threshold, design-plan clause, self-test).
GATES = {
    "ticks": {"angles": KNOT_ANGLE, "r0": 120.0, "r1": 131.0,
              "half_window": 2.0, "ink_min": 130, "min_px": 4},
    "hairline": {"r": 167.29, "half_band": 1.3, "span": [91.24, 329.21]},
    "track": {"end_angles": [315.0, 338.0], "end_min_px": 2},
    # The round track end is a curved edge inside the flat band; it is the one
    # place where the 480-native and BOX-downscaled edges cannot agree
    # pixel-for-pixel. Its angular extent is gated instead.
    "end_exclusion": [329.5, 336.0],
    "text": list(LABELS),
}

# Elements the video renders differently from the finals: excluded from the
# motion comparison only.
MOTION_DELTA = {
    "bottom_left_range_form": [10, 390, 230, 446],
    "top_right_indicator_set": [300, 0, 480, 44],
}


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_scale_sources() -> None:
    """The Rust knot table, the Slint tick list and the two arc endpoints must
    carry the same measured angles. A drifted view would make the tick gate
    measure a scale the render does not draw."""
    ui = REPO / "scootie/crates/scootie-ui"
    arc = (ui / "src/design_arc.rs").read_text()
    cluster = (ui / "ui/design/cluster.slint").read_text()
    tokens = (ui / "ui/design/tokens.slint").read_text()
    want = ", ".join(f"{a:.2f}" for a in KNOT_ANGLE)
    bad = []
    if f"KNOT_ANGLE: [f32; 7] = [{want}]" not in arc:
        bad.append("design_arc.rs KNOT_ANGLE differs from the measured table")
    for a in KNOT_ANGLE:
        if f"Tick {{ at: {a:.2f}deg; }}" not in cluster:
            bad.append(f"cluster.slint lacks tick {a:.2f}deg")
    for name, a in (("arc-start", KNOT_ANGLE[0]), ("arc-end", KNOT_ANGLE[-1])):
        if f"{name}: {a:.2f}deg;" not in tokens:
            bad.append(f"tokens.slint {name} is not {a:.2f}deg")
    # The view maps the value itself (Slint cannot call Rust), so the
    # piecewise map in `global Arc` must carry the same knots.
    if "global Arc {" not in cluster:
        bad.append("cluster.slint lacks the Arc scale global")
    else:
        body = cluster.split("global Arc {", 1)[1].split("\n}", 1)[0]
        for a in KNOT_ANGLE:
            if f"{a:.2f}" not in body:
                bad.append(f"cluster.slint Arc.angle lacks knot {a:.2f}")
    if bad:
        sys.exit("refs.py: scale sources drifted from the measurement\n  " + "\n  ".join(bad))
    # S4: the battery ring's measured constants must not drift from the tokens
    # or the Slint functions (same rule as the dial knots).
    bad = []
    # The values the render uses unchanged. The four that are calibrated
    # against the 480 BOX edge (soc-r, soc-end, deg-per-pct, reku-end) carry a
    # documented delta in tokens.slint; `measure_battery.py` prints the result
    # and the gates assert it, so they are not string-checked here.
    for want in (f"{BATTERY['cx']:.2f}", f"{BATTERY['cy']:.2f}",
                 f"{BATTERY['reku_r']:.2f}",
                 f"{BATTERY['track']['path_start']:.2f}",
                 f"{BATTERY['reku']['path_start']:.2f}"):
        if want not in tokens:
            bad.append(f"tokens.slint lacks measured battery value {want}")
    if "global Battery {" not in cluster:
        bad.append("cluster.slint lacks the Battery geometry global")
    if bad:
        sys.exit("refs.py: battery sources drifted from the measurement\n  "
                 + "\n  ".join(bad))
    print(f"refs.py: scale sources agree on {len(KNOT_ANGLE)} measured knots "
          f"and {len(BATTERY_TEXT)} battery text runs")


def verify_sources() -> None:
    bad = []
    for rel, want in SOURCES.items():
        p = SRC / rel
        if not p.is_file():
            bad.append(f"missing {rel}")
            continue
        got = sha256(p)
        if got != want:
            bad.append(f"hash {rel}: {got} != {want}")
    if bad:
        sys.exit("refs.py: source pin mismatch — aborting\n  " + "\n  ".join(bad))
    print(f"refs.py: {len(SOURCES)} source hashes verified")


def write_ppm(arr: np.ndarray, path: Path) -> None:
    assert arr.shape == (H, W, 3), arr.shape
    with path.open("wb") as f:
        f.write(f"P6\n{W} {H}\n255\n".encode())
        f.write(arr.astype(np.uint8).tobytes())


def downscale(src: Path) -> np.ndarray:
    im = Image.open(src)
    profile = im.info.get("icc_profile")
    im = im.convert("RGB")
    if profile:
        im = ImageCms.profileToProfile(
            im, ImageCms.ImageCmsProfile(io.BytesIO(profile)),
            ImageCms.createProfile("sRGB"), outputMode="RGB",
        )
    return np.asarray(im.resize((W, H), Image.BOX))


def decode_video(path: Path, out_dir: Path) -> int:
    """Decode every frame and write `video_480/NNNN.ppm`."""
    for old in out_dir.glob("*.ppm"):
        old.unlink()
    out_dir.mkdir(parents=True, exist_ok=True)
    probe = subprocess.check_output(
        ["ffprobe", "-v", "error", "-select_streams", "v:0",
         "-show_entries", "stream=width,height", "-of", "csv=p=0", str(path)],
        text=True,
    ).strip()
    vw, vh = (int(x) for x in probe.split(","))
    cmd = ["ffmpeg", "-v", "error", "-i", str(path),
           "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE)
    frame_bytes = vw * vh * 3
    n = 0
    assert proc.stdout is not None
    while True:
        buf = proc.stdout.read(frame_bytes)
        if not buf:
            break
        if len(buf) != frame_bytes:
            sys.exit(f"refs.py: truncated frame {n} ({len(buf)} bytes)")
        arr = np.frombuffer(buf, np.uint8).reshape(vh, vw, 3)
        # BOX to the panel size with the same filter as the stills (§2.4).
        im = Image.fromarray(arr).resize((W, H), Image.BOX)
        write_ppm(np.asarray(im), out_dir / f"{n:04d}.ppm")
        n += 1
    if proc.wait() != 0:
        sys.exit("refs.py: ffmpeg failed")
    return n


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--verify-only", action="store_true")
    ap.add_argument("--no-video", action="store_true",
                    help="skip the 759 video frames (static harness only)")
    args = ap.parse_args()

    verify_sources()
    verify_scale_sources()
    if args.verify_only:
        verify_derived()
        return

    REF.mkdir(parents=True, exist_ok=True)
    derived: list[Path] = []

    for view, src in VIEWS.items():
        out = REF / f"{view}.ppm"
        write_ppm(downscale(SRC / src), out)
        derived.append(out)
        print(f"refs.py: {view} <- {src} ({out.stat().st_size} bytes)")

    if not args.no_video:
        frames = decode_video(SRC / VIDEO, REF / "video_480")
        for p in sorted((REF / "video_480").glob("*.ppm")):
            derived.append(p)
        print(f"refs.py: decoded {frames} video frames at 480 (BOX)")

    def bottom(view):
        return {"text": {n: BOTTOM_RECTS[n] for n in BOTTOM_VIEW[view]},
                "spec": BOTTOM_SPEC}

    def road(view):
        if view == "driving":
            return {"absent": ROAD["absent"]}
        return {**{k: v for k, v in ROAD.items() if k != "absent"},
                "spec": ROAD_SPEC}

    masks = {
        "canvas": [W, H],
        "filter": "Source ICC to sRGB, then Pillow Image.BOX to 480; renders are native 480",
        "warning": "Historical diff thresholds were fitted to unconverted RGB; do not treat them as sRGB acceptance gates.",
        "views": {
            "driving": {
                "text": {**TEXT, **LABELS},
                "bottom": bottom("driving"),
                "road": road("driving"),
                "labels": LABELS,
                "annulus": ANNULUS,
                "s1": {"edge_bands": EDGE_BANDS, "exclude_rects": [CAP_RECT],
                       "cap_interior": CAP_INTERIOR,
                       "end_exclusion": GATES["end_exclusion"]},
                "objects": {"start_cap": CAP_RECT},
                "gates": GATES,
                "label_ink_rgb": LABEL_INK_RGB,
                "text_spec": TEXT_SPEC,
                "caption_ink_rgb": CAPTION_INK_RGB,
                "battery": {**BATTERY,
                            "soc_ink_rgb": BATTERY_SOC_GREEN,
                            "reku_ink_rgb": BATTERY_ACCENT},
                "top": {**TOP, "text_spec": TOP_TEXT_SPEC,
                        "icons": TOP_ICONS, "icon_spec": TOP_ICON_SPEC,
                        "conditional": CONDITIONAL,
                        "conditional_spec": CONDITIONAL_SPEC},
            },
            "driving-street": {
                "text": {**TEXT, **LABELS},
                "bottom": bottom("driving-street"),
                "road": road("driving-street"),
                "labels": LABELS,
                "annulus": ANNULUS,
                "s1": {"edge_bands": EDGE_BANDS, "exclude_rects": [CAP_RECT],
                       "cap_interior": CAP_INTERIOR,
                       "end_exclusion": GATES["end_exclusion"]},
                "objects": {"start_cap": CAP_RECT},
                "gates": GATES,
                "label_ink_rgb": LABEL_INK_RGB,
                "text_spec": TEXT_SPEC,
                "caption_ink_rgb": CAPTION_INK_RGB,
                "battery": {**BATTERY,
                            "soc_ink_rgb": BATTERY_SOC_GREEN,
                            "reku_ink_rgb": BATTERY_ACCENT},
                "top": {**TOP, "text_spec": TOP_TEXT_SPEC,
                        "icons": TOP_ICONS, "icon_spec": TOP_ICON_SPEC,
                        "conditional": CONDITIONAL,
                        "conditional_spec": CONDITIONAL_SPEC},
            },
        },
        "motion_only": MOTION_DELTA,
    }
    masks_path = REF / "masks.json"
    masks_path.write_text(json.dumps(masks, indent=2) + "\n")
    derived.append(masks_path)

    trace_path = REF / "trace.csv"
    if trace_path.is_file():
        derived.append(trace_path)
    lines = [f"{want}  {SRC / rel}" for rel, want in SOURCES.items()]
    lines += [f"{sha256(p)}  {p}" for p in derived]
    manifest = REF / "MANIFEST.sha256"
    manifest.write_text("\n".join(lines) + "\n")
    print(f"refs.py: wrote {manifest} ({len(lines)} entries)")


def verify_derived() -> None:
    manifest = REF / "MANIFEST.sha256"
    if not manifest.is_file():
        sys.exit(f"refs.py: missing {manifest}")
    bad = []
    for line in manifest.read_text().splitlines():
        want, path = line.split("  ", 1)
        p = Path(path)
        if not p.is_file():
            bad.append(f"missing {path}")
        elif sha256(p) != want:
            bad.append(f"changed {path}")
    if bad:
        sys.exit("refs.py: derived pin mismatch — aborting\n  " + "\n  ".join(bad))
    print(f"refs.py: manifest verified ({len(manifest.read_text().splitlines())} entries)")


if __name__ == "__main__":
    main()
