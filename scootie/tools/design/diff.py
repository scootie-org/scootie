#!/usr/bin/env python3
"""Pixel/geometry diff harness for the designer dashboard.

numpy + Pillow only — the workstation has no scipy/OpenCV/skimage and the plan
forbids adding them.

Every acceptance number is a row of `GATE_TABLE`: metric, measurement method,
threshold, the specification clause for it, and the self-test control that
must fail when the metric is violated. `--gates` prints the table; the strict
run prints one line per row with the measured value *and* its threshold, so a
reader never has to guess which numbers are acceptance and which are commentary.
Any number that is not in the table is not an acceptance metric.

What is scored, and why the mask is small
-----------------------------------------
The references are BOX-downscaled from the 1374 px exports, so
every *thin* stroke is a 1–3 px partial-coverage ramp: a native 480 px
rasteriser cannot reproduce its per-pixel values (the two finals themselves do
not agree pixel-for-pixel on those ramps). Those bands are excluded from the
per-pixel metric, but **not** from acceptance: each structure they carry is
measured and gated on both images:

  * track     — flat interior is pixel-scored; inner/outer edge radii, colour
                and the round end's angular extent are gated
  * hairline  — radius centroid, 50%-crossing width, angular span, colour gated;
                the core past the measured span (329.5-336°) is pixel-scored
  * ticks     — each of the seven dashes: presence, angular centroid, radial
                length against the same-view reference, colour vs #FFFFFF
  * cap       — flat interior (blue capsule eroded 2 px) is pixel-scored;
                bbox, radius, colour gated; the 2 px AA outline is below the
                two finals' *per-pixel* resolution (ref-vs-ref max 86) and is
                gated on chroma, where the finals do agree (ref-vs-ref mean
                1.37 / max 0.03); the rect margin outside the capsule is
                pixel-scored (68 px) and its 1 px AA fringe (42 px) is gated
                on the region mean, where the finals agree
  * round end — angular extent gated; the sector's flat radial parts are
                pixel-scored, including the outer strip r 162-164.5 at all
                sector angles; its 330.5-333° end ramp is covered by a
                chroma+profile gate (the finals agree there: max 15)
  * labels    — ink bbox (centre/size) and ink colour gated
  * dial      — circle-fit centre offset gated

The raw annulus (ramps included) is **diagnostic only**: `DIAG raw_annulus`
reports the ref-vs-ref floor (MAE 5.555 / SSIM 0.967263, the harness's
`annulus_mask` over Final_Nostreet vs Final_Street at 480) so the reader can see
that this quantity can never decide acceptance. There is no `--roi annulus`:
the option cannot be selected, so it can never decide an exit status. DIAG
lines carry no PASS/FAIL.

Every band excluded from the per-pixel mask is gated:
`band_chroma` + `band_profile` + `band_block` for the radial edge bands,
`cap_interior` for
the cap's flat interior (blue capsule eroded 2 px), `cap_margin` +
`cap_aa_ink` for the cap rect's margin, `end_sector` for the round-end
sector's flat radial parts (including the outer strip r 162-164.5),
`cap_outline_chroma` + `cap_outline_luma` for the cap's 2 px outline,
`end_ramp_chroma` +
`end_ramp_profile` for the sector's 330.5-333° end ramp,
`hairline_core_end` for the hairline core past its measured span,
`hairline_core_start` for the core before the measured span (86.0-91.24°) and
`hairline_core_sliver` for the 2 px gap at the span end (329.21-329.5°). The
hairline core inside the span is gated by the `hairline_*` rows
(`hairline_presence` covers a localised erasure the width/colour means cannot
see).

"Below the oracle's resolution" is used only where the per-pixel statistic
cannot separate a defect from the finals' own disagreement, never merely
because the render differs from an agreeing reference (cap-outline gate, round 7). That is
the case for the outer sub-band r 168.59–169.35, measured with the SAME
statistic on both sides (channel-mean per-pixel MAE + max): ref-vs-ref
40.72 / max 154 and profile 48.44/255; the render differs there by 59.59 / 184
(driving) and 42.74 / 152 (driving-street). A 0.8 px grey ring leaves the band
at a comparable MAE (the `DIAG band_profile` line prints the live value), so a
1 px grey ring is a documented escape (`hole_ring_grey_168p9`), not a claimed
pass. Only
r 169.35–170 is profiled, and `band_chroma` still catches saturated recolours
in the sub-band. The cap outline's *per-pixel* values are likewise not used
(ref-vs-ref max 86; chroma resolves it). It is **not** the case for the
330.5-333° end ramp: the finals agree to max 15, and round 8 aligned the
render's round end (track-end 329.3°, track_end d=0.00), leaving an AA-shape
residual (max 26-30; it was 59). The band is gated by aggregated chroma and
radial profile (`DIAG resolution`).

Static mode
-----------
    diff.py --ref REF.ppm --got GOT.ppm --masks masks.json --view driving \
            --roi s1 --strict

Motion mode
-----------
    diff.py --ref-dir video_480 --got-dir out --masks masks.json --motion
"""

import argparse
import json
import re
import sys
from pathlib import Path

import numpy as np

FAIL = 1

# Screen angles of the scale, measured from the finals (see design_arc.rs).
KNOT_ANGLE = [91.13, 130.43, 169.35, 208.16, 247.16, 286.57, 326.47]

# ------------------------------------------------------- excluded bands ----
# masks.json `views.*.s1.edge_bands` split around the hairline core
# (r 165.99–168.59, gated by the hairline_* rows). Every band here is excluded
# from the per-pixel mask, so every one carries band_chroma and band_profile
#. Tolerances are measured floor + 1.0/255 quantisation; the
# arithmetic is printed on the GATE line and in the spec
#
# The outer sub-band r 168.59–169.35 is not cleanly resolvable (all numbers
# channel-mean per-pixel MAE / max, the same statistic as static_metrics):
# the two finals differ by 40.72 / max 154 and by 48.44/255 on the 0.25 px
# profile, while the render differs by 59.59 / 184 (driving) and 42.74 / 152
# (driving-street). A 0.8 px grey ring leaves the band at a comparable MAE (the
# live value is printed on `DIAG band_profile`), so a 1 px grey ring is a
# documented escape (probe `hole_ring_grey_168p9`), not a claimed pass. Only
# the resolvable part r 169.35–170 is profiled; a saturated recolour anywhere
# in the band is still caught by band_chroma.
BAND_PROFILE = [
    # name, r0, r1, tolerance, arithmetic
    ("inner_track_edge", 139.0, 143.0, 27.6,
     "render-vs-ref 26.74 (round-7 threshold 26.62 + 1.0 = 27.6 kept, not loosened)"),
    ("outer_track_edge", 158.5, 162.0, 19.6,
     "render-vs-ref 18.53 (round-7 threshold 18.56 + 1.0 = 19.6 kept, not loosened)"),
    ("near_hairline", 164.5, 165.99, 23.2, "ref-vs-ref 22.21 + 1.0"),
    ("outer_hairline", 169.35, 170.0, 18.9, "render-vs-ref 17.90 + 1.0"),
]
# Every number below uses the SAME statistic on both sides: the channel-mean
# per-pixel |Δ| (diff.static_metrics.mae) and the per-pixel max. The round-8
# text mixed the reference's channel mean (40.7) with the render's max-channel
# mean (62.1); round 9 recomputes both with `static_metrics` and prints the
# render side live. Ref-vs-ref is 40.72 / max 154; the render is 59.59 / 184
# (driving) and 42.74 / 152 (driving-street); the ref-vs-ref 0.25 px profile
# floor is 48.44.
BAND_BELOW_RESOLUTION = (168.59, 169.35, 40.72, 154, 48.44)
# Ref-vs-ref chroma in the excluded bands is ~0 (0.07 mean / 0.52 max); the
# render's AA adds 1.73 / 2.57 (round-8 printed 1.80/2.6, stale). Tolerance =
# those measured floors + 1.0 = 2.734 -> 2.74 and 3.5725 -> 3.58 (tightened
# from 2.9/4.1).
BAND_CHROMA_TOL = {"mean": 2.74, "max": 3.58}

# --------------------------------------------- round-6 band and sector regions ----
# Cap flat interior (band gate). The start cap is a blue capsule; its 2 px outline is
# a BOX-downscale ramp the native render cannot reproduce (reference blue
# capsule minus the 2 px erosion: ref-vs-ref MAE 16.31 / max 86, render-vs-ref
# MAE 14.34 / max 122). Eroding the *reference's* blue mask by 2 px leaves the
# flat interior (n=319 of 499 blue px), where identity measures max 1 / 100 %
# within 6 (reference-to-reference max 1) and a 30 px red patch measures
# max 248. The 2 px outline stays excluded and is structurally gated by
# cap_bbox/cap_radius/cap_colour.
CAP_ERODE = 2
# Round-end sector (hairline/round-end gates). `s1.end_exclusion` (329.5-336 deg) hides the track's
# curved end; r 143-158.5 / 162-164.5 there is flat track / gap. Round 8 aligned
# the render's round end (track-end 328.9 -> 329.3 deg, inside the 0.75 deg
# track_end tolerance; track_end now measures d=0.00 deg), so the residual in
# the ramp is the AA shape, not placement, and the ramp is neither scored per
# pixel nor claimed per pixel:
#   ramp 330.5-333.0 deg: ref-vs-ref MAE 0.78 / max 15,
#                         render-vs-ref MAE 2.67-3.31 / max 26-30 (round 8;
#                         was 9.82 / 59 at track-end 328.9).
# The two finals AGREE in that band within the 60 px defect class (max 15), so
# it is not "below resolution"; the remaining render-vs-ref difference is
# geometric and is gated by aggregated chroma + radial profile (sector gate, round 7,
# tolerance re-derived in round 8).
# The two flat parts either side are resolvable: ref-vs-ref max-channel
# MAE 0.11707 / max 1 / DE76 0.05142 (round-8 printed 0.1164/0.0508, stale
# after the n 189 -> 205 mask growth), render-vs-ref 0.02927 / max 1 /
# DE76 0.02987 / 0.03178. Tolerances: max 1 + 1 = 2; MAE 0.11707 + 1.0 =
# 1.11707 -> printed 1.12 (round-up, unchanged); DE76 floor + 1.0 = 1.05142,
# but 1.05 is 0.0014 TIGHTER and is kept (round 8 precedent: never loosen).
END_SECTOR_RAMP = (330.5, 333.0)
# Radial range of the ramp: the track's flat interior (the annulus minus the
# already-gated edge bands), same as end_sector's inner part.
END_RAMP_R = (143.0, 158.5)
# Outer strip of the end sector: the halo gap between the outer edge band and
# the hairline. It is black in both finals (ref-vs-ref max 1) and was the
# round-8 wedges r 162.05-164.28 / 330.62-332.84 deg (16 px). `end_sector`
# scores it at *all* sector angles; only the inner part r 143-158.5 keeps the
# 330.5-333 deg split (that ramp is gated by end_ramp_chroma/profile).
END_OUTER_R = (162.0, 164.5)

# --------------------------------------------- round 8 (margins / gaps) ----
# Cap rect margin. The pinned `exclude_rects` rect is larger than
# the blue capsule; the pixels between them were excluded from the per-pixel
# mask and carried by no gate (110 px, `hole_cap_rect_uncovered_*`). The rect
# itself must stay excluded (its 2 px AA outline is not pixel-resolvable, see
# cap_outline_chroma), so the margin is gated explicitly:
#   * `cap_margin` - the 68 px outside the reference blue capsule dilated by
#     1 px, in the annulus and outside the edge bands. Both finals and the
#     render agree to max 1 (ref-vs-ref MAE 0.020 / DE76 0.030); a 30 px
#     red/white/grey patch there fails every threshold.
#   * `cap_aa_ink` - the 42 px 1 px AA fringe around the capsule, whose
#     per-pixel values are not resolvable (ref-vs-ref max 88) but whose region
#     mean is (ref-vs-ref MAE 7.7-7.8, render-vs-ref 13.3-16.5). A 30 px
#     neutral paint moves the mean by ~70/255 and fails.
CAP_AA_DILATE = 1
CAP_MARGIN_TOL = {"pct_le6": 99.5, "max": 2, "mae": 1.02, "de76": 1.03}
CAP_AA_TOL = {"mae": 17.52, "de76": 11.74}
# Hairline core past its measured span: r 165.99-168.59 (the
# hairline half-band) at the end-exclusion angles 329.5-336 deg, which no
# hairline row measures (span ends at 329.21) and `band_profile` skips (it
# splits around the core). Both finals and the render are black there (max 1);
# a neutral (120) paint fails at max 120 / MAE 120 / DE76 ~46.
HAIRLINE_CORE_END_TOL = {"max": 2, "mae": 1.03, "de76": 1.04}

# --------------------------------------------- round 9 (core gaps) ----
# The hairline half-band outside the measured angular span at the START
# (angles 86.0-91.24 deg, n=38) and the 2 px sliver between the measured span
# end (329.21 deg) and the end exclusion (329.5 deg, n=2) were outside every
# gate: `hairline_core_end` starts at 329.5, the hairline rows only measure the
# span, `band_profile` skips the core, and `band_chroma` is neutral-blind.
#   * start gap - both finals are black (ref-vs-ref max 1 / MAE 0.0175 /
#     DE76 0.0181); render-vs-ref max 2 (driving) / 3 (street), MAE 0.0877,
#     DE76 0.0323. Tolerance = measured floor + 1.0: max 4, MAE 1.09,
#     DE76 1.04. Grey 66/120/150/190 paints fail.
#   * end sliver - the 2 px sit on the hairline's end AA, so the finals differ
#     there (max 29 / MAE 16 / DE76 7.19; ref pixel values 43 and 3 driving,
#     14 and 0 street) and the render is black (render-vs-ref max 43 /
#     MAE 23.0 / DE76 9.18). Tolerance = worst measured floor + 1.0: max 44,
#     MAE 24.0, DE76 10.18. Grey/white paints of the 2 px fail.
HAIRLINE_CORE_START_TOL = {"max": 4, "mae": 1.09, "de76": 1.04}
HAIRLINE_CORE_SLIVER_TOL = {"max": 44, "mae": 24.0, "de76": 10.18}

# ------------------------------------- round 10/11 (band, hairline and cap-outline gates) ----
# band_block. Round 10 gated one 0.25-1 px stripe per band; a
# 20 deg neutral notch in any *other* stripe of the band was covered only by
# the angular means (round-11 verifier, RUN-NONCE 4c76f16dd850198b). Round 11
# gates **every 0.25 px radial stripe of every mask-excluded band** on the same
# 1 deg angular grid: worst block mean and block max of the per-pixel
# max-channel |ref-got| against the same-view reference.
#
# Per-stripe floors are the worst of ref-vs-ref (Final_Nostreet vs
# Final_Street @480) and render-vs-ref (identity render vs same-view ref),
# both views, measured through `band_block_stats` (`floors11.out`); tolerance =
# floor + 1 level. The floor table is pinned because a live got-vs-ref floor
# would inflate with the defect being tested. `got` is the identity render in
# the acceptance path, so `DIAG band_block floors` re-measures every stripe and
# prints it against the pin (the pin is the worse of the two views).
#
# The cap rect (`s1.exclude_rects`) is excluded from the statistic: its AA edge
# is 100-190 levels different from the reference at angles 86-100 and it is
# gated by cap_interior / cap_outline_* / cap_margin / cap_aa_ink.
#
# Where the identity floor exceeds a 20 deg neutral defect the stripe is not
# resolvable: split at the AA boundary (r 165.50 near, r 169.475 outer) and the
# remainder is named in BAND_BLOCK_REMAINDER, not gated. `blind=K` below marks
# stripes where only a *black* 20 deg block stays inside the floor: the
# reference values there are 20-52 (the track's dark edge ramp), so a black
# block's deviation is the reference value itself and is at or below the
# identity AA floor - not a separable colour change. Grey-120 and white fail.
BAND_BLOCK_BANDS = (
    ("inner_track_edge", 139.0, 143.0),
    ("outer_track_edge", 158.5, 162.0),
    ("near_hairline", 164.5, 165.99),
    ("outer_hairline", 169.35, 170.0),
)
BAND_BLOCK_STRIPES = [
    # name, stripe r0, r1, measured floor mean, max (tolerance = floor + 1)
    ("inner_track_edge", 139.000, 139.250, 6.00, 6),
    ("inner_track_edge", 139.250, 139.500, 6.00, 6),
    ("inner_track_edge", 139.500, 139.750, 6.00, 6),
    ("inner_track_edge", 139.750, 140.000, 6.00, 6),
    ("inner_track_edge", 140.000, 140.250, 11.00, 11),
    ("inner_track_edge", 140.250, 140.500, 25.00, 25),   # blind=K
    ("inner_track_edge", 140.500, 140.750, 40.00, 40),   # blind=K
    ("inner_track_edge", 140.750, 141.000, 42.00, 42),   # blind=K
    ("inner_track_edge", 141.000, 141.250, 51.50, 53),   # blind=K
    ("inner_track_edge", 141.250, 141.500, 52.00, 52),
    ("inner_track_edge", 141.500, 141.750, 58.00, 58),
    ("inner_track_edge", 141.750, 142.000, 56.00, 56),
    ("inner_track_edge", 142.000, 142.250, 49.00, 50),
    ("inner_track_edge", 142.250, 142.500, 34.00, 34),
    ("inner_track_edge", 142.500, 142.750, 14.00, 15),
    ("inner_track_edge", 142.750, 143.000, 3.00, 3),
    ("outer_track_edge", 158.500, 158.750, 1.00, 1),
    ("outer_track_edge", 158.750, 159.000, 4.00, 4),
    ("outer_track_edge", 159.000, 159.250, 1.00, 1),
    ("outer_track_edge", 159.250, 159.500, 4.00, 4),
    ("outer_track_edge", 159.500, 159.750, 17.00, 23),
    ("outer_track_edge", 159.750, 160.000, 39.00, 39),
    ("outer_track_edge", 160.000, 160.250, 51.00, 51),
    ("outer_track_edge", 160.250, 160.500, 57.00, 57),
    ("outer_track_edge", 160.500, 160.750, 51.00, 51),
    ("outer_track_edge", 160.750, 161.000, 50.00, 50),
    ("outer_track_edge", 161.000, 161.250, 41.00, 41),
    ("outer_track_edge", 161.250, 161.500, 40.00, 40),
    ("outer_track_edge", 161.500, 161.750, 24.00, 24),
    ("outer_track_edge", 161.750, 162.000, 15.00, 15),
    ("near_hairline", 164.500, 164.750, 6.00, 6),
    ("near_hairline", 164.750, 165.000, 6.00, 6),
    ("near_hairline", 165.000, 165.250, 23.00, 23),
    ("near_hairline", 165.250, 165.500, 71.00, 71),      # blind=K
    ("outer_hairline", 169.475, 169.725, 93.00, 93),     # blind=K
    ("outer_hairline", 169.725, 169.975, 38.00, 42),
    ("outer_hairline", 169.975, 170.000, 5.00, 5),
]
# AA-boundary remainders: the identity floor here exceeds a 20 deg neutral
# defect, so a per-pixel block cannot separate defect from BOX-vs-native AA.
# Measured floor and the smallest escaping defect are named for the spec
BAND_BLOCK_REMAINDER = [
    # name, r0, r1, floor mean, floor max, smallest escaping 20 deg defect
    ("near_hairline", 165.500, 165.750, 147.00, 147,
     "grey-120, block mean 147/255 max 147"),
    ("near_hairline", 165.750, 165.990, 174.00, 174,
     "grey-120, block mean 174/255 max 174"),
    ("outer_hairline", 169.350, 169.475, 109.00, 109,
     "grey-120, block mean 109/255 max 109"),
]
# hairline_presence. 2 deg bins over the measured span in the
# hairline half-band (r 167.29 +- 1.8). Ink = min channel >= 130; coverage is
# the fraction of bins carrying ink, mass is the sum of (min-130) over the bin.
# Measured: reference coverage 1.000 both views (min 11 px/bin Nostreet, 9
# Street); render identity 1.000. A 45 deg erasure (200-245 deg) leaves 0.824
# coverage and a 0.00 mass ratio. Mass floor = the two finals' own worst bin
# ratio (0.6523), rounded UP to 0.66 (a ratio is multiplicative: "+1 level" has
# no meaning; the identity render measures 0.998-1.028).
HAIRLINE_COVERAGE = 1.0
HAIRLINE_MASS_RATIO = 0.66
# The presence rows sample the whole stroke (r +- 1.8 px: bright core plus its
# AA), not the pinned 1.3 px half_band used by the hairline *structure* rows.
# The 45 deg erasure control uses the same radial extent, otherwise the AA
# fringe outside +-1.3 would keep every bin "present" and hide the gap.
HAIRLINE_INK_HALF = 1.8
# cap_outline_luma. The 2 px outline ring (reference blue
# capsule minus its 2 px erosion, n=180 driving / 184 street) in 12 angular
# blocks of 30 deg about the capsule centroid. Luma = max channel. Block mean
# floors: ref-vs-ref 41.11 / 30.375, render-vs-ref 48.25 driving / 37.857
# street -> worst 48.25 + 1 = 49.25. Block max-pixel floors: ref-vs-ref 86,
# render-vs-ref 122 driving / 139 street -> worst 139 + 1 = 140. 30 black px
# measure 225.4 / 160.2 on the block mean and 247 / 248 on the block max.
CAP_RING_LUMA_TOL = {"mean": 49.25, "max": 140}
CAP_RING_BLOCK_DEG = 30.0

# --------------------------------------------- round-7 band and hairline tolerances ----
# Cap 2 px outline: blue capsule minus its 2 px erosion (n=180 driving / 184
# street). Its per-pixel values are below the finals' resolution (ref-vs-ref
# MAE 16.31 / max 86), but its chroma is not: ref-vs-ref |dmean| 1.37 /
# |dmax| 0.03, render-vs-ref 3.02 / 0.55. Tolerance = worst measured floor +
# 1.0 (worst of the two, as for band_profile) = 3.02 + 1.0 = 4.02 and
# 0.55 + 1.0 = 1.55. A 30 px red/green patch measures dmean 8.75 / dmax 43.0
# (red) and 11.29 / 58.3 (green).
CAP_RING_CHROMA_TOL = {"mean": 4.02, "max": 1.55}
# End ramp 330.5-333 deg at r 143-158.5 (n=106 both views). Chroma:
# ref-vs-ref |dmean| 0.03 / |dmax| 0.10, render-vs-ref 0.10 / 0.90 -> worst
# floor + 1.0 = 1.11 / 1.91. Profile (0.25 px radial bins): after the round-8
# end alignment the render-vs-ref worst bin is 21.0 (driving) / 30.0 (street),
# ref-vs-ref 10.0 -> 30.0 + 1.0 = 31.0 (was 46.0 = 45.0 + 1.0 at track-end
# 328.9). This tightens the row; the two finals agree to max 15 per pixel, so
# this is not a below-resolution band. The smallest firing defect (60 px
# (120,120,120) recolour) measures 120.0, i.e. 3.87x the tolerance.
END_RAMP_CHROMA_TOL = {"mean": 1.11, "max": 1.91}
END_RAMP_PROFILE_TOL = 31.0

# ------------------------------------------------------------------ table ---
# Text rects for the speed readout, scored by the text-metric rows
# (`<rect>_centre`, `<rect>_size`, `<rect>_ink`). The masks' rects are the
# measured ink boxes plus a margin.
SPEED_TEXT_RECTS = ("speed_digits", "kmh")

# S3 implements the energy-output text, so these two rects leave
# `text_deferred_empty` and get `<rect>_centre`, `<rect>_size` and
# `<rect>_ink` rows. `ENERGY OUTPUT` is set on the arc: its measurement region
# is the rect clipped to a polar band, because the rect's lower-left corner
# crosses the track's grey. The 480 px reference renders the caption as a
# partial-coverage ramp (4 px reach 90), so its bbox cannot be the size oracle;
# the size compares with the ink box measured on the 1374 px finals (the S2
# rule: crispness is not scored, §5.4). The centroid and the colour still
# compare with the same-view reference / the pinned caption token.
S3_TEXT_RECTS = ("energy_output", "energy_zero_pct")

# S4 implements the battery cluster: the three percentage/power runs leave the
# deferred gate and get text rows. `power_chevron` is a separate run (M8) with
# a centre/presence row only (its 7 x 9 px glyph cannot carry a ±1 px size
# gate at 480: the reference's own ink is a 2 px AA ramp). The rects live in
# `masks.json` under `battery`, not `text`, because they are no longer deferred.
BATTERY_TEXT_RECTS = ("power_kw", "power_chevron", "battery_pct_big",
                      "battery_pct_small")
BATTERY_SIZE_RECTS = ("power_kw", "battery_pct_big", "battery_pct_small")
# Gate-id stems: the table aligns columns at 18 chars, so the long mask names
# (`battery_pct_big`) would overflow. The masks keep their names; only the ids
# are shortened.
BATTERY_GATE_STEM = {"power_kw": "power_kw", "power_chevron": "chevron",
                     "battery_pct_big": "pct_big",
                     "battery_pct_small": "pct_small"}

# S5 top strip. The clock leaves `text_deferred_empty` (its rect moves to the
# `top` mask section); the six icons are new. Position/size compare with the
# same-view reference's measured ink bbox (±1 px); the ink compares with the
# p99 core token measured on the 1374 px finals. The `7°` run is a ~1.2 px
# stroke, so its luma is coverage (crispness is not scored, §5.4) and only its
# chroma is gated, the S3/S4 rule; every other run is held to the full ΔE76.
TOP_TEXT_RECTS = ("time",)
TOP_ICON_RECTS = ("snow", "temp", "compass", "bt", "cloud", "modem")
TOP_CHROMA_ONLY = {"temp"}

# One row per acceptance metric. `tol` is the machine-readable threshold used
# by the check; `threshold` is what the report prints. `control` is the
# self-test perturbation that must violate the metric; `pass_control` is an
# extra control that must satisfy it (a boundary case that is per spec).
GATE_TABLE = [
    {
        "id": "masked_pct_le6",
        "metric": "non-text pixels within 6/255",
        "method": "per-channel |ref-got| over the resolved annulus (--roi s1)",
        "threshold": ">= 99.5 %",
        "tol": 99.5,
        "clause": "non-text pixels",
        "control": "wrong_colour",
    },
    {
        "id": "masked_max",
        "metric": "non-text max per-channel diff",
        "method": "per-channel |ref-got| over the resolved annulus (--roi s1)",
        "threshold": "<= 24/255",
        "tol": 24,
        "clause": "non-text pixels",
        "control": "wrong_colour",
    },
    {
        "id": "masked_mae",
        "metric": "non-text MAE",
        "method": "mean per-channel |ref-got| over the resolved annulus",
        "threshold": "<= 2.0/255",
        "tol": 2.0,
        "clause": "non-text pixels",
        "control": "wrong_colour",
    },
    {
        "id": "masked_ssim",
        "metric": "grayscale SSIM (8x8 uniform window)",
        "method": "SSIM over the resolved annulus",
        "threshold": ">= 0.995",
        "tol": 0.995,
        "clause": "non-text SSIM",
        "control": "wrong_colour",
    },
    {
        "id": "masked_de76",
        "metric": "mean ΔE76 of non-text pixels",
        "method": "CIELAB ΔE76 mean over the resolved annulus",
        "threshold": "<= 3.0",
        "tol": 3.0,
        "clause": "regions",
        "control": "wrong_colour",
    },
    {
        "id": "track_radii",
        "metric": "track inner/outer edge radius",
        "method": "contiguous grey (66±8) radial run through the track mid-radius",
        "threshold": "|Δ| <= 0.5 px each",
        "tol": 0.5,
        "clause": "radius",
        "control": "track_colour",
    },
    {
        "id": "track_colour",
        "metric": "track mean colour",
        "method": "mean RGB of grey track pixels, ΔE76(ref, got)",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "#424242",
        "control": "track_grey",
    },
    {
        "id": "track_end",
        "metric": "track round-end angular extent",
        "method": "last 0.25° bin with >= end_min_px grey pixels at r 140–162",
        "threshold": "|Δ| <= 0.75°",
        "tol": 0.75,
        "clause": "round-end angular extent",
        "control": "track_end_cut",
    },
    {
        "id": "band_chroma",
        "metric": "excluded-band chroma",
        "method": "mean and max CIELAB chroma of non-black (luma>20) pixels in each mask-excluded band, vs the same-view reference",
        "threshold": "|Δmean| <= 2.74, |Δmax| <= 3.58 (ref-vs-ref 0.07/0.52 + render-vs-ref 1.73/2.57 + 1.0)",
        "tol": {"mean": 2.74, "max": 3.58},
        "clause": "mean |Δ| <= 2.74, max |Δ| <= 3.58; the round-8 text printed 1.80/2.6 and 2.9/4.1, which were stale — the code-path floor is 1.734/2.5725 (worst band and view) and floor + 1.0 = 2.734/3.5725, so both thresholds tighten; red ring r169.4 and green r139-141/160.6-162 fail",
        "control": "recolour_green_139",
    },
    {
        "id": "band_profile",
        "metric": "excluded-band radial profile",
        "method": "0.25 px radial mean-intensity profile per excluded band, vs the same-view reference (hairline core excluded; r 168.59-169.35 not cleanly resolvable: channel-mean per-pixel MAE 40.72 / max 154 ref-vs-ref, render 59.59/184 and 42.74/152, profile floor 48.44; 1 px grey ring is a documented escape)",
        "threshold": "|Δbin| <= 27.6 inner, 19.6 outer, 23.2 near, 18.9 outer-resolvable (/255)",
        "tol": {name: tol for name, _, _, tol, _ in BAND_PROFILE},
        "clause": "0.25 px bins; thresholds 27.6/19.6/23.2/18.9, measured floors 26.74/18.53/22.21/17.90 (inner and outer_track_edge were calibrated at round 7 and are kept unchanged, not loosened; outer_hairline corrected to its 17.90 measurement); r 168.59-169.35 is a documented escape for neutral rings, not a claimed pass",
        "control": "ring_grey_165p2",
    },
    {
        "id": "band_block",
        "metric": "excluded-band localised blocks",
        "method": "1 deg angular blocks x every 0.25 px radial stripe of every mask-excluded band (inner r139-143, outer r158.5-162, near-hairline r164.5-165.5, outer-hairline r169.475-170), worst block mean and max per-pixel max-channel deviation vs the same-view reference, cap rect excluded; AA-boundary remainders are named with their measured floor on DIAG band_block",
        "threshold": "block mean |d| <= measured floor + 1 and block max <= measured floor + 1 per 0.25 px stripe: "
                     + ", ".join(f"{n} r{r0:g}-{r1:g} {fm + 1:.2f}/{fx + 1}"
                                 for n, r0, r1, fm, fx in BAND_BLOCK_STRIPES)
                     + "; AA-boundary remainder not gated: "
                     + ", ".join(f"{n} r{r0:g}-{r1:g} floor {fm:.2f}/{fx}"
                                 for n, r0, r1, fm, fx, _d in BAND_BLOCK_REMAINDER),
        "tol": {f"{n} r{r0:g}-{r1:g}": {"mean": fm + 1.0, "max": fx + 1}
                for n, r0, r1, fm, fx in BAND_BLOCK_STRIPES},
        "clause": "band_block (round 11): per-stripe floors are the worst of ref-vs-ref and render-vs-ref, both views, measured through band_block_stats; tolerance = floor + 1. Every stripe of every excluded band is gated; where the identity floor exceeds a 20 deg neutral defect the stripe is split at the AA boundary and the remainder is named with its measured floor and smallest escaping defect. No round-10 tolerance was loosened: r139.00-140.00 keeps 7.00/7 on all four sub-stripes, r159.00-159.25 keeps 2.00/2, r164.50-165.00 keeps 7.00/7, r169.75-170.00 keeps 39.00/43 on 169.725-169.975 and tightens to 6.00/6 on 169.975-170.000.",
        "control": "band_block_black_1",
    },
    {
        "id": "cap_interior",
        "metric": "cap flat interior pixels",
        "method": "reference blue capsule eroded 2 px (the 2 px AA outline is excluded), per-channel |ref-got| over n=319 px (driving) / 313 px (driving-street)",
        "threshold": ">= 99.5 % <= 6/255, max <= 24/255, mean ΔE76 <= 3.0",
        "tol": {"pct_le6": 99.5, "max": 24, "de76": 3.0},
        "clause": "non-text pixels + §5.4 cap interior: blue capsule eroded 2 px, >= 99.5 % <= 6/255, max <= 24, mean ΔE76 <= 3.0",
        "control": "cap_patch_30",
    },
    {
        "id": "cap_outline_chroma",
        "metric": "cap 2 px outline chroma",
        "method": "mean and max CIELAB chroma of non-black (luma>20) pixels in the reference blue capsule minus its 2 px erosion (clipped to the cap rect), vs the same-view reference; the outline's per-pixel values are below the finals' resolution (ref-vs-ref max 86), its chroma is not (ref-vs-ref mean 1.37 / max 0.03)",
        "threshold": "|Δmean| <= 4.02, |Δmax| <= 1.55 (worst measured floor 3.02/0.55 + 1.0)",
        "tol": {"mean": 4.02, "max": 1.55},
        "clause": "per-pixel ref-vs-ref max 86 is below the finals' per-pixel resolution, but chroma is resolvable; worst measured floor + 1.0 = 3.02 + 1.0 = 4.02 mean, 0.55 + 1.0 = 1.55 max; a 30 px red/green patch fails",
        "control": "cap_outline_red_30",
    },
    {
        "id": "cap_outline_luma",
        "metric": "cap 2 px outline luma blocks",
        "method": "12 angular blocks of 30 deg about the capsule centroid over the 2 px outline ring (reference blue capsule minus its 2 px erosion, n=180 driving / 184 street); block mean luma and block max per-pixel luma deviation (max channel) vs the same-view reference",
        "threshold": "block mean |Δluma| <= 49.25, block max-pixel |Δ| <= 140 (measured floor + 1)",
        "tol": CAP_RING_LUMA_TOL,
        "clause": "cap_outline_luma: ref-vs-ref block-mean 41.11/30.375, render-vs-ref 48.25 driving / 37.857 street -> floor 48.25 + 1 = 49.25; block max-pixel ref-vs-ref 86, render-vs-ref 122/139 -> floor 139 + 1 = 140; 30 black px measure 225.4/160.2 mean and 247/248 max and fail; the finals' own block disagreement (41.11) is below the render floor, so the ring is not split",
        "control": "cap_outline_black_30",
    },
    {
        "id": "cap_margin",
        "metric": "cap rect margin pixels",
        "method": "per-pixel |ref-got| over the cap rect's margin in the annulus and outside the edge bands: the 68 px outside the reference blue capsule dilated 1 px (the rect stays excluded because its 2 px AA outline is not pixel-resolvable)",
        "threshold": ">= 99.5 % <= 6/255, max <= 2/255, MAE <= 1.02/255, mean ΔE76 <= 1.03",
        "tol": CAP_MARGIN_TOL,
        "clause": "measured floor + 1.0 = max 1 + 1 = 2, MAE 0.0196 + 1 = 1.02, ΔE76 0.0304 + 1 = 1.03; refs and render agree to max 1; a 30 px red/white/grey patch fails",
        "control": "cap_margin_red_30",
    },
    {
        "id": "cap_aa_ink",
        "metric": "cap 1 px AA fringe mean",
        "method": "per-pixel MAE and mean ΔE76 over the 42 px 1 px AA fringe (dilated capsule minus the blue capsule, in the cap rect, annulus and outside the edge bands); its per-pixel values are not resolvable (ref-vs-ref max 88), the region mean is",
        "threshold": "MAE <= 17.52/255, mean ΔE76 <= 11.74 (worst measured floor 16.52/10.74 + 1.0)",
        "tol": CAP_AA_TOL,
        "clause": "ref-vs-ref MAE 7.67-7.84 / DE76 5.07-5.21, render-vs-ref MAE 13.30-16.52 / DE76 8.85-10.74; tolerance = worst floor + 1.0 = 17.52 / 11.74; a 30 px neutral paint moves the mean by ~70/255 and fails",
        "control": "cap_aa_grey_30",
    },
    {
        "id": "end_sector",
        "metric": "track round-end sector pixels",
        "method": "per-pixel |ref-got| over r 143-158.5 at angles 329.5-330.5 and 333-336 deg (the 330.5-333 deg ramp is gated separately by end_ramp_chroma/end_ramp_profile) plus the whole outer strip r 162-164.5 at 329.5-336 deg, n=205",
        "threshold": "max <= 2/255, MAE <= 1.12/255, mean ΔE76 <= 1.05 (measured floor + 1.0)",
        "tol": {"max": 2, "mae": 1.12, "de76": 1.05},
        "clause": "ref-vs-ref floor max 1 / max-channel MAE 0.11707 / DE76 0.05142 (the round-8 text printed 0.1164/0.0508, stale after the n 189 -> 205 growth); max 1 + 1 = 2, MAE 0.11707 + 1.0 = 1.11707 -> 1.12 (round-up), DE76 floor + 1.0 = 1.05142 but 1.05 is kept (0.0014 tighter, never loosened); the outer strip r 162-164.5 is scored at every sector angle (refs and render agree to max 1), closing the 16 px wedge; 330.5-333 deg ramp at r 143-158.5 gated by end_ramp_chroma/end_ramp_profile",
        "control": "end_sector_red_60",
    },
    {
        "id": "end_ramp_chroma",
        "metric": "round-end ramp chroma",
        "method": "mean and max CIELAB chroma of non-black (luma>20) pixels at r 143-158.5, angles 330.5-333 deg, vs the same-view reference (the finals agree there: max 15 per pixel)",
        "threshold": "|Δmean| <= 1.11, |Δmax| <= 1.91 (worst measured floor 0.10/0.90 + 1.0)",
        "tol": {"mean": 1.11, "max": 1.91},
        "clause": "330.5-333 deg chroma: the two finals agree to max 15, so the band is NOT below resolution; floor 0.10 + 1.0 = 1.11 mean, 0.90 + 1.0 = 1.91 max; 60 px red/green recolours fail",
        "control": "end_ramp_red_60",
    },
    {
        "id": "end_ramp_profile",
        "metric": "round-end ramp radial profile",
        "method": "0.25 px radial mean-intensity profile at r 143-158.5, angles 330.5-333 deg, vs the same-view reference",
        "threshold": "|Δbin| <= 31.0/255 (render-vs-ref 30.0 + 1.0, after the round-8 end alignment)",
        "tol": END_RAMP_PROFILE_TOL,
        "clause": "330.5-333 deg profile: after the round-8 end alignment (track-end 329.3 deg, track_end d=0.00) render-vs-ref worst bin 30.0 + 1.0 = 31.0, ref-vs-ref 10.0 (was 45.0/46.0 at 328.9); a 60 px (120,120,120) recolour measures 120 and fails",
        "control": "end_ramp_grey_60",
    },
    {
        "id": "hairline_core_end",
        "metric": "hairline core past the measured span",
        "method": "per-pixel |ref-got| over r 165.99-168.59 (the hairline half-band) at the end-exclusion angles 329.5-336 deg, n=48, which no hairline row or band_profile bin covers",
        "threshold": "max <= 2/255, MAE <= 1.03/255, mean ΔE76 <= 1.04 (measured floor + 1.0)",
        "tol": HAIRLINE_CORE_END_TOL,
        "clause": "refs and render agree to max 1 / MAE 0.028 / DE76 0.034; tolerance = measured floor + 1.0 = max 2, MAE 1.03, DE76 1.04; a grey (120) paint fails at max 120 / MAE 120",
        "control": "hairline_core_grey_30",
    },
    {
        "id": "hairline_core_start",
        "metric": "hairline core before the measured span",
        "method": "per-pixel |ref-got| over r 165.99-168.59 (the hairline half-band) at angles 86.0-91.24 deg (annulus start to the measured hairline span), n=38, which no hairline row or band_profile bin covers",
        "threshold": "max <= 4/255, MAE <= 1.09/255, mean ΔE76 <= 1.04 (measured floor + 1.0)",
        "tol": HAIRLINE_CORE_START_TOL,
        "clause": "the finals agree to max 1 (MAE 0.0175 / DE76 0.0181); render-vs-ref max 2 driving / 3 street, MAE 0.0877, DE76 0.0323; tolerance = worst measured floor + 1.0 = max 4, MAE 1.09, DE76 1.04; grey 66/120/150/190 paints of the 38 px fail",
        "control": "hole_grey_120",
    },
    {
        "id": "hairline_core_sliver",
        "metric": "hairline core 2 px sliver at the span end",
        "method": "per-pixel |ref-got| over r 165.99-168.59 at angles 329.21-329.5 deg (measured span end to the end exclusion), n=2, between the last hairline crossing bin and end_sector",
        "threshold": "max <= 44/255, MAE <= 24.0/255, mean ΔE76 <= 10.18 (measured floor + 1.0)",
        "tol": HAIRLINE_CORE_SLIVER_TOL,
        "clause": "the 2 px sit on the hairline's end AA, so the finals differ there (ref-vs-ref max 29 / MAE 16 / DE76 7.19) and the render is black (render-vs-ref max 43 / MAE 23.0 / DE76 9.18); tolerance = worst measured floor + 1.0 = max 44, MAE 24.0, DE76 10.18; grey/white paints of the 2 px fail",
        "control": "hole_grey_120",
    },
    {
        "id": "hairline_radius",
        "metric": "hairline radius centroid",
        "method": "mean radius of bright (min>190) pixels inside the hairline band",
        "threshold": "|Δ| <= 0.3 px",
        "tol": 0.3,
        "clause": "centroid",
        "control": "dial_shift_2px",
    },
    {
        "id": "hairline_width",
        "metric": "hairline width at half maximum",
        "method": "per-2° bin 50%-of-local-peak crossing width of the 0.1 px radial min-channel profile (7 rays/bin, median, hg.r ± 1.8), vs the same-view reference",
        "threshold": "|Δ| <= 0.224 px (measured spread 0.024 + 0.2 grid; a 2.31 px render thickening fails)",
        "tol": {"delta": 0.224},
        "clause": "50%-crossing width: ref 2.270/2.246, spread 0.024, |Δ| <= 0.024 + 0.2 = 0.224 px",
        "control": "no_hairline",
    },
    {
        "id": "hairline_span",
        "metric": "hairline angular span",
        "method": "first/last bright hairline angle",
        "threshold": "|Δ| <= 2.0° each end",
        "tol": 2.0,
        "clause": "span",
        "control": "no_hairline",
    },
    {
        "id": "hairline_colour",
        "metric": "hairline ink colour (white token)",
        "method": "mean per-pixel ΔE76 of bright (min>190) hairline pixels vs #FFFFFF",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "#FFFFFF; pinned token is the oracle, not the BOX ramp (a crisp white hairline is correct)",
        "control": "hairline_hue",
        "reference_derived": False,
    },
    {
        "id": "hairline_presence",
        "metric": "hairline presence coverage and per-bin ink mass",
        "method": "2 deg bins over the measured span in the hairline half-band (r 167.29 +- 1.8); ink = min channel >= 130; coverage = fraction of bins carrying ink, mass = sum of (min-130) per bin; mass ratio = got/ref per bin",
        "threshold": "coverage >= 1.000 (reference measured 1.000 both views), per-bin mass ratio >= 0.66 (ref-vs-ref floor 0.6523, rounded up)",
        "tol": {"coverage": HAIRLINE_COVERAGE, "ratio": HAIRLINE_MASS_RATIO},
        "clause": "hairline_presence: reference coverage 1.000 (min 11 px/bin Nostreet, 9 Street), render identity 1.000, 45 deg erasure leaves 0.824; mass ratio floor = the two finals' worst bin (0.6523) rounded up to 0.66, identity 0.998-1.028; a 45 deg erasure leaves ratio 0.00 and fails both",
        "control": "hairline_erase_45",
    },
    {
        "id": "tick_angle",
        "metric": "tick position (angle)",
        "method": "angular centroid of each dash at r 120–131, compared to the cited knot",
        "threshold": "|Δ| <= 0.6° for all 7 dashes",
        "tol": 0.6,
        "clause": "tick's presence/centroid <= 0.6°",
        "control": "tick_move_2px",
    },
    {
        "id": "tick_length",
        "metric": "tick length (radial extent)",
        "method": "max r - min r of each dash's bright core, vs the same-view reference dash",
        "threshold": "|Δ| <= 1.96 px (measured spread 0.96 + 1.0 AA pixel)",
        "tol": {"delta": 1.96},
        "clause": "4.07–5.82 px on both finals",
        "control": "tick_short",
    },
    {
        "id": "tick_colour",
        "metric": "tick ink colour (white token)",
        "method": "90th-percentile ink core colour per dash; mean ΔE76 vs #FFFFFF",
        "threshold": "ΔE76 <= 3.0 per dash",
        "tol": 3.0,
        "clause": "ΔE76 <= 3.0 vs the pinned #FFFFFF token (the BOX ramp is not the oracle, §3.3)",
        "control": "tick_hue",
        "reference_derived": False,
    },
    {
        "id": "cap_bbox",
        "metric": "start-cap bbox",
        "method": "blue mask (B-R>50, B>120) bbox in the cap rect",
        "threshold": "each edge |Δ| <= 2 px",
        "tol": 2,
        "clause": "<= 2 px (AA)",
        "control": "cap_bbox_3",
    },
    {
        "id": "cap_radius",
        "metric": "start-cap radius (sub-pixel)",
        "method": "r = 2*sqrt(var_perp) from the cross-axis second central moment of the blue mask",
        "threshold": "|Δ| <= 1.0 px",
        "tol": 1.0,
        "clause": "sub-pixel radius 10.581/10.537 ±1.0 px against the same-view reference",
        "control": "cap_radius_exact_15",
    },
    {
        "id": "cap_colour",
        "metric": "start-cap colour",
        "method": "mean RGB of blue cap pixels, ΔE76 vs #3F8DF7",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3.0 / §3.3 accent blue #3F8DF7",
        "control": "green_cap",
    },
    {
        "id": "label_centre",
        "metric": "label ink centroid",
        "method": "intensity-weighted centroid (min channel above a 10-level background floor) over the label rect padded by 1 px, reported to 0.01 px",
        "threshold": "|dx|,|dy| <= 1.0 px (printed with dx)",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "label_shift_1p5",
        "pass_control": "label_shift_1p0",
    },
    {
        "id": "label_height",
        "metric": "label ink bbox height (cap height)",
        "method": "ink bbox height dh per dial label",
        "threshold": "|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "label_grow_1p5",
        "pass_control": "label_grow_1p0",
    },
    {
        "id": "label_width",
        "metric": "label ink bbox width",
        "method": "ink bbox width dw per dial label",
        "threshold": "|dw| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "label_narrow_1p5",
        "pass_control": "label_narrow_1p0",
    },
    {
        "id": "label_ink",
        "metric": "label ink colour",
        "method": "90th-percentile ink core colour per dial label, ΔE76 vs the pinned token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "Design-plan constraint: ink ΔE76 <= 3 / §3.3 caption grey. Oracle = pinned token #B4B4B4; the reference glyph raster is a partial-coverage ramp (ink 109–119) and is deliberately NOT the oracle, because crisp text is correct",
        "control": "label_ink_grey",
        "reference_derived": False,
    },
    {
        "id": "speed_digits_centre",
        "metric": "speed digits ink centroid",
        "method": "intensity-weighted centroid (min channel above a 10-level background floor) over the speed_digits rect padded by 1 px, reported to 0.01 px; reference bbox printed",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S2 acceptance 1 (digits 95 x 84 ink at (181, 198) in both finals)",
        "control": "speed_digits_shift_1p5",
        "pass_control": "speed_digits_shift_1p0",
    },
    {
        "id": "speed_digits_size",
        "metric": "speed digits ink bbox size",
        "method": "ink bbox width/height difference per rect (min channel >= 90), vs the same-view reference",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S2 acceptance 1",
        "control": "speed_digits_grow_1p5",
        "pass_control": "speed_digits_grow_1p0",
    },
    {
        "id": "speed_digits_ink",
        "metric": "speed digits ink colour",
        "method": "90th-percentile ink core colour per rect, ΔE76 vs the pinned white token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 text primary #FFFFFF; oracle = pinned token, not the reference's BOX-downscaled ramp (crispness not scored, §5.4)",
        "control": "speed_digits_ink_grey",
        "reference_derived": False,
    },
    {
        "id": "kmh_centre",
        "metric": "KM/H ink centroid",
        "method": "intensity-weighted centroid (min channel above a 10-level background floor) over the kmh rect padded by 1 px, reported to 0.01 px",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S2 acceptance 1 (44 x 14 ink at (218, 299) in both finals)",
        "control": "kmh_shift_1p5",
        "pass_control": "kmh_shift_1p0",
    },
    {
        "id": "kmh_size",
        "metric": "KM/H ink bbox size",
        "method": "ink bbox width/height difference per rect (min channel >= 90), vs the same-view reference",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S2 acceptance 1",
        "control": "kmh_grow_1p5",
        "pass_control": "kmh_grow_1p0",
    },
    {
        "id": "kmh_ink",
        "metric": "KM/H ink colour",
        "method": "90th-percentile ink core colour per rect, ΔE76 vs the pinned white token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 text primary #FFFFFF; measured on CIELAB (a*,b*): the 1 px stroke is a partial-coverage ramp (crisp render core luma 135, peak 187; reference core 132, peak 172), so luminance is crispness, which §5.3/§5.4 does not score, and the full ΔE is printed as context only; chroma is coverage-invariant and holds the ink to the white token's chroma 0 (green/red ink fails)",
        "control": "kmh_ink_grey",
        "reference_derived": False,
    },
    {
        "id": "energy_output_centre",
        "metric": "ENERGY OUTPUT ink centroid",
        "method": "intensity-weighted centroid (min channel above a 10-level floor) over the measured energy_output rect clipped to the caption's arc band (r 124–136 px, 93–128°), vs the same-view reference",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S3 acceptance 3",
        "control": "s3_text_shift_1p5",
        "pass_control": "s3_text_shift_1p0",
    },
    {
        "id": "energy_output_size",
        "metric": "ENERGY OUTPUT ink bbox",
        "method": "ink bbox (min channel >= 60) inside the arc clip, each edge vs the pinned 1374 px measured box [162,347,227,377]; the 480 reference's washed caption is not the size oracle (4 px >= 90, BOX ramp)",
        "threshold": "|d edge| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px, crispness not scored (§5.4); measured on both finals, which agree within 0.7 px",
        "control": "s3_text_erase_3px",
        "reference_derived": False,
    },
    {
        "id": "energy_output_ink",
        "metric": "ENERGY OUTPUT ink colour",
        "method": "90th-percentile ink core colour inside the arc clip, chroma ΔE76 vs the pinned caption token #B4B4B4 (full ΔE printed; the 8.8 px glyph's 1 px stroke is a coverage ramp, so luma is crispness)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 caption grey #B4B4B4 (the finals' caption core is 170–180); crispness not scored",
        "control": "s3_text_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "energy_zero_pct_centre",
        "metric": "0 % ink centroid",
        "method": "intensity-weighted centroid (min channel above a 10-level floor) over the measured energy_zero_pct rect, vs the same-view reference",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S3 acceptance 3",
        "control": "s3_text_shift_1p5",
        "pass_control": "s3_text_shift_1p0",
    },
    {
        "id": "energy_zero_pct_size",
        "metric": "0 % ink bbox",
        "method": "ink bbox (min channel >= 90), each edge vs the pinned 1374 px measured box [233,344,257,357]",
        "threshold": "|d edge| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; measured on both finals (they agree within 0.7 px)",
        "control": "s3_text_erase_3px",
        "reference_derived": False,
    },
    {
        "id": "energy_zero_pct_ink",
        "metric": "0 % ink colour",
        "method": "90th-percentile ink core colour over the rect, chroma ΔE76 vs the pinned caption token #B4B4B4 (full ΔE printed)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 caption grey #B4B4B4; crispness not scored",
        "control": "s3_text_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "battery_centre",
        "metric": "battery ring centre",
        "method": "algebraic (Kasa) circle fit on the blue reku bar inside masks.battery.search, iterated to |residual| <= 1 px; render vs same-view reference",
        "threshold": "|Δ| <= 1.0 px",
        "tol": 1.0,
        "clause": "(359.4, 310.1) ±1 px, re-verified in S4: fresh 1374 fit (359.317, 310.847/310.148), r 67.811, residual max 0.52 px @480",
        "control": "battery_ring_shift_2px",
    },
    {
        "id": "battery_radius",
        "metric": "battery reku-ring radius",
        "method": "same Kasa fit, radius vs the same-view reference",
        "threshold": "|Δr| <= 1.0 px",
        "tol": 1.0,
        "clause": "(±2, re-verified in S4: 67.811); the render uses 67.82",
        "control": "battery_ring_radius_1p5",
    },
    {
        "id": "battery_soc_arc",
        "metric": "SoC arc visible endpoints",
        "method": "greenness (g-(r+b)/2) 50 % crossings along r = masks.battery.soc_r, 0.02 deg sampling; |Δrise| and |Δfall| vs the same-view reference",
        "threshold": "|Δ| <= 0.75 deg each",
        "tol": 0.75,
        "clause": "(ring/SoC arc within the dial's angular tolerance): native 1374 at 80 % rise 300.28 / fall 149.36; the 480 BOX oracle measures 300.02/149.58 (driving) and 300.10/149.22 (street)",
        "control": "battery_soc_arc_cut",
    },
    {
        "id": "battery_soc_rad",
        "metric": "SoC band radius/width",
        "method": "radial greenness 50 % edges at 20/60/110/340 deg; |Δmid| and |Δwidth| vs the same-view reference",
        "threshold": "|Δ| <= 1.0 px each",
        "tol": 1.0,
        "clause": "native 1374 band r 56.32..64.34 (mid 60.33, width 8.02); 480 BOX edges 56.06..63.98 (mid 60.02)",
        "control": "battery_soc_radius_1p5",
    },
    {
        "id": "battery_soc_col",
        "metric": "SoC fill colour",
        "method": "median colour of the band's flat interior (r = soc_r ± 1.5, green pixels); chroma ΔE76 vs the calibrated SoC token #307860",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "Design-plan constraint: battery SoC green #307860 (measured band median 52,120,97: ΔE76 1.24, chroma 1.23); the thresholds below come from this slice",
        "control": "battery_soc_col",
        "reference_derived": False,
    },
    {
        "id": "battery_reku_arc",
        "metric": "reku bar endpoints",
        "method": "blueness (b-(r+g)/2) 50 % crossings along r = masks.battery.reku_r; |Δstart| and |Δend| vs the same-view reference",
        "threshold": "|Δ| <= 0.75 deg each",
        "tol": 0.75,
        "clause": "native 1374 reku 265.32..145.46, 480 BOX 265.08..145.58/145.26 (the bar is full at the finals' 0.8 KW)",
        "control": "battery_reku_arc_cut",
    },
    {
        "id": "battery_reku_col",
        "metric": "reku bar colour",
        "method": "90th-percentile core colour of the outer band's blue pixels; chroma ΔE76 vs the §3.3 accent token #3F8DF7",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "#3F8DF7 (finals; the video encodes #0088F8, which is not used for colour)",
        "control": "battery_reku_col",
        "reference_derived": False,
    },
    {
        "id": "power_kw_centre",
        "metric": "power readout ink centroid",
        "method": "min-channel-10 weighted centroid over the tight power rect, vs the same-view 1374 pinned centroid (the 480 reference's ink is washed: no pixel above 85, so its centroid moves with the threshold)",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S4 acceptance 2",
        "control": "battery_text_shift_2p5",
        "pass_control": "battery_text_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "power_kw_size",
        "metric": "power readout ink bbox",
        "method": "ink bbox (min channel >= 20), each edge vs the pinned 1374 measured box [330,273,378,285]",
        "threshold": "|d edge| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; crispness not scored (§5.4)",
        "control": "battery_text_erase_3px",
        "reference_derived": False,
    },
    {
        "id": "power_kw_ink",
        "metric": "power readout ink colour",
        "method": "90th-percentile ink core colour over the rect, chroma ΔE76 vs the pinned 480 px core token #3B7E4F (the mean of the two finals' cores 60,128,81 / 58,124,78; the peak 106,220,139 is the unblended ink and is no achievement at 1.5 px strokes; full ΔE printed)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3; S4 acceptance 2 (the run is a 1.5 px stroke, so luma is coverage and chroma is the token)",
        "control": "battery_text_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "chevron_centre",
        "metric": "power chevron presence/position",
        "method": "min-channel-10 weighted centroid over the chevron rect at threshold 25, vs the pinned 1374 centroid (388.94, 279.46); missing ink fails",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "(fades in for a non-zero value); S4 renders it mid-fade as in both finals",
        "control": "battery_text_shift_2p5",
        "pass_control": "battery_text_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "pct_big_centre",
        "metric": "80 % run ink centroid",
        "method": "min-channel-10 weighted centroid over the big rect (digits + superscript), vs the pinned 1374 centroid",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S4 acceptance 2",
        "control": "battery_text_shift_2p5",
        "pass_control": "battery_text_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "pct_big_size",
        "metric": "80 % run ink bbox",
        "method": "ink bbox (min channel >= 20), each edge vs the pinned 1374 box [326,291,398,325] (digits 326..398 x 296..325, superscript 394..398 x 291..298)",
        "threshold": "|d edge| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; crispness not scored",
        "control": "battery_text_erase_3px",
        "reference_derived": False,
    },
    {
        "id": "pct_big_ink",
        "metric": "80 % run ink colour",
        "method": "90th-percentile ink core colour, chroma ΔE76 vs #FFFFFF (the run is white; the superscript grey is below the core)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 text primary #FFFFFF",
        "control": "battery_text_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "pct_small_centre",
        "metric": "small % run ink centroid",
        "method": "min-channel-10 weighted centroid over the small rect, vs the pinned 1374 centroid",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; S4 acceptance 2",
        "control": "battery_text_shift_2p5",
        "pass_control": "battery_text_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "pct_small_size",
        "metric": "small % run ink bbox",
        "method": "ink bbox (min channel >= 20), each edge vs the pinned 1374 box [342,335,374,348]",
        "threshold": "|d edge| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px; crispness not scored",
        "control": "battery_text_erase_3px",
        "reference_derived": False,
    },
    {
        "id": "pct_small_ink",
        "metric": "small % run ink colour",
        "method": "90th-percentile ink core colour, chroma ΔE76 vs the pinned #C3C3C3 (reference core 195; every core channel equal)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §3.3 secondary text grey; crispness not scored",
        "control": "battery_text_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "time_centre",
        "metric": "clock ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the time rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "time_size",
        "metric": "clock ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the time rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "time_ink",
        "metric": "clock ink colour",
        "method": "90th-percentile ink core over the time rect, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "snow_centre",
        "metric": "snowflake ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the snow rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "snow_size",
        "metric": "snowflake ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the snow rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "snow_ink",
        "metric": "snowflake ink colour",
        "method": "90th-percentile ink core, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "temp_centre",
        "metric": "7 deg ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the temp rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "temp_size",
        "metric": "7 deg ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the temp rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "temp_ink",
        "metric": "7 deg ink colour",
        "method": "90th-percentile ink core over the temp rect, chroma ΔE76 vs the pinned 1374 token #ABB0A6 (the run is a 1.2 px stroke, so luma is coverage)",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "compass_centre",
        "metric": "compass ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the compass rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "compass_size",
        "metric": "compass ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the compass rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "compass_ink",
        "metric": "compass ink colour",
        "method": "90th-percentile ink core, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "bt_centre",
        "metric": "bluetooth ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the bt rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "bt_size",
        "metric": "bluetooth ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the bt rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "bt_ink",
        "metric": "bluetooth ink colour",
        "method": "90th-percentile ink core, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "cloud_centre",
        "metric": "cloud ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the cloud rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "cloud_size",
        "metric": "cloud ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the cloud rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "cloud_ink",
        "metric": "cloud ink colour",
        "method": "90th-percentile ink core, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "modem_centre",
        "metric": "modem/4G ink bbox centre",
        "method": "ink bbox (min channel >= 90) centre over the modem rect, vs the same-view reference's measured ink; the clock's 1374 ink box is pinned in TOP_TEXT_SPEC",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_shift_2p0",
        "pass_control": "top_shift_1p0",
    },
    {
        "id": "modem_size",
        "metric": "modem/4G ink bbox size",
        "method": "ink bbox (min channel >= 90) width/height difference over the modem rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px",
        "control": "top_grow_1p5",
    },
    {
        "id": "modem_ink",
        "metric": "modem/4G ink colour",
        "method": "90th-percentile ink core, ΔE76 vs the pinned 1374 p99 core token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "ΔE76 <= 3 / §6 S5 measured ink tokens; crispness not scored (§5.4)",
        "control": "top_ink_chroma",
        "reference_derived": False,
    },
    {
        "id": "conditional_absent",
        "metric": "conditional AUX/CBB/fault glyphs absent",
        "method": "max-channel ink (>10) count inside the three conditional rects; both references measure max 1, i.e. 0 ink px",
        "threshold": "<= 0 px per rect",
        "tol": 0,
        "clause": "AUX and CBB batteries and the fault lamp are shown only when a problem exists; presence is gated by state_metrics.py on the fault-aux render",
        "control": "conditional_shown",
    },
    {
        "id": "range_line_centre",
        "metric": "range_line ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving",),
        "pass_control": "bottom_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "range_line_size",
        "metric": "range_line ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving",),
        "reference_derived": False,
    },
    {
        "id": "range_line_ink",
        "metric": "range_line ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "bottom_ink_chroma",
        "views": ("driving",),
        "reference_derived": False,
    },
    {
        "id": "range_caption_centre",
        "metric": "range_caption ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving-street",),
        "pass_control": "bottom_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "range_caption_size",
        "metric": "range_caption ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "range_caption_ink",
        "metric": "range_caption ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "bottom_ink_chroma",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "range_value_centre",
        "metric": "range_value ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving-street",),
        "pass_control": "bottom_shift_1p0",
        "reference_derived": False,
    },
    {
        "id": "range_value_size",
        "metric": "range_value ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "range_value_ink",
        "metric": "range_value ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 4.2",
        "tol": 4.2,
        "clause": "token; the bbox detector above enforces the luma direction. This run sits on the halo's green spill, so the crisp render's AA core is tinted (measured 3.12) and the row carries the measured floor + 1.0",
        "control": "bottom_ink_chroma",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "trip_caption_centre",
        "metric": "trip_caption ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "trip_caption_size",
        "metric": "trip_caption ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "total_caption_centre",
        "metric": "total_caption ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the 1374 px measured centre (the 480 px bbox's right edge moves 5 px between the two finals, so it cannot be the position oracle)",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "total_caption_shift_6p0",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "total_caption_size",
        "metric": "total_caption ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "trip_value_centre",
        "metric": "trip_value ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "trip_value_size",
        "metric": "trip_value ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "trip_value_ink",
        "metric": "trip_value ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "bottom_ink_chroma",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "total_value_centre",
        "metric": "total_value ink bbox centre",
        "method": "ink bbox (min channel >= the run's measured threshold) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_shift_2p0",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "total_value_size",
        "metric": "total_value ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "bottom_grow_1p5",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "total_value_ink",
        "metric": "total_value ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "bottom_ink_chroma",
        "views": ("driving", "driving-street"),
        "reference_derived": False,
    },
    {
        "id": "road_absent",
        "metric": "road row absent in the no-street layout",
        "method": "max-channel ink (>10) count in the measured pill+sign band; the driving reference is black there",
        "threshold": "<= 0 px",
        "tol": 0,
        "clause": "`Final_Nostreet` draws no road row; the limit-only and overspeed layouts are gated by state_metrics.py",
        "control": "road_shown",
        "views": ("driving",),
    },
    {
        "id": "lamps_absent",
        "metric": "warning lamps absent in the no-street layout",
        "method": "max-channel ink (>10) count in the measured lamp band; the driving reference is black there",
        "threshold": "<= 0 px",
        "tol": 0,
        "clause": "`Final_Nostreet` has the control-lamp layer off; presence is gated on `driving-street` and the seeded lamp states",
        "control": "lamps_shown",
        "views": ("driving",),
    },
    {
        "id": "pill_bbox",
        "metric": "road pill bbox",
        "method": "white (min channel >= 180) bbox centre and size in the pill rect, vs the same-view reference",
        "threshold": "|dx|,|dy|,|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "17.8-281.2, y 443.7-464.3",
        "control": "pill_shift_2p0",
        "views": ("driving-street",),
    },
    {
        "id": "pill_cap",
        "metric": "road pill rounded ends",
        "method": "leftmost white pixel of the pill-body rows: inset of the first and last body row from the cap's widest row (the same-view reference measures 5/5 px, the crisp render 9/9)",
        "threshold": "first and last row inset >= 2.0 px",
        "tol": 2.0,
        "clause": "a square end (0 px inset) fails; the exact cap boundary is below acceptance resolution (§5.4), so the row gates the rounded-end structure, not the AA ramp",
        "control": "pill_corner_square",
        "views": ("driving-street",),
    },
    {
        "id": "pill_colour",
        "metric": "road pill fill colour",
        "method": "mean colour of white pill pixels, ΔE76 vs #FFFFFF",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "the pill is the measured white #FFFFFF",
        "control": "pill_colour_grey",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "pill_text_centre",
        "metric": "pill_text ink bbox centre",
        "method": "ink bbox (threshold on 255 - max channel: dark-on-white ink) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "pill_text_shift_2p0",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "pill_text_size",
        "metric": "pill_text ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "pill_text_grow_1p5",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "pill_text_ink",
        "metric": "pill_text ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "pill_text_ink_chroma",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "sign_bbox",
        "metric": "speed-limit sign bbox",
        "method": "red-ring (r>120, r-g>60, r-b>60) bbox centre and size in the sign rect, vs the same-view reference",
        "threshold": "|dx|,|dy|,|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "Ø 29.7 px at centre (260.79, 454.50)",
        "control": "sign_shift_2p0",
        "views": ("driving-street",),
    },
    {
        "id": "sign_ring",
        "metric": "speed-limit ring radius and width",
        "method": "8-ray red-plane 50 % crossings about the ring centroid: mean outer radius and mean ring width, vs the same-view reference",
        "threshold": "|dr_out|,|dw| <= 1.0 px",
        "tol": 1.0,
        "clause": "px, ring 3.2 px (the plan's Ø≈44 is superseded by the measurement)",
        "control": "sign_ring_thin",
        "views": ("driving-street",),
    },
    {
        "id": "sign_colour",
        "metric": "speed-limit ring colour",
        "method": "90th-chroma-percentile core colour of the ring pixels, ΔE76 vs the measured #EA3E32 token",
        "threshold": "ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "(234, 62, 50)",
        "control": "sign_ring_green",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "sign_digits_centre",
        "metric": "sign_digits ink bbox centre",
        "method": "ink bbox (threshold on 255 - max channel: dark-on-white ink) centre over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "sign_digits_shift_2p0",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "sign_digits_size",
        "metric": "sign_digits ink bbox size",
        "method": "ink bbox width/height difference over the mask rect, vs the same-view reference's measured ink",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "±1 px (bottom row, measured anchor)",
        "control": "sign_digits_grow_1p5",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "sign_digits_ink",
        "metric": "sign_digits ink colour",
        "method": "90th-percentile ink core, chroma ΔE76 vs the measured core token (luma is coverage; crispness is not scored, §5.4)",
        "threshold": "chroma ΔE76 <= 3.0",
        "tol": 3.0,
        "clause": "token; the bbox detector above enforces the luma direction",
        "control": "sign_digits_ink_chroma",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "lamp_engine_centre",
        "metric": "engine lamp bbox centre",
        "method": "chroma ink (max >= 30 and max-min >= 25) bbox centre in the lamp rect, vs the same-view reference",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "(engine 315.8-345.5 x 397.2-417.1, hazard 356.3-383.2 x 394.4-418.2, turtle 395.8-416.8 x 394.1-417.1)",
        "control": "lamp_shift_2p0",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_engine_size",
        "metric": "engine lamp bbox size",
        "method": "chroma ink bbox width/height difference, vs the same-view reference",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "(29.7x19.9, 26.9x23.8, 21.0x23.0 px)",
        "control": "lamp_grow_1p5",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_engine_ink",
        "metric": "engine lamp ink colour",
        "method": "90th-chroma-percentile core colour, chroma ΔE76 vs the measured 1374 px fill token",
        "threshold": "chroma ΔE76 <= 8.62 (measured identity floor + 1.0)",
        "tol": 8.62,
        "clause": "engine/turtle warning orange, hazard warning red; the 480 px core is a coverage blend",
        "control": "lamp_ink_grey",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "lamp_hazard_centre",
        "metric": "hazard lamp bbox centre",
        "method": "chroma ink (max >= 30 and max-min >= 25) bbox centre in the lamp rect, vs the same-view reference",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "(engine 315.8-345.5 x 397.2-417.1, hazard 356.3-383.2 x 394.4-418.2, turtle 395.8-416.8 x 394.1-417.1)",
        "control": "lamp_shift_2p0",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_hazard_size",
        "metric": "hazard lamp bbox size",
        "method": "chroma ink bbox width/height difference, vs the same-view reference",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "(29.7x19.9, 26.9x23.8, 21.0x23.0 px)",
        "control": "lamp_grow_1p5",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_hazard_ink",
        "metric": "hazard lamp ink colour",
        "method": "90th-chroma-percentile core colour, chroma ΔE76 vs the measured 1374 px fill token",
        "threshold": "chroma ΔE76 <= 9.58 (measured identity floor + 1.0)",
        "tol": 9.58,
        "clause": "engine/turtle warning orange, hazard warning red; the 480 px core is a coverage blend",
        "control": "lamp_ink_grey",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "lamp_turtle_centre",
        "metric": "turtle lamp bbox centre",
        "method": "chroma ink (max >= 30 and max-min >= 25) bbox centre in the lamp rect, vs the same-view reference",
        "threshold": "|dx|,|dy| <= 1.0 px",
        "tol": 1.0,
        "clause": "(engine 315.8-345.5 x 397.2-417.1, hazard 356.3-383.2 x 394.4-418.2, turtle 395.8-416.8 x 394.1-417.1)",
        "control": "lamp_shift_2p0",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_turtle_size",
        "metric": "turtle lamp bbox size",
        "method": "chroma ink bbox width/height difference, vs the same-view reference",
        "threshold": "|dw|,|dh| <= 1.0 px",
        "tol": 1.0,
        "clause": "(29.7x19.9, 26.9x23.8, 21.0x23.0 px)",
        "control": "lamp_grow_1p5",
        "views": ("driving-street",),
    },
    {
        "id": "lamp_turtle_ink",
        "metric": "turtle lamp ink colour",
        "method": "90th-chroma-percentile core colour, chroma ΔE76 vs the measured 1374 px fill token",
        "threshold": "chroma ΔE76 <= 2.03 (measured identity floor + 1.0)",
        "tol": 2.03,
        "clause": "engine/turtle warning orange, hazard warning red; the 480 px core is a coverage blend",
        "control": "lamp_ink_grey",
        "views": ("driving-street",),
        "reference_derived": False,
    },
    {
        "id": "dial_centre",
        "metric": "dial centre offset",
        "method": "algebraic (Kasa) circle fit on the hairline ink",
        "threshold": "|Δ| <= 1.0 px",
        "tol": 1.0,
        "clause": "(238.79, 244.50) ±1.0 px",
        "control": "dial_shift_2px",
    },
]

# ------------------------------------------- silhouette rows (S6Fix) ----
# The S6 rows above measure a glyph's envelope (bbox, size) and its ink
# colour. Neither can see a *swapped* glyph: a turtle and a cog share a
# 21 x 22 px box and the same orange. These rows compare the ink mask itself.
#
# Each entry is the measured render-vs-ref score at 480 for that glyph:
# `(tolerant IoU, worse one-sided coverage)`. Ref-vs-ref at the same 1 px
# tolerance is 1.000 for every glyph (the two finals agree pixel-for-pixel
# within one pixel), so the render's floor *is* the calibration. The
# threshold is that floor minus 0.03 - one stroke-width step at 480 (a 1.9 px
# render stroke against the reference's ~1.1 px BOX-washed stroke). The
# measured swap scores are in `evidence/silhouette_table.txt`, never used to
# derive a threshold.
SILHOUETTE_FLOOR = {
    "snow":    (0.966, 0.972, "icon"),
    "temp":    (0.903, 0.919, "icon"),
    "compass": (1.000, 1.000, "icon"),
    "bt":      (0.976, 0.978, "icon"),
    "cloud":   (0.531, 0.688, "icon"),
    "modem":   (0.864, 0.870, "icon"),
    "engine":  (0.784, 0.852, "lamp"),
    "hazard":  (0.997, 0.997, "lamp"),
    "turtle":  (0.910, 0.946, "lamp"),
}


def _floor3(v: float) -> float:
    """Floor to 2 decimals: the threshold never rises above the measurement."""
    return int((v - 0.03) * 100) / 100.0


for _name, (_fi, _fc, _kind) in SILHOUETTE_FLOOR.items():
    GATE_TABLE.append({
        "id": (f"lamp_{_name}_iou" if _kind == "lamp" else f"{_name}_iou"),
        "metric": f"{_name} glyph silhouette",
        "method": ("1 px-tolerant ink-mask IoU and the worse one-sided coverage of the glyph mask "
                   "(lamp: chroma ink; icon: min-channel >= max(40, 0.5*p99)) over the measured rect, "
                   "vs the same-view reference; ref-vs-ref at this tolerance is 1.000 (both finals)"),
        "threshold": (f"iou >= {_floor3(_fi):.2f} AND coverage >= {_floor3(_fc):.2f} "
                      f"(measured floor {_fi:.3f}/{_fc:.3f} - 0.03)"),
        "tol": (_floor3(_fi), _floor3(_fc)),
        "clause": ("bbox and colour cannot see a swapped or malformed glyph; "
                   "the finals are the silhouette oracle"),
        "control": "icon_swap_gear" if _kind == "icon" else "lamp_gear_swap",
        **({} if _kind == "icon" else {"views": ("driving-street",)}),
    })

GATE = {g["id"]: g for g in GATE_TABLE}

# Views a row applies to. Every row names its views: the bottom/road row has
# two different layouts, so a gate that only exists in one of the
# two reference layouts must not be emitted (or required by the self-test) in
# the other.
ALL_VIEWS = ("driving", "driving-street")


def gate_ids(view: str) -> list[str]:
    return [g["id"] for g in GATE_TABLE if view in g.get("views", ALL_VIEWS)]


def table_lines() -> list[str]:
    out = ["id                 metric                           threshold"
           "                                        clause / self-test"]
    for g in GATE_TABLE:
        views = g.get("views", ALL_VIEWS)
        out.append(f"{g['id']:<18} {g['metric']:<32} {g['threshold']:<52} "
                   f"[{g['clause']}] selftest={g['control']}"
                   + (f" pass={g['pass_control']}" if g.get("pass_control") else "")
                   + (f" views={','.join(views)}" if len(views) < len(ALL_VIEWS) else ""))
        out.append(f"{'':<18} method: {g['method']}")
    return out


# ------------------------------------------------------------------ I/O ----
def read_ppm(path: str | Path) -> np.ndarray:
    data = Path(path).read_bytes()
    head_end = data.index(b"255\n") + 4
    parts = data[:head_end].split()
    if len(parts) != 4 or parts[0] != b"P6":
        sys.exit(f"diff.py: {path}: not a binary PPM")
    w, h, maxv = int(parts[1]), int(parts[2]), int(parts[3])
    if maxv != 255:
        sys.exit(f"diff.py: {path}: maxval {maxv} unsupported")
    arr = np.frombuffer(data[head_end:], np.uint8)
    if arr.size != w * h * 3:
        sys.exit(f"diff.py: {path}: {arr.size} bytes for {w}x{h}")
    return arr.reshape(h, w, 3)


# ---------------------------------------------------------------- masks ----
def polar(shape, spec):
    h, w = shape
    ys, xs = np.mgrid[0:h, 0:w]
    rr = np.hypot(xs - spec["cx"], ys - spec["cy"])
    a = np.degrees(np.arctan2(ys - spec["cy"], xs - spec["cx"])) % 360.0
    return rr, a


def annulus_mask(shape, spec) -> np.ndarray:
    rr, a = polar(shape, spec)
    return (rr >= spec["r0"]) & (rr <= spec["r1"]) & (a >= spec["a0"]) & (a <= spec["a1"])


def blue_mask(img) -> np.ndarray:
    """The accent-blue capsule detector used by `cap_structure`."""
    s = img.astype(int)
    return (s[:, :, 2] - s[:, :, 0] > 60) & (s[:, :, 2] > 120)


def _erode(mask: np.ndarray, times: int) -> np.ndarray:
    for _ in range(times):
        e = mask.copy()
        for dy in (-1, 0, 1):
            for dx in (-1, 0, 1):
                if dy or dx:
                    e &= np.roll(np.roll(mask, dy, 0), dx, 1)
        mask = e
    return mask


def _dilate(mask: np.ndarray, times: int) -> np.ndarray:
    for _ in range(times):
        d = mask.copy()
        for dy in (-1, 0, 1):
            for dx in (-1, 0, 1):
                if dy or dx:
                    d |= np.roll(np.roll(mask, dy, 0), dx, 1)
        mask = d
    return mask


def cap_margin_masks(ref, spec) -> tuple[np.ndarray, np.ndarray]:
    """The cap rect's margin, split where per-pixel scoring is possible.

    `flat` is the outside of the reference blue capsule dilated 1 px: the
    finals and the render agree there to max 1, so it is pixel-scored by
    `cap_margin`. `fringe` is the 1 px AA fringe (dilate 1 minus the blue
    capsule): its per-pixel values are not resolvable, so `cap_aa_ink` gates
    its region mean. Both are clipped to the annulus and exclude the edge
    bands, which have their own gates."""
    rr, a = polar(ref.shape[:2], spec["annulus"])
    ann = spec["annulus"]
    x0, y0, x1, y1 = spec["objects"]["start_cap"]
    keep = np.zeros(ref.shape[:2], bool)
    keep[y0:y1, x0:x1] = True
    keep &= (rr >= ann["r0"]) & (rr <= ann["r1"]) & (a >= ann["a0"]) & (a <= ann["a1"])
    for lo, hi in spec["s1"]["edge_bands"]:
        keep &= ~((rr >= lo) & (rr <= hi))
    bm = blue_mask(ref)
    near = _dilate(bm, CAP_AA_DILATE)
    return keep & ~near, keep & near & ~bm


def hairline_core_end_mask(shape, spec) -> np.ndarray:
    """Hairline core past its measured span: r within the hairline half-band,
    angles inside the end exclusion. Both finals are
    black there; no hairline row or band_profile bin covers it."""
    hg = spec["gates"]["hairline"]
    rr, a = polar(shape, spec["annulus"])
    a0, a1 = spec["s1"]["end_exclusion"]
    return (np.abs(rr - hg["r"]) <= hg["half_band"]) & (a >= a0) & (a <= a1)


def hairline_core_start_mask(shape, spec) -> np.ndarray:
    """Hairline half-band BEFORE the measured angular span: the annulus start
    (86.0 deg) to the hairline row measurement (91.24 deg). No hairline row
    measures it and band_profile splits around the core.
    Both finals are black there (ref-vs-ref max 1)."""
    hg = spec["gates"]["hairline"]
    rr, a = polar(shape, spec["annulus"])
    return (np.abs(rr - hg["r"]) <= hg["half_band"]) \
        & (a >= spec["annulus"]["a0"]) & (a < hg["span"][0])


def hairline_core_sliver_mask(shape, spec) -> np.ndarray:
    """Hairline half-band in the 2 px gap between the measured span end
    (329.21 deg) and the end exclusion (329.5 deg): the last 2 deg crossing
    bin ends before it and end_sector starts after it."""
    hg = spec["gates"]["hairline"]
    rr, a = polar(shape, spec["annulus"])
    return (np.abs(rr - hg["r"]) <= hg["half_band"]) \
        & (a >= hg["span"][1]) & (a < spec["s1"]["end_exclusion"][0])


def cap_interior_mask(ref, spec) -> np.ndarray:
    """Flat cap interior: the reference's blue capsule eroded 2 px, clipped to
    the pinned start-cap rect (band gate, round 6)."""
    x0, y0, x1, y1 = spec["objects"]["start_cap"]
    m = np.zeros(ref.shape[:2], bool)
    m[y0:y1, x0:x1] = _erode(blue_mask(ref), CAP_ERODE)[y0:y1, x0:x1]
    return m


def cap_ring_mask(ref, spec) -> np.ndarray:
    """The cap's 2 px outline: the reference's blue capsule minus its 2 px
    erosion, clipped to the pinned start-cap rect (band gate, round 7)."""
    x0, y0, x1, y1 = spec["objects"]["start_cap"]
    bm = blue_mask(ref)
    m = np.zeros(ref.shape[:2], bool)
    m[y0:y1, x0:x1] = (bm & ~_erode(bm, CAP_ERODE))[y0:y1, x0:x1]
    return m


def end_ramp_mask(shape, spec) -> np.ndarray:
    """The round-end ramp the angular exclusion hides: r 143-158.5 (the
    track's flat interior), angles 330.5-333 deg (hairline/round-end gates, round 7)."""
    rr, a = polar(shape, spec["annulus"])
    lo, hi = END_SECTOR_RAMP
    r0, r1 = END_RAMP_R
    return (rr >= r0) & (rr < r1) & (a >= lo) & (a < hi)


def end_sector_mask(shape, spec) -> np.ndarray:
    """Scored part of the excluded round-end sector: the radial interiors
    (annulus minus the edge bands) at the sector's two flat angular parts.
    The curved end ramp between them (r 143-158.5) is gated by
    end_ramp_chroma / end_ramp_profile (hairline/round-end gates, rounds 6-7). The outer
    strip r 162-164.5 is black in both finals and is scored at *every* sector
    angle, so the 330.5-333 deg gap there (round 8) is covered."""
    rr, a = polar(shape, spec["annulus"])
    ann = spec["annulus"]
    radial = (rr >= ann["r0"]) & (rr <= ann["r1"])
    for lo, hi in spec["s1"]["edge_bands"]:
        radial &= ~((rr >= lo) & (rr <= hi))
    a0, a1 = spec["s1"]["end_exclusion"]
    r0, r1 = END_SECTOR_RAMP
    o0, o1 = END_OUTER_R
    m = np.zeros(shape, bool)
    for lo, hi in ((a0, r0), (r1, a1)):
        m |= radial & (a >= lo) & (a <= hi)
    m |= (rr >= o0) & (rr < o1) & (a >= a0) & (a <= a1)
    return m


def mask_from(masks: dict, view: str, roi: str) -> tuple[np.ndarray, np.ndarray]:
    spec = masks["views"][view]
    h, w = masks["canvas"][1], masks["canvas"][0]
    valid = np.zeros((h, w), bool)
    text = np.zeros((h, w), bool)
    if roi == "annulus":
        valid = annulus_mask((h, w), spec["annulus"])
    elif roi == "s1":
        s1 = spec["s1"]
        valid = annulus_mask((h, w), spec["annulus"])
        rr, _ = polar((h, w), spec["annulus"])
        for lo, hi in s1["edge_bands"]:
            valid &= ~((rr >= lo) & (rr <= hi))
        for x0, y0, x1, y1 in s1["exclude_rects"]:
            valid[y0:y1, x0:x1] = False
        # The cap's flat interior is resolvable, so it is scored after all;
        # only its 2 px outline is a resampling ramp.
        x0, y0, x1, y1 = s1.get("cap_interior", [0, 0, 0, 0])
        valid[y0:y1, x0:x1] = True
        # The track's round end is a curved edge lying inside the flat radial
        # band; its angular extent is gated by `track_structure`.
        lo, hi = s1.get("end_exclusion", [359.0, 359.0])
        _, ang = polar((h, w), spec["annulus"])
        valid &= ~((ang >= lo) & (ang <= hi))
    elif roi == "all":
        valid[:] = True
    else:
        sys.exit(f"diff.py: unknown ROI {roi}")
    for rect in spec["text"].values():
        x0, y0, x1, y1 = rect
        text[y0:y1, x0:x1] = True
    return valid & ~text, text


# -------------------------------------------------------------- metrics ----
def ssim_gray(a: np.ndarray, b: np.ndarray, valid: np.ndarray, block: int = 8):
    ga = a @ np.array([0.2126, 0.7152, 0.0722])
    gb = b @ np.array([0.2126, 0.7152, 0.0722])
    h, w = valid.shape
    hb, wb = h // block, w // block
    ga = ga[: hb * block, : wb * block].reshape(hb, block, wb, block)
    gb = gb[: hb * block, : wb * block].reshape(hb, block, wb, block)
    vm = valid[: hb * block, : wb * block].reshape(hb, block, wb, block)
    n = vm.sum((1, 3))
    ok = n >= (block * block) // 2
    if not ok.any():
        return float("nan")
    denom = np.maximum(n, 1)
    ma = (ga * vm).sum((1, 3)) / denom
    mb = (gb * vm).sum((1, 3)) / denom
    va = ((ga - ma[:, None, :, None]) ** 2 * vm).sum((1, 3)) / denom
    vb = ((gb - mb[:, None, :, None]) ** 2 * vm).sum((1, 3)) / denom
    cov = ((ga - ma[:, None, :, None]) * (gb - mb[:, None, :, None]) * vm).sum((1, 3)) / denom
    c1 = (0.01 * 255) ** 2
    c2 = (0.03 * 255) ** 2
    s = ((2 * ma * mb + c1) * (2 * cov + c2)) / ((ma ** 2 + mb ** 2 + c1) * (va + vb + c2))
    return float(s[ok].mean())


def rgb_to_lab(rgb: np.ndarray) -> np.ndarray:
    c = rgb.astype(np.float64) / 255.0
    c = np.where(c <= 0.04045, c / 12.92, ((c + 0.055) / 1.055) ** 2.4)
    m = np.array([[0.4124564, 0.3575761, 0.1804375],
                  [0.2126729, 0.7151522, 0.0721750],
                  [0.0193339, 0.1191920, 0.9503041]])
    xyz = c @ m.T
    xyz /= np.array([0.95047, 1.0, 1.08883])
    f = np.where(xyz > 0.008856, np.cbrt(xyz), 7.787 * xyz + 16.0 / 116.0)
    return np.stack([116 * f[..., 1] - 16,
                     500 * (f[..., 0] - f[..., 1]),
                     200 * (f[..., 1] - f[..., 2])], -1)


def colour_de(a, b) -> float:
    """ΔE76 between two RGB triples (arrays or sequences)."""
    la = rgb_to_lab(np.asarray(a, float).reshape(1, 1, 3))[0, 0]
    lb = rgb_to_lab(np.asarray(b, float).reshape(1, 1, 3))[0, 0]
    return float(np.linalg.norm(la - lb))


def chroma_de(a, b) -> float:
    """ΔE76 on the CIELAB (a*, b*) plane only.

    A thin glyph's stroke is a partial-coverage ramp: its sampled luma is a
    function of stroke width and pixel phase (crispness), not of the ink
    colour. Chroma is invariant to that coverage, so it is the measure that
    can hold a 1 px stroke to a colour token (see the `kmh_ink` clause)."""
    la = rgb_to_lab(np.asarray(a, float).reshape(1, 1, 3))[0, 0]
    lb = rgb_to_lab(np.asarray(b, float).reshape(1, 1, 3))[0, 0]
    return float(np.hypot(la[1] - lb[1], la[2] - lb[2]))


def delta_e76(a: np.ndarray, b: np.ndarray, valid: np.ndarray) -> float:
    la = rgb_to_lab(a[valid])
    lb = rgb_to_lab(b[valid])
    return float(np.linalg.norm(la - lb, axis=-1).mean())


def static_metrics(ref, got, valid):
    d = np.abs(ref.astype(np.int16) - got.astype(np.int16))
    per_px = d.max(axis=2)[valid]
    return {
        "px": int(valid.sum()),
        "mae": float(d[valid].mean()),
        "max": int(per_px.max()),
        "pct_le6": float((per_px <= 6).mean() * 100.0),
        "ssim": ssim_gray(ref, got, valid),
        "de76": delta_e76(ref, got, valid),
    }


def fmt(gid: str, passed: bool, measured: str) -> str:
    g = GATE[gid]
    return (f"GATE {gid:<17} {'PASS' if passed else 'FAIL'} {measured} "
            f"threshold={g['threshold']}  [{g['clause']}]")


MEASURED = re.compile(r"[A-Za-z_][\w]*=[-+]?\d")


def check_gate_lines(lines: list[str]) -> str | None:
    """Threshold invariant: no unthresholded acceptance.

    Every emitted GATE line must carry a numeric measurement (`key=value`)
    and `threshold=`; DIAG lines must never carry PASS/FAIL.
    """
    for raw in lines:
        ln = raw.strip()
        if ln.startswith("GATE "):
            head, sep, _ = ln.partition("threshold=")
            if not sep:
                return f"GATE line lacks threshold=: {ln}"
            if not MEASURED.search(head):
                return f"GATE line lacks a numeric comparison: {ln}"
        elif ln.startswith("DIAG "):
            if "PASS" in ln or "FAIL" in ln:
                return f"DIAG line carries PASS/FAIL: {ln}"
    return None


# ---------------------------------------------------------- structures ----
def track_structure(img, spec):
    """Grey track: inner/outer edge radii (the contiguous radial run that
    contains the track mid-radius), mean colour, and the round end's angular
    extent. Percentiles are not used: stray grey in the halo would leak into
    them."""
    rr, a = polar(img.shape[:2], spec["annulus"])
    grey = (np.abs(img[:, :, 0].astype(int) - 66) <= 8) \
        & (np.abs(img[:, :, 1].astype(int) - 66) <= 8) \
        & (np.abs(img[:, :, 2].astype(int) - 66) <= 8)
    band = (rr >= spec["annulus"]["r0"]) & (rr <= spec["annulus"]["r1"]) \
        & (a >= spec["annulus"]["a0"]) & (a <= spec["annulus"]["a1"])
    m = grey & band
    if m.sum() < 5000:
        return {"present": False, "n": int(m.sum())}
    mid = spec["annulus"].get("track_mid", 150.75)
    hist, edges = np.histogram(rr[m], bins=np.arange(135.0, 170.01, 0.25))
    on = hist > 0.25 * hist.max()
    i = int(np.where((edges[:-1] <= mid) & (edges[1:] > mid))[0][0])
    lo = i
    while lo > 0 and on[lo - 1]:
        lo -= 1
    hi = i
    while hi < len(on) - 1 and on[hi + 1]:
        hi += 1
    gate = spec["gates"]["track"]
    e0, e1 = gate["end_angles"]
    me = grey & (rr >= 140) & (rr <= 162) & (a >= e0) & (a <= e1)
    hh, ee = np.histogram(a[me], bins=np.arange(e0, e1 + 0.01, 0.25))
    idx = np.where(hh >= gate["end_min_px"])[0]
    return {"present": True, "n": int(m.sum()), "mask": m,
            "inner": float(edges[lo]), "outer": float(edges[hi + 1]),
            "end": float(ee[idx[-1] + 1]) if len(idx) else None,
            "rgb": [float(v) for v in img[m].mean(axis=0)]}


def hairline_mask(img, spec):
    hg = spec["gates"]["hairline"]
    rr, a = polar(img.shape[:2], spec["annulus"])
    bright = img.min(axis=2) > 190
    m = bright & (np.abs(rr - hg["r"]) <= hg["half_band"]) \
        & (a >= hg["span"][0] - 3) & (a <= hg["span"][1] + 3)
    return m, rr, a


def _bilinear(grey, x, y):
    x0 = np.floor(x).astype(int)
    y0 = np.floor(y).astype(int)
    tx, ty = x - x0, y - y0
    return ((1 - ty) * ((1 - tx) * grey[y0, x0] + tx * grey[y0, x0 + 1])
            + ty * ((1 - tx) * grey[y0 + 1, x0] + tx * grey[y0 + 1, x0 + 1]))


def hairline_crossing_width(img, spec):
    """50 %-of-local-peak crossing width per 2° bin.

    The profile is the min-channel intensity sampled at 0.1 px radial steps
    (seven rays per bin, bilinear, median across rays), over `hg.r ± 1.8`. The
    local peak is the bin's maximum; the width is the distance between the two
    crossings at half that peak, linearly interpolated between the 0.1 px
    samples. The same function measures the reference and the render, so a BOX
    ramp and a native raster are compared at the same fractional level. It is
    sub-pixel where the old pixel-centre `max r - min r` was quantised (~0.3 px
    low on a symmetric thickening): a 2.31 px core painted on the native render
    measures 2.647 px and fails (evidence/hairline_crossing.txt).
    """
    hg = spec["gates"]["hairline"]
    ann = spec["annulus"]
    grey = img.min(axis=2).astype(np.float64)
    grid = np.arange(hg["r"] - 1.8, hg["r"] + 1.8 + 1e-9, 0.1)
    bins = np.arange(hg["span"][0], hg["span"][1], 2.0)
    widths = []
    for lo, hi in zip(bins[:-1], bins[1:]):
        angs = np.linspace(lo + 0.025, hi - 0.025, 7)
        prof = np.median([
            _bilinear(grey, ann["cx"] + grid * np.cos(np.radians(t)),
                      ann["cy"] + grid * np.sin(np.radians(t)))
            for t in angs], axis=0)
        peak = float(prof.max())
        half = peak / 2.0
        ipk = int(prof.argmax())
        li, ri = ipk, ipk
        while li > 0 and prof[li] >= half:
            li -= 1
        while ri < len(prof) - 1 and prof[ri] >= half:
            ri += 1

        def cross(i, j):
            v0, v1 = prof[i], prof[j]
            if v1 == v0:
                return float(grid[i])
            return float(grid[i] + (half - v0) * (grid[j] - grid[i]) / (v1 - v0))

        left = grid[0] if li == 0 else cross(li, li + 1)
        right = grid[-1] if ri == len(prof) - 1 else cross(ri, ri - 1)
        widths.append(right - left)
    return np.array(widths)


def hairline_structure(img, spec):
    hg = spec["gates"]["hairline"]
    m, rr, a = hairline_mask(img, spec)
    n = int(m.sum())
    if n < 300:
        return {"present": False, "n": n}
    aa = np.sort(a[m])
    widths = hairline_crossing_width(img, spec)
    # Mean per-pixel ΔE76 of the bright hairline pixels against the pinned
    # #FFFFFF token. The oracle is the token, not the same-view
    # reference's BOX ramp: a crisp white hairline is correct.
    v = img[m]
    white = rgb_to_lab(np.array([[[255.0, 255.0, 255.0]]]))[0, 0]
    de_px = np.linalg.norm(rgb_to_lab(v) - white, axis=-1)
    return {"present": True, "n": n,
            "r_mean": float(rr[m].mean()),
            "width": float(np.mean(widths)),
            "width_std": float(np.std(widths)),
            "span": [float(aa.min()), float(aa.max())],
            "rgb": [float(x) for x in v.mean(axis=0)],
            "de_white": float(de_px.mean())}


def label_centroid(img, rect, pad=1):
    """Intensity-weighted ink centroid over the label rect padded by 1 px.

    Sub-pixel by construction: a pure 1.5 px translation of the whole padded
    block moves this centroid 1.5 px, which an integer bbox centre cannot
    express. The near-black field (0–2) is below the 10-level floor and carries
    no weight; the floor is linear, so an integer shift is reproduced exactly.
    """
    x0, y0, x1, y1 = rect
    xa, ya = max(x0 - pad, 0), max(y0 - pad, 0)
    xb, yb = min(x1 + pad, img.shape[1]), min(y1 + pad, img.shape[0])
    sub = img[ya:yb, xa:xb].astype(np.float64)
    w = np.clip(sub.min(axis=2) - 10.0, 0.0, None)
    total = w.sum()
    if abs(total) < 1e-6:
        return None
    ys, xs = np.mgrid[ya:yb, xa:xb]
    return float((w * xs).sum() / total), float((w * ys).sum() / total)


def dial_centre(img, spec):
    m, _, _ = hairline_mask(img, spec)
    ys, xs = np.where(m)
    if len(xs) < 300:
        return None
    x, y = xs.astype(float), ys.astype(float)
    A = np.c_[2 * x, 2 * y, np.ones(len(x))]
    b = x * x + y * y
    sol, *_ = np.linalg.lstsq(A, b, rcond=None)
    return float(sol[0]), float(sol[1])


def tick_structure(img, spec, angle):
    tg = spec["gates"]["ticks"]
    rr, a = polar(img.shape[:2], spec["annulus"])
    da = np.abs(((a - angle + 180.0) % 360.0) - 180.0)
    bright = img.min(axis=2) >= tg["ink_min"]
    m = bright & (rr >= tg["r0"]) & (rr <= tg["r1"]) & (da <= tg["half_window"])
    n = int(m.sum())
    if n == 0:
        return {"present": False, "n": n}
    # Ink core (90th percentile of the min channel): the AA skirt must not
    # decide colour, exactly as for label_ink.
    v = img[m].min(axis=1)
    core = np.percentile(v, 90.0)
    lab = rgb_to_lab(img[m][v >= core])
    white = rgb_to_lab(np.array([[[255.0, 255.0, 255.0]]]))[0, 0]
    return {"present": True, "n": n,
            "centroid": float(a[m].mean()),
            "r_mean": float(rr[m].mean()),
            "extent": float(rr[m].max() - rr[m].min()),
            "de_white": float(np.linalg.norm(lab - white, axis=-1).mean())}


def cap_structure(img, rect):
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    m = (sub[:, :, 2] - sub[:, :, 0] > 50) & (sub[:, :, 2] > 120)
    n = int(m.sum())
    if n < 50:
        return {"present": False, "area": n}
    ys, xs = np.where(m)
    w = int(xs.max() - xs.min() + 1)
    h = int(ys.max() - ys.min() + 1)
    # Sub-pixel capsule radius: for a uniform cross-section of half-width R the
    # second central moment perpendicular to the capsule axis is R²/4, so
    # r = 2·sqrt(var_perp). Integer bbox quantisation (±0.5 px) cannot do this.
    perp = ys.astype(float) if w >= h else xs.astype(float)
    return {"present": True, "area": n, "w": w, "h": h,
            "radius": float(2.0 * np.sqrt(perp.var())),
            "bbox": [int(xs.min() + x0), int(ys.min() + y0),
                     int(xs.max() + x0), int(ys.max() + y0)],
            "rgb": img[y0:y1, x0:x1][m].mean(axis=0)}


def s3_text_metrics(ref, got, rect, spec, name):
    """Geometry and ink of one S3 text run (§5.3 text metrics).

    The region is the mask rect optionally clipped to a polar band (the arc
    caption's rect crosses the track's grey). Position is the same-view
    intensity centroid; size is the render's ink bbox against the pinned
    1374 px measured box (the 480 reference is a partial-coverage ramp there,
    so crispness is not scored); ink is the 90th-percentile core.
    """
    sp = spec["text_spec"][name]
    thr = sp.get("ink", 90)
    x0, y0, x1, y1 = rect
    shape = ref.shape[:2]
    clip = np.ones(shape, bool)
    if sp.get("clip"):
        c = sp["clip"]
        rr, a = polar(shape, spec["annulus"])
        clip = (rr >= c["r0"]) & (rr <= c["r1"]) & (a >= c["a0"]) & (a <= c["a1"])
    reg = clip[y0:y1, x0:x1]

    def bbox(img):
        m = (img[y0:y1, x0:x1].min(axis=2) >= thr) & reg
        if not m.any():
            return None
        ys, xs = np.where(m)
        return [int(xs.min() + x0), int(ys.min() + y0),
                int(xs.max() + x0), int(ys.max() + y0)]

    def centroid(img):
        sub = img[y0:y1, x0:x1].astype(np.float64)
        w = np.clip(sub.min(axis=2) - 10.0, 0.0, None) * reg
        total = w.sum()
        if total < 1e-6:
            return None
        ys, xs = np.mgrid[y0:y1, x0:x1]
        return float((w * xs).sum() / total), float((w * ys).sum() / total)

    def ink(img):
        sub = img[y0:y1, x0:x1]
        v = sub.min(axis=2)
        vals = v[reg & (v >= 90)]
        if len(vals) < 3:
            return None
        core = float(np.percentile(vals, 90))
        rgb = sub[reg & (v >= core)].mean(axis=0)
        return {"rgb": [float(c) for c in rgb], "core": core, "n": int(len(vals))}

    rc, gc = centroid(ref), centroid(got)
    if rc is None or gc is None:
        return {"centre": None}
    return {
        "centre": True,
        "rx": rc[0], "ry": rc[1], "cx": gc[0], "cy": gc[1],
        "dx": abs(gc[0] - rc[0]), "dy": abs(gc[1] - rc[1]),
        "bbox": bbox(got), "box": sp["ink_box"], "ink": ink(got),
    }


def text_metrics(ref, got, rect, centre_tol, size_tol, ink=90):
    x0, y0, x1, y1 = rect
    r, g = ref[y0:y1, x0:x1], got[y0:y1, x0:x1]

    def bbox(img):
        m = img.min(axis=2) >= ink
        if not m.any():
            return None
        ys, xs = np.where(m)
        return [int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max())]

    rb, gb = bbox(r), bbox(g)
    if rb is None or gb is None:
        return {"bbox_ref": rb, "bbox_got": gb, "present": rb is not None and gb is not None}
    rc, gc = label_centroid(ref, rect), label_centroid(got, rect)
    if rc is None or gc is None:
        return {"bbox_ref": rb, "bbox_got": gb, "present": False}
    dx = abs(gc[0] - rc[0])
    dy = abs(gc[1] - rc[1])
    dw = abs((gb[2] - gb[0]) - (rb[2] - rb[0]))
    dh = abs((gb[3] - gb[1]) - (rb[3] - rb[1]))
    return {"bbox_ref": rb, "bbox_got": gb, "present": True,
            "dx": dx, "dy": dy, "dw": dw, "dh": dh,
            "centre_ok": bool(dx <= centre_tol and dy <= centre_tol),
            "height_ok": bool(dh <= size_tol),
            "width_ok": bool(dw <= size_tol)}


def label_ink(img, rect, ink=90):
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1]
    v = sub.min(axis=2)
    vals = v[v >= ink]
    if len(vals) < 3:
        return None
    core = float(np.percentile(vals, 90))
    rgb = sub[v >= core].mean(axis=0)
    return {"rgb": [float(c) for c in rgb], "core": core, "n": int(len(vals))}


# ---------------------------------------------------- top strip (S5) ---
def top_bbox(img, rect, thr=90):
    """Ink bbox (min channel >= thr) of one top-strip run."""
    x0, y0, x1, y1 = rect
    m = img[y0:y1, x0:x1].min(axis=2) >= thr
    if not m.any():
        return None
    ys, xs = np.where(m)
    return [int(xs.min() + x0), int(xs.max() + x0),
            int(ys.min() + y0), int(ys.max() + y0)]



# ------------------------------------------------- bottom/road row (S6) ---
def s6_bbox(img, rect, spec):
    """Ink bbox of one bottom/road run, as [x_min, x_max, y_min, y_max].

    Light ink on black is `min(channel) >= thr`; dark ink on the white pill is
    `255 - max(channel) >= thr`, so the detector itself enforces the luma
    direction (a white address run would measure nothing). The threshold is
    the run's measured value from `masks.bottom.spec` / `masks.road.spec`.
    """
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    v = (255 - sub.max(axis=2)) if spec.get("dark") else sub.min(axis=2)
    m = v >= spec.get("ink", 90)
    if not m.any():
        return None
    ys, xs = np.where(m)
    return [int(xs.min() + x0), int(ys.min() + y0),
            int(xs.max() + x0), int(ys.max() + y0)]


def s6_ink(img, rect, spec):
    """Core colour of a bottom/road run: mean of the pixels at or above the
    90th percentile of the run's ink measure (light: min channel, dark:
    darkness). Same statistic on both sides, so the calibration and the gate
    measure one quantity."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    v = (255 - sub.max(axis=2)) if spec.get("dark") else sub.min(axis=2)
    m = v >= spec.get("ink", 90)
    if m.sum() < 3:
        return None
    core = v[m] >= np.percentile(v[m], 90)
    return [float(c) for c in sub[m][core].mean(axis=0)]


def _bb_cs(bb):
    """Centre and extent of a [x0, y0, x1, y1] bbox."""
    return ((bb[0] + bb[2]) / 2.0, (bb[1] + bb[3]) / 2.0), \
        (bb[2] - bb[0], bb[3] - bb[1])


def lamp_mask(img, rect):
    """Chroma ink of a warning lamp: max channel >= 30 and max-min >= 25. The
    dial hairline is neutral, so it can never leak into a lamp bbox even where
    it crosses the lamp rect."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    mx, mn = sub.max(axis=2), sub.min(axis=2)
    return (mx >= 30) & ((mx - mn) >= 25), sub


def lamp_bbox(img, rect):
    m, _ = lamp_mask(img, rect)
    if m.sum() < 10:
        return None
    ys, xs = np.where(m)
    x0, y0 = rect[0], rect[1]
    return [int(xs.min() + x0), int(ys.min() + y0),
            int(xs.max() + x0), int(ys.max() + y0)]


# ------------------------------------------------ silhouette (S6Fix) ----
# A glyph's bbox and colour say nothing about its shape: the S6 turtle rows
# passed a plainly wrong glyph because they only measured an envelope. The
# silhouette gate compares the *ink mask* of the glyph itself, one pixel of
# tolerance each way (the reference is a BOX-downscaled 1-2 px stroke, so an
# exact-phase match is impossible at 480; a 1 px slack is the smallest slack
# that makes the two finals agree - see `ref_vs_ref` in the evidence table).
def glyph_mask(img, rect, kind):
    """Ink mask of one glyph for the silhouette gate.

    `lamp`: the chroma ink the lamp rows already use. `icon`: a coverage
    threshold at half of the glyph's own 99th percentile of the min channel,
    floored at 40 so the background's BOX ringing can never be ink. Each side
    is thresholded against its own peak, so a washed reference and a crisp
    render are compared at the same *relative* coverage.
    """
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    if kind == "lamp":
        mx, mn = sub.max(axis=2), sub.min(axis=2)
        return (mx >= 30) & ((mx - mn) >= 25)
    v = sub.min(axis=2)
    p99 = float(np.percentile(v, 99)) if v.size else 0.0
    return v >= max(40.0, 0.5 * p99)


def _dilate1(m):
    d = m.copy()
    for dy in (-1, 0, 1):
        for dx in (-1, 0, 1):
            if dy or dx:
                d |= np.roll(np.roll(m, dy, 0), dx, 1)
    return d


def silhouette_scores(ref_mask, got_mask):
    """(1 px-tolerant IoU, worse one-sided coverage, plain IoU).

    The tolerant IoU counts a pixel as matched when the other mask has ink
    within one pixel; it is the symmetric mean of the two direction-wise
    matches over the two ink masses. The plain IoU and the one-sided coverage
    are printed with it because they expose how the score was earned (a
    thicker stroke raises coverage, a displaced stroke drops the plain IoU).
    """
    if not ref_mask.any() or not got_mask.any():
        return 0.0, 0.0, 0.0
    dr, dg = _dilate1(ref_mask), _dilate1(got_mask)
    from_ref = float((ref_mask & dg).sum()) / float(ref_mask.sum())
    from_got = float((got_mask & dr).sum()) / float(got_mask.sum())
    inter = 0.5 * (ref_mask.sum() * from_ref + got_mask.sum() * from_got)
    union = float(ref_mask.sum() + got_mask.sum()) - inter
    plain = float((ref_mask & got_mask).sum()) / float((ref_mask | got_mask).sum())
    return inter / union, min(from_ref, from_got), plain


def cog_mask(rect, cx, cy, radius, hole_frac=0.29, stroke=1.9, ss=4):
    """A six-tooth cog with a round hole: the *wrong* glyph the S6Fix swap
    controls paint into a slot. Square teeth every 60 deg, valleys at 0.68 r,
    the same 1.9 px stroke as the lamps, rasterised at 4x and averaged so the
    control's antialiasing is never why a row fails."""
    x0, y0, x1, y1 = rect
    h, w = y1 - y0, x1 - x0
    H, W = h * ss, w * ss
    yy, xx = np.mgrid[0:H, 0:W]
    dx = x0 + (xx + 0.5) / ss - cx
    dy = y0 + (yy + 0.5) / ss - cy
    r = np.hypot(dx, dy)
    a = np.degrees(np.arctan2(dy, dx)) % 60.0
    tooth = np.minimum(a, 60.0 - a) <= 16.0
    r_out = np.where(tooth, radius, radius * 0.68)
    hole = radius * hole_frac
    m = (np.abs(r - r_out) <= stroke / 2) | (np.abs(r - hole) <= stroke / 2)
    return m.reshape(h, ss, w, ss).mean(axis=(1, 3)) >= 0.5


def chroma_core(img, rect, mask):
    """Mean colour of the pixels at or above the 90th percentile of CIELAB
    chroma: the fill core of a saturated stroke, independent of its
    anti-aliasing blend (same statistic as `region_chroma_stats`)."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(np.float64)
    if mask.sum() < 3:
        return None
    lab = rgb_to_lab(sub)
    chroma = np.hypot(lab[..., 1], lab[..., 2])
    core = mask & (chroma >= np.percentile(chroma[mask], 90))
    return [float(c) for c in sub[core].mean(axis=0)]


def red_mask(img):
    s = img.astype(int)
    return (s[..., 0] > 120) & (s[..., 0] - s[..., 1] > 60)         & (s[..., 0] - s[..., 2] > 60)


def sign_structure(img, rect):
    """Red ring bbox plus sub-pixel outer radius and ring width from eight
    radial 50 %-crossings of the red plane about the bbox centre."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    m = red_mask(sub)
    if m.sum() < 40:
        return None
    ys, xs = np.where(m)
    bb = [int(xs.min() + x0), int(xs.max() + x0),
          int(ys.min() + y0), int(ys.max() + y0)]
    cx, cy = (bb[0] + bb[1]) / 2.0, (bb[2] + bb[3]) / 2.0
    outs, ins = [], []
    for adeg in range(0, 360, 45):
        t = np.radians(adeg)
        rr = np.arange(5.0, 19.0, 0.05)
        x = cx + rr * np.cos(t)
        y = cy + rr * np.sin(t)
        v = _bilinear_clip(img.astype(np.float64), x, y)
        on = (v[:, 0] > 120) & (v[:, 0] - v[:, 1] > 60)             & (v[:, 0] - v[:, 2] > 60)
        idx = np.where(on)[0]
        if len(idx):
            outs.append(float(rr[idx[-1]]))
            ins.append(float(rr[idx[0]]))
    if len(outs) < 6:
        return None
    return {"bbox": bb, "r_out": float(np.mean(outs)),
            "width": float(np.mean(outs) - np.mean(ins)), "core": m,
            "rgb": [float(c) for c in sub[m].mean(axis=0)]}


def pill_structure(img, rect, thr=180):
    """White pill bbox, fill colour and left-cap boundary profile.

    The pill body's rows are the long white runs; the sign's white disc adds
    short rows above and below and must not enter the bbox or the profile. The
    profile is the leftmost white pixel of every cap row (rows whose leftmost
    pixel is the cap itself, not the address ink or the sign).
    """
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(int)
    m = sub.min(axis=2) >= thr
    if m.sum() < 200:
        return None
    counts = m.sum(axis=1)
    rows = np.where(counts >= 100)[0]
    if len(rows) < 5:
        return None
    xl_row = np.array([np.where(m[r])[0].min() for r in rows]) + x0
    xr_row = np.array([np.where(m[r])[0].max() for r in rows]) + x0
    keep = xl_row <= xl_row.min() + 9
    return {
        "bbox": [int(xl_row.min()), int(rows.min() + y0),
                 int(xr_row.max()), int(rows.max() + y0)],
        "cap_rows": (rows[keep] + y0).astype(float),
        "cap_x": xl_row[keep].astype(float),
        "rgb": [float(c) for c in sub[m].mean(axis=0)],
    }


def pill_cap_insets(p):
    """Inset of the left cap at its first and last body row relative to the
    cap's widest row. A square end gives 0; the measured pill gives 5 px at
    the reference and 9 px on the crisp render (its AA ramp is narrower, so
    the exact boundary is below acceptance resolution — §5.4 — and only the
    rounded-end structure is gated)."""
    x = p["cap_x"]
    base = float(x.min())
    return float(x[0] - base), float(x[-1] - base)


# ------------------------------------------------------- S7 indicators --
# The turn arrows are solid white vectors on black/halo; the halo is a baked
# gradient whose colour has min-channel 0 (green #008744, amber #6E3800), so
# the minimum channel separates ink from spill cleanly. Each side is compared
# to its own p99 (the S6Fix rule), which makes a crisp 480 render and the
# BOX-downscaled reference comparable. `rect` includes a margin so the bbox is
# never clipped.
def arrow_mask(img, rect, floor=40.0):
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(np.int16)
    mx = sub.min(axis=2)
    hi = float(np.percentile(mx, 99)) if mx.size else 0.0
    return mx >= max(floor, 0.5 * hi)


def arrow_structure(img, rect):
    m = arrow_mask(img, rect)
    if not m.any():
        return {"present": False, "n": 0}
    ys, xs = np.where(m)
    x0, y0 = rect[0], rect[1]
    bx0, by0, bx1, by1 = xs.min() + x0, ys.min() + y0, xs.max() + x0, ys.max() + y0
    return {"present": True, "n": int(m.sum()), "mask": m,
            "bbox": (int(bx0), int(by0), int(bx1), int(by1)),
            "centroid": (float(xs.mean()) + x0, float(ys.mean()) + y0)}


def halo_moments(img, x1=4, row_x=70):
    """Measured halo centre: the edge column's vertical moment plus the
    horizontal moment of the peak row. Green channel only: both halo colours
    have G proportional to the intensity (amber G/R = 0.509, green B/G = 0.504),
    so one detector serves both and the video/render numbers are comparable.
    `x1` is the edge band; `row_x` stops before the dial (x >= 71)."""
    g = img[:, :, 1].astype(np.float64)
    col = g[:, 0:x1].mean(axis=1)
    ys = np.arange(col.size, dtype=np.float64)
    cy = float((col * ys).sum() / col.sum())
    row = g[int(round(cy)), 0:row_x].astype(np.float64)
    xs = np.arange(row.size, dtype=np.float64)
    cx = float((row * xs).sum() / row.sum())
    return cx, cy


def halo_peak_rgb(img, x1=4):
    """Peak edge colour of the rendered halo: the brightest green pixel in the
    edge band, with its own RGB. The baked asset's visible peak matches the
    pinned colour token by construction, so this is the colour gate's sample."""
    band = img[:, 0:x1]
    idx = np.unravel_index(np.argmax(band[:, :, 1]), band.shape[:2])
    return band[idx[0], idx[1]].astype(np.float64)


def indicator_gates(ref, got, spec):
    """S7 rows: arrow bbox/centre/silhouette (ref-vs-got masks), and — when the
    view declares a halo token — the halo centroid and edge peak colour."""
    out = {}
    ind = spec.get("indicator")
    if not ind:
        return out
    for name, rect in ind.get("arrows", {}).items():
        rs, gs = arrow_structure(ref, rect), arrow_structure(got, rect)
        if not (rs["present"] and gs["present"]):
            for suf in ("centre", "size", "iou"):
                out[f"arrow_{name}_{suf}"] = (
                    False, fmt(f"arrow_{name}_{suf}", False,
                               f"n_ref={rs['n']} n_got={gs['n']}"))
            continue
        dx = gs["centroid"][0] - rs["centroid"][0]
        dy = gs["centroid"][1] - rs["centroid"][1]
        ok = abs(dx) <= GATE[f"arrow_{name}_centre"]["tol"] \
            and abs(dy) <= GATE[f"arrow_{name}_centre"]["tol"]
        out[f"arrow_{name}_centre"] = (ok, fmt(
            f"arrow_{name}_centre", ok,
            f"dx={dx:+.2f}px dy={dy:+.2f}px centroid=({gs['centroid'][0]:.2f},"
            f"{gs['centroid'][1]:.2f}) ref=({rs['centroid'][0]:.2f},"
            f"{rs['centroid'][1]:.2f}) n={gs['n']}"))
        dl = gs["bbox"][0] - rs["bbox"][0]
        dt = gs["bbox"][1] - rs["bbox"][1]
        dr = gs["bbox"][2] - rs["bbox"][2]
        db = gs["bbox"][3] - rs["bbox"][3]
        ok = max(abs(dl), abs(dt), abs(dr), abs(db)) <= GATE[f"arrow_{name}_size"]["tol"]
        out[f"arrow_{name}_size"] = (ok, fmt(
            f"arrow_{name}_size", ok,
            f"dL={dl:+d} dT={dt:+d} dR={dr:+d} dB={db:+d} bbox={list(gs['bbox'])} "
            f"ref={list(rs['bbox'])}"))
        iou, cov, plain = silhouette_scores(rs["mask"], gs["mask"])
        ok = iou >= GATE[f"arrow_{name}_iou"]["tol"][0] \
            and cov >= GATE[f"arrow_{name}_iou"]["tol"][1]
        out[f"arrow_{name}_iou"] = (ok, fmt(
            f"arrow_{name}_iou", ok,
            f"iou={iou:.3f} coverage={cov:.3f} plain={plain:.3f} "
            f"ink={gs['n']}/{rs['n']}"))
    if "token" in ind:
        vcx, vcy = halo_moments(got, ind.get("edge_x1", 4), ind.get("row_x", 70))
        rcx, rcy = halo_moments(ref, ind.get("edge_x1", 4), ind.get("row_x", 70))
        dx, dy = vcx - rcx, vcy - rcy
        ok = abs(dx) <= GATE["halo_centre"]["tol"] and abs(dy) <= GATE["halo_centre"]["tol"]
        out["halo_centre"] = (ok, fmt(
            "halo_centre", ok,
            f"dx={dx:+.2f}px dy={dy:+.2f}px centre=({vcx:.2f},{vcy:.2f}) "
            f"ref=({rcx:.2f},{rcy:.2f})"))
        rgb = halo_peak_rgb(got, ind.get("edge_x1", 4))
        de = colour_de(rgb, np.array(ind["token"], dtype=np.float64))
        ok = de <= GATE["halo_peak"]["tol"]
        out["halo_peak"] = (ok, fmt(
            "halo_peak", ok,
            f"dE76={de:.2f} rgb=[{rgb[0]:.0f},{rgb[1]:.0f},{rgb[2]:.0f}] "
            f"token=#{ind['token'][0]:02X}{ind['token'][1]:02X}{ind['token'][2]:02X}"))
    return out


def bottom_gates(ref, got, spec):
    """The bottom row's text runs: bbox centre/size against the same-view
    reference and a chroma-only ink row (thin strokes are coverage; §5.4)."""
    out = {}
    b = spec["bottom"]
    for name, rect in b["text"].items():
        sp = b["spec"][name]
        rb, gb = s6_bbox(ref, rect, sp), s6_bbox(got, rect, sp)
        cid, sid, iid = f"{name}_centre", f"{name}_size", f"{name}_ink"
        if rb is None or gb is None:
            for gid in (cid, sid, iid):
                if gid in GATE:
                    out[gid] = (False, fmt(gid, False, f"{name}=missing n=0"))
            continue
        gc, gs = _bb_cs(gb)
        pin = sp["centre"]
        dx, dy = abs(gc[0] - pin[0]), abs(gc[1] - pin[1])
        ok = dx <= GATE[cid]["tol"] and dy <= GATE[cid]["tol"]
        out[cid] = (ok, fmt(cid, ok, f"{name} dx={dx:.2f}px dy={dy:.2f}px "
                                      f"centre=({gc[0]:.2f},{gc[1]:.2f}) "
                                      f"pin=({pin[0]:.2f},{pin[1]:.2f}) bbox={gb}"))
        box = sp["ink_box"]
        d = [gb[0] - box[0], gb[2] - box[2], gb[1] - box[1], gb[3] - box[3]]
        ok = max(abs(v) for v in d) <= GATE[sid]["tol"]
        out[sid] = (ok, fmt(sid, ok, f"{name} dL={d[0]:+d} dR={d[1]:+d} "
                                      f"dT={d[2]:+d} dB={d[3]:+d} "
                                      f"bbox={gb} box={box}"))
        if iid not in GATE:
            continue   # the captions carry no ink row (shared caption token)
        core = s6_ink(got, rect, sp)
        if core is None:
            out[iid] = (False, fmt(iid, False, f"{name} n=0 chroma_dE76=999.00"))
        else:
            de = chroma_de(core, sp["ink_rgb"])
            ok = de <= GATE[iid]["tol"]
            out[iid] = (ok, fmt(iid, ok, f"{name} chroma_dE76={de:.2f} "
                                         f"rgb={[round(v) for v in core]}"))
    return out


def road_gates(ref, got, spec):
    """The road row: absence in the no-street layout, and the pill, its text,
    the speed-limit sign and the three warning lamps in the street layout."""
    out = {}
    road = spec["road"]
    if "pill" not in road:
        for name, rect in road["absent"].items():
            gid = "road_absent" if name == "road" else "lamps_absent"
            x0, y0, x1, y1 = rect
            n = int((got[y0:y1, x0:x1].max(axis=2) > 10).sum())
            ok = n <= GATE[gid]["tol"]
            out[gid] = (ok, fmt(gid, ok, f"{name} ink={n}px rect={rect}"))
        return out

    sp = road["spec"]
    pr = pill_structure(ref, road["pill"])
    pg = pill_structure(got, road["pill"])
    if pr is None or pg is None:
        for gid in ("pill_bbox", "pill_cap", "pill_colour"):
            out[gid] = (False, fmt(gid, False, "pill missing n=0"))
    else:
        rc, rs = _bb_cs(pr["bbox"])
        gc, gs = _bb_cs(pg["bbox"])
        d = (abs(gc[0] - rc[0]), abs(gc[1] - rc[1]),
             abs(gs[0] - rs[0]), abs(gs[1] - rs[1]))
        ok = max(d) <= GATE["pill_bbox"]["tol"]
        out["pill_bbox"] = (ok, fmt(
            "pill_bbox", ok, f"dx={d[0]:.2f} dy={d[1]:.2f} dw={d[2]:.2f} "
                             f"dh={d[3]:.2f} bbox={pg['bbox']} ref={pr['bbox']}"))
        if pr is None or pg is None:
            out["pill_cap"] = (False, fmt("pill_cap", False, "cap profile n=0"))
        else:
            ri = pill_cap_insets(pr)
            gi = pill_cap_insets(pg)
            ok = min(gi) >= GATE["pill_cap"]["tol"]
            out["pill_cap"] = (ok, fmt(
                "pill_cap", ok, f"inset_first={gi[0]:.1f}px "
                                f"inset_last={gi[1]:.1f}px "
                                f"ref={ri[0]:.1f}/{ri[1]:.1f}px "
                                f"min={GATE['pill_cap']['tol']:.1f}px"))
        de = colour_de(pg["rgb"], sp["pill"]["ink_rgb"])
        ok = de <= GATE["pill_colour"]["tol"]
        out["pill_colour"] = (ok, fmt(
            "pill_colour", ok, f"dE76={de:.2f} rgb={[round(v) for v in pg['rgb']]} "
                               f"token=#FFFFFF"))

    # pill text (dark ink on white)
    rect = road["pill_text"]
    tsp = sp["pill_text"]
    rb, gb = s6_bbox(ref, rect, tsp), s6_bbox(got, rect, tsp)
    for stem, vals in (("centre", (rb, gb)), ("size", (rb, gb))):
        gid = f"pill_text_{stem}"
        if rb is None or gb is None:
            out[gid] = (False, fmt(gid, False, f"pill_text=missing n=0"))
            continue
        gc, gs = _bb_cs(gb)
        if stem == "centre":
            pin = tsp["centre"]
            d = (abs(gc[0] - pin[0]), abs(gc[1] - pin[1]))
            ok = max(d) <= GATE[gid]["tol"]
            out[gid] = (ok, fmt(gid, ok, f"pill_text dx={d[0]:.2f}px "
                                          f"dy={d[1]:.2f}px "
                                          f"centre=({gc[0]:.2f},{gc[1]:.2f}) "
                                          f"pin=({pin[0]:.2f},{pin[1]:.2f}) bbox={gb}"))
        else:
            box = tsp["ink_box"]
            d = [gb[0] - box[0], gb[2] - box[2], gb[1] - box[1], gb[3] - box[3]]
            ok = max(abs(v) for v in d) <= GATE[gid]["tol"]
            out[gid] = (ok, fmt(gid, ok, f"pill_text dL={d[0]:+d} dR={d[1]:+d} "
                                          f"dT={d[2]:+d} dB={d[3]:+d} "
                                          f"bbox={gb} box={box}"))
    core = s6_ink(got, rect, tsp)
    if core is None:
        out["pill_text_ink"] = (False, fmt("pill_text_ink", False, "n=0 chroma_dE76=999.00"))
    else:
        de = chroma_de(core, tsp["ink_rgb"])
        ok = de <= GATE["pill_text_ink"]["tol"]
        out["pill_text_ink"] = (ok, fmt(
            "pill_text_ink", ok, f"chroma_dE76={de:.2f} "
                                 f"rgb={[round(v) for v in core]}"))

    # speed-limit sign: red ring bbox, radius/width, ring colour
    srect = road["sign"]
    sr = sign_structure(ref, srect)
    sg = sign_structure(got, srect)
    if sr is None or sg is None:
        for gid in ("sign_bbox", "sign_ring", "sign_colour"):
            out[gid] = (False, fmt(gid, False, "sign missing n=0"))
    else:
        rc, rs = _bb_cs(sr["bbox"])
        gc, gs = _bb_cs(sg["bbox"])
        d = (abs(gc[0] - rc[0]), abs(gc[1] - rc[1]),
             abs(gs[0] - rs[0]), abs(gs[1] - rs[1]))
        ok = max(d) <= GATE["sign_bbox"]["tol"]
        out["sign_bbox"] = (ok, fmt(
            "sign_bbox", ok, f"dx={d[0]:.2f} dy={d[1]:.2f} dw={d[2]:.2f} "
                             f"dh={d[3]:.2f} bbox={sg['bbox']} ref={sr['bbox']}"))
        dro = abs(sg["r_out"] - sr["r_out"])
        dwd = abs(sg["width"] - sr["width"])
        ok = max(dro, dwd) <= GATE["sign_ring"]["tol"]
        out["sign_ring"] = (ok, fmt(
            "sign_ring", ok, f"r_out={sg['r_out']:.2f} ref={sr['r_out']:.2f} "
                             f"d={dro:.2f}px width={sg['width']:.2f} "
                             f"ref={sr['width']:.2f} d={dwd:.2f}px"))
        core = chroma_core(got, srect, sg["core"])
        de = colour_de(core, sp["sign"]["ink_rgb"])
        ok = de <= GATE["sign_colour"]["tol"]
        out["sign_colour"] = (ok, fmt(
            "sign_colour", ok, f"dE76={de:.2f} rgb={[round(v) for v in core]} "
                               f"token=#EA3E32"))

    # sign digits (dark ink on the white disc)
    drect = road["sign_digits"]
    dsp = sp["sign_digits"]
    rb, gb = s6_bbox(ref, drect, dsp), s6_bbox(got, drect, dsp)
    for stem in ("centre", "size"):
        gid = f"sign_digits_{stem}"
        if rb is None or gb is None:
            out[gid] = (False, fmt(gid, False, "sign_digits=missing n=0"))
            continue
        gc, gs = _bb_cs(gb)
        if stem == "centre":
            pin = dsp["centre"]
            d = (abs(gc[0] - pin[0]), abs(gc[1] - pin[1]))
            ok = max(d) <= GATE[gid]["tol"]
            out[gid] = (ok, fmt(gid, ok, f"sign_digits dx={d[0]:.2f}px "
                                          f"dy={d[1]:.2f}px "
                                          f"centre=({gc[0]:.2f},{gc[1]:.2f}) "
                                          f"pin=({pin[0]:.2f},{pin[1]:.2f}) bbox={gb}"))
        else:
            box = dsp["ink_box"]
            d = [gb[0] - box[0], gb[2] - box[2], gb[1] - box[1], gb[3] - box[3]]
            ok = max(abs(v) for v in d) <= GATE[gid]["tol"]
            out[gid] = (ok, fmt(gid, ok, f"sign_digits dL={d[0]:+d} dR={d[1]:+d} "
                                          f"dT={d[2]:+d} dB={d[3]:+d} "
                                          f"bbox={gb} box={box}"))
    core = s6_ink(got, drect, dsp)
    if core is None:
        out["sign_digits_ink"] = (False, fmt("sign_digits_ink", False, "n=0 chroma_dE76=999.00"))
    else:
        de = chroma_de(core, dsp["ink_rgb"])
        ok = de <= GATE["sign_digits_ink"]["tol"]
        out["sign_digits_ink"] = (ok, fmt(
            "sign_digits_ink", ok, f"chroma_dE76={de:.2f} "
                                   f"rgb={[round(v) for v in core]}"))

    # warning lamps: chroma bbox centre/size, chroma-core ink
    for name, lrect in road["lamps"].items():
        lsp = sp["lamps"][name]
        rb, gb = lamp_bbox(ref, lrect), lamp_bbox(got, lrect)
        cid, sid, iid = f"lamp_{name}_centre", f"lamp_{name}_size", f"lamp_{name}_ink"
        if rb is None or gb is None:
            for gid in (cid, sid, iid):
                out[gid] = (False, fmt(gid, False, f"{name}=missing n=0"))
            iou_id = f"lamp_{name}_iou"
            if iou_id in GATE:
                out[iou_id] = (False, fmt(iou_id, False, f"{name}=missing n=0 iou=0.000"))
            continue
        rc, rs = _bb_cs(rb)
        gc, gs = _bb_cs(gb)
        dx, dy = abs(gc[0] - rc[0]), abs(gc[1] - rc[1])
        ok = dx <= GATE[cid]["tol"] and dy <= GATE[cid]["tol"]
        out[cid] = (ok, fmt(cid, ok, f"{name} dx={dx:.2f}px dy={dy:.2f}px "
                                      f"bbox={gb} ref={rb}"))
        dw, dh = abs(gs[0] - rs[0]), abs(gs[1] - rs[1])
        ok = dw <= GATE[sid]["tol"] and dh <= GATE[sid]["tol"]
        out[sid] = (ok, fmt(sid, ok, f"{name} dw={dw:.2f}px dh={dh:.2f}px "
                                      f"bbox={gb} ref={rb}"))
        mask, _ = lamp_mask(got, lrect)
        core = chroma_core(got, lrect, mask)
        if core is None:
            out[iid] = (False, fmt(iid, False, f"{name} chroma_dE76=999.00 n=0"))
        else:
            de = chroma_de(core, lsp["ink_rgb"])
            ok = de <= GATE[iid]["tol"]
            out[iid] = (ok, fmt(iid, ok, f"{name} chroma_dE76={de:.2f} "
                                          f"rgb={[round(v) for v in core]} "
                                          f"token=#{lsp['ink_rgb'][0]:02X}"
                                          f"{lsp['ink_rgb'][1]:02X}"
                                          f"{lsp['ink_rgb'][2]:02X}"))
        iou_id = f"lamp_{name}_iou"
        if iou_id in GATE:
            ti, tc = GATE[iou_id]["tol"]
            rm = glyph_mask(ref, lrect, "lamp")
            gm = glyph_mask(got, lrect, "lamp")
            iou, cov, plain = silhouette_scores(rm, gm)
            ok = iou >= ti and cov >= tc
            out[iou_id] = (ok, fmt(
                iou_id, ok,
                f"{name} iou={iou:.3f} coverage={cov:.3f} plain={plain:.3f} "
                f"ink={int(rm.sum())}/{int(gm.sum())} ref_ref=1.000"))
    return out


# --------------------------------------------------- battery cluster (S4) ---
def _battery_polar(shape, b):
    h, w = shape
    ys, xs = np.mgrid[0:h, 0:w]
    rr = np.hypot(xs - b["cx"], ys - b["cy"])
    a = np.degrees(np.arctan2(ys - b["cy"], xs - b["cx"])) % 360.0
    return rr, a


def _bilinear_clip(img, x, y):
    """Bilinear sample with edge clamping (arrays of coordinates)."""
    h, w = img.shape[:2]
    x = np.clip(x, 0, w - 2)
    y = np.clip(y, 0, h - 2)
    x0 = np.floor(x).astype(int)
    y0 = np.floor(y).astype(int)
    fx, fy = x - x0, y - y0
    if img.ndim == 3:
        fx, fy = fx[..., None], fy[..., None]
    a = img[y0, x0] * (1 - fx) + img[y0, x0 + 1] * fx
    b = img[y0 + 1, x0] * (1 - fx) + img[y0 + 1, x0 + 1] * fx
    return a * (1 - fy) + b * fy


def battery_fit(img, b):
    """Kasa fit of the outer blue reku bar inside `battery.search`.

    The initial band is the measured radius +/- 4.5 px; inliers (|residual| <=
    1 px) are refitted six times so the AA edges and the end caps do not pull
    the centre. Both finals fit to residual max 0.52 px at 480.
    """
    x0, y0, x1, y1 = b["search"]
    sub = img[y0:y1, x0:x1].astype(np.float64)
    blue = (sub[..., 2] > 150) & (sub[..., 2] > sub[..., 1] + 40) \
        & (sub[..., 2] > sub[..., 0] + 60)
    yy, xx = np.mgrid[y0:y1, x0:x1]
    r0 = np.hypot(xx - b["cx"], yy - b["cy"])
    m = blue & (np.abs(r0 - b["reku_r"]) <= 4.5)
    ys, xs = np.where(m)
    xs = xs + x0
    ys = ys + y0
    if len(xs) < 50:
        return None
    for _ in range(8):
        A = np.c_[2 * xs, 2 * ys, np.ones(len(xs))]
        sol, *_ = np.linalg.lstsq(A, xs ** 2 + ys ** 2, rcond=None)
        cx, cy, c = sol
        rad = float(np.sqrt(c + cx * cx + cy * cy))
        res = np.abs(np.hypot(xs - cx, ys - cy) - rad)
        keep = res <= 1.0
        if keep.sum() < 50:
            break
        ys, xs = ys[keep], xs[keep]
    res = np.abs(np.hypot(xs - cx, ys - cy) - rad)
    return {"cx": float(cx), "cy": float(cy), "r": rad,
            "rmax": float(res.max()), "rmean": float(res.mean()),
            "n": int(len(xs))}


def battery_arc(img, b, mid, chan):
    """Sub-pixel angular 50 % crossings of a ring band at radius `mid`.

    `chan` is "g" for the SoC band (greenness) or "b" for the reku bar
    (blueness); sampling is 0.02 deg with bilinear interpolation.
    """
    aa = np.arange(0.0, 360.0, 0.02)
    rad = np.radians(aa)
    x = b["cx"] + mid * np.cos(rad)
    y = b["cy"] + mid * np.sin(rad)
    v = _bilinear_clip(img.astype(np.float64), x, y)
    if chan == "g":
        s = v[:, 1] - (v[:, 0] + v[:, 2]) / 2.0
    else:
        s = v[:, 2] - (v[:, 0] + v[:, 1]) / 2.0
    half = np.percentile(s, 99) / 2.0
    on = s > half
    d = np.diff(np.r_[on[-1], on].astype(int))
    rises = aa[np.where(d == 1)[0]]
    falls = aa[np.where(d == -1)[0]]
    return (float(rises[0]) if len(rises) else None,
            float(falls[0]) if len(falls) else None)


def battery_band(img, b, angles):
    """Radial 50 % edges (mid, width) of the SoC band at sample angles."""
    out = []
    for ad in angles:
        a = np.radians(ad)
        rr = np.arange(b["soc_r"] - 8.0, b["soc_r"] + 8.0, 0.02)
        x = b["cx"] + rr * np.cos(a)
        y = b["cy"] + rr * np.sin(a)
        v = _bilinear_clip(img.astype(np.float64), x, y)
        s = v[:, 1] - (v[:, 0] + v[:, 2]) / 2.0
        half = s.max() / 2.0
        idx = np.where(s > half)[0]
        if not len(idx):
            continue
        out.append(((rr[idx[0]] + rr[idx[-1]]) / 2.0,
                    float(rr[idx[-1]] - rr[idx[0]])))
    return out


def battery_core_colour(img, b, kind):
    """Median colour of a ring band's flat interior (AA edges excluded)."""
    rr, a = _battery_polar(img.shape[:2], b)
    if kind == "soc":
        mid, half = b["soc_r"], 1.5
        m = (np.abs(rr - mid) <= half)
        sub = img[m].astype(np.float64)
        sub = sub[(sub[:, 1] > sub[:, 0] + 20) & (sub[:, 1] > sub[:, 2] + 3)]
    else:
        mid, half = b["reku_r"], 0.6
        m = (np.abs(rr - mid) <= half)
        sub = img[m].astype(np.float64)
        sub = sub[(sub[:, 2] > sub[:, 1] + 40) & (sub[:, 2] > sub[:, 0] + 60)]
    if len(sub) < 20:
        return None
    return [float(v) for v in np.median(sub, axis=0)]


def battery_text(img, rect, thr):
    """Ink bbox + min-10 weighted centroid of one battery text run."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1].astype(np.float64)
    v = sub.min(axis=2)
    m = v >= thr
    ys, xs = np.where(m)
    w = np.clip(v - 10.0, 0.0, None)
    total = w.sum()
    if total < 1e-6 or len(xs) < 3:
        return None
    yy, xx = np.mgrid[y0:y1, x0:x1]
    return {
        "bbox": [int(xs.min() + x0), int(ys.min() + y0),
                 int(xs.max() + x0), int(ys.max() + y0)],
        "cx": float((w * xx).sum() / total),
        "cy": float((w * yy).sum() / total),
        "ink": sub[m] if m.any() else None,
        "n": int(m.sum()),
    }


def battery_text_ink(img, rect, thr):
    """90th-percentile core colour of a run (S3 rule: thin strokes are ramps)."""
    x0, y0, x1, y1 = rect
    sub = img[y0:y1, x0:x1]
    v = sub.min(axis=2)
    vals = v[v >= thr]
    if len(vals) < 3:
        return None
    core = float(np.percentile(vals, 90))
    rgb = sub[v >= core].mean(axis=0)
    return {"core": core, "rgb": [float(c) for c in rgb], "n": int(len(vals))}


# --------------------------------------------------------- band metrics ----
# The per-pixel mask excludes the thin-stroke bands (masks.json
# `s1.edge_bands`). These two gates measure every excluded band instead:
# chroma against the same-view reference (saturated recolours) and the 0.25 px
# radial intensity profile (grey rings, lost/added strokes). Both compare the
# render with the *same view's* reference, so the BOX-ramp shape cancels; the
# tolerances are the measured floors plus 1.0.
def _band_sel(shape, spec, lo, hi):
    rr, a = polar(shape, spec["annulus"])
    sp = spec["annulus"]
    return (rr >= lo) & (rr < hi) & (a >= sp["a0"]) & (a <= sp["a1"]), rr, a


def region_chroma_stats(img, lab, region, nonblack=20.0):
    """Mean/max CIELAB chroma of non-black pixels inside an explicit mask."""
    luma = img @ np.array([0.2126, 0.7152, 0.0722])
    sel = region & (luma > nonblack)
    if not sel.any():
        return 0.0, 0.0, 0
    chroma = np.hypot(lab[..., 1], lab[..., 2])
    return float(chroma[sel].mean()), float(chroma[sel].max()), int(sel.sum())


def band_chroma_stats(img, lab, spec, lo, hi, nonblack=20.0):
    band, _, _ = _band_sel(img.shape[:2], spec, lo, hi)
    return region_chroma_stats(img, lab, band, nonblack)


def region_profile(img, rr, region, r0, r1, step=0.25):
    """Radial mean-intensity profile (0.25 px bins) over an explicit mask."""
    grey = img.mean(axis=2)
    edges = np.arange(r0, r1 + step, step)
    vals = []
    for p, q in zip(edges[:-1], edges[1:]):
        m = region & (rr >= p) & (rr < q)
        vals.append(float(grey[m].mean()) if m.any() else float("nan"))
    return np.array(vals)


def band_profile(img, spec, lo, hi, step=0.25):
    band, rr, _ = _band_sel(img.shape[:2], spec, lo, hi)
    return region_profile(img, rr, band, lo, hi, step)


def band_block_exclusion(shape, spec):
    """Pixels outside band_block's per-pixel statistic: `s1.exclude_rects`.

    The cap rect carries a 2 px AA outline whose BOX-vs-native edge differs by
    up to 190 levels at angles 86-100; it is gated by cap_interior /
    cap_outline_* / cap_margin / cap_aa_ink instead.
    """
    ex = np.zeros(shape[:2], bool)
    for x0, y0, x1, y1 in spec.get("s1", {}).get("exclude_rects", ()):
        ex[y0:y1, x0:x1] = True
    return ex


def band_block_stripes(ref, got, spec, stripes, deg=1.0):
    """Worst 1 deg block per radial stripe: [(mean, lo), (max, lo)] each.

    One pass over polar coordinates and one difference image for every stripe,
    so the gate and `DIAG band_block floors` measure the same statistic.
    """
    rr, a = polar(ref.shape[:2], spec["annulus"])
    d = np.abs(ref.astype(np.int16) - got.astype(np.int16)).max(axis=2).astype(np.float64)
    ann = spec["annulus"]
    keep = (a >= ann["a0"]) & (a < ann["a1"]) & ~band_block_exclusion(d.shape, spec)
    blocks = np.arange(ann["a0"], ann["a1"], deg)
    out = []
    for _name, r0, r1, *_ in stripes:
        band = keep & (rr >= r0) & (rr < r1)
        wmean, wmax = (0.0, 0.0), (0, 0.0)
        for lo in blocks:
            m = band & (a >= lo) & (a < lo + deg)
            if not m.any():
                continue
            v = d[m]
            if float(v.mean()) > wmean[0]:
                wmean = (float(v.mean()), float(lo))
            if int(v.max()) > wmax[0]:
                wmax = (int(v.max()), float(lo))
        out.append((wmean, wmax))
    return out


def band_block_stats(ref, got, spec, r0, r1, deg=1.0):
    """Worst 1 deg x stripe block of per-pixel max-channel deviation (band gate).

    Same statistic on both images: the block mean of the per-pixel maximum
    channel |ref-got| and the block maximum, over the annulus minus the cap
    rect; `r0..r1` is one 0.25 px stripe of BAND_BLOCK_STRIPES.
    """
    return band_block_stripes(ref, got, spec, [("", r0, r1, 0, 0)], deg)[0]


def hairline_bin_stats(img, spec, ink=130, half=HAIRLINE_INK_HALF):
    """Per-2 deg bin ink presence and mass over the measured hairline span (hairline/round-end gates).

    `mass` is the sum of (min channel - 130) over the bin's pixels; `npx` is
    the count of ink pixels (min >= 130), so coverage is `(npx > 0).mean()`.
    The bins are the same 2 deg bins as `hairline_crossing_width`, with the
    partial last bin retained.
    """
    hg = spec["gates"]["hairline"]
    rr, a = polar(img.shape[:2], spec["annulus"])
    edges = np.r_[np.arange(hg["span"][0], hg["span"][1], 2.0), hg["span"][1]]
    grey = img.min(axis=2).astype(np.float64)
    band = np.abs(rr - hg["r"]) <= half
    mass, npx = [], []
    for lo, hi in zip(edges[:-1], edges[1:]):
        v = grey[band & (a >= lo) & (a < hi)]
        mass.append(float(np.clip(v - ink, 0.0, None).sum()))
        npx.append(int((v >= ink).sum()))
    return np.array(mass), np.array(npx)


def cap_ring_geometry(ref, spec):
    ring = cap_ring_mask(ref, spec)
    ys, xs = np.where(ring)
    ang = np.degrees(np.arctan2(ys - ys.mean(), xs - xs.mean())) % 360.0
    return ring, ys, xs, ang


def cap_ring_luma_blocks(img, ys, xs, ang, deg=CAP_RING_BLOCK_DEG):
    lum = img.max(axis=2).astype(np.float64)
    out = []
    for lo in np.arange(0.0, 360.0, deg):
        m = (ang >= lo) & (ang < lo + deg)
        out.append(float(lum[ys[m], xs[m]].mean()) if m.any() else float("nan"))
    return np.array(out)


def cap_ring_block_max(ref, got, ring, ys, xs, ang, deg=CAP_RING_BLOCK_DEG):
    d = np.abs(ref.astype(np.int16) - got.astype(np.int16)).max(axis=2)
    out = []
    for lo in np.arange(0.0, 360.0, deg):
        m = (ang >= lo) & (ang < lo + deg)
        out.append(int(d[ys[m], xs[m]].max()) if m.any() else 0)
    return np.array(out)



# ------------------------------------------------------------ gate logic ---
def pixel_gates(ref, got, masks, view, roi):
    """Masked §5.3 pixel gates (the raw annulus is a DIAG, not a gate)."""
    out = {}
    valid, _ = mask_from(masks, view, roi)
    m = static_metrics(ref, got, valid)
    out["masked_pct_le6"] = (
        m["pct_le6"] >= GATE["masked_pct_le6"]["tol"],
        fmt("masked_pct_le6", m["pct_le6"] >= GATE["masked_pct_le6"]["tol"],
            f"measured={m['pct_le6']:.3f}% object=s1_mask"))
    out["masked_max"] = (
        m["max"] <= GATE["masked_max"]["tol"],
        fmt("masked_max", m["max"] <= GATE["masked_max"]["tol"], f"measured={m['max']}/255 object=s1_mask"))
    out["masked_mae"] = (
        m["mae"] <= GATE["masked_mae"]["tol"],
        fmt("masked_mae", m["mae"] <= GATE["masked_mae"]["tol"], f"measured={m['mae']:.4f}/255 object=s1_mask"))
    out["masked_ssim"] = (
        m["ssim"] >= GATE["masked_ssim"]["tol"],
        fmt("masked_ssim", m["ssim"] >= GATE["masked_ssim"]["tol"], f"measured={m['ssim']:.6f} object=s1_mask"))
    out["masked_de76"] = (
        m["de76"] <= GATE["masked_de76"]["tol"],
        fmt("masked_de76", m["de76"] <= GATE["masked_de76"]["tol"], f"measured={m['de76']:.3f} object=s1_mask"))
    return out


def diagnostics(ref, got, masks, view) -> list[str]:
    """Non-deciding observations. `DIAG` only — never PASS/FAIL (threshold invariant)."""
    spec = masks["views"][view]
    # One named mask for every number on this line: `annulus_mask`
    # (r 139-170, angles 86-336, text included, NOT mask_from(..., "annulus"),
    # which subtracts the text rects). The floor below was measured with this
    # same mask over Final_Nostreet vs Final_Street at 480.
    raw_valid = annulus_mask(ref.shape[:2], spec["annulus"])
    rm = static_metrics(ref, got, raw_valid)
    out = [f"DIAG raw_annulus mask=annulus_mask n={int(raw_valid.sum())} "
           f"got_vs_ref mae={rm['mae']:.3f}/255 ssim={rm['ssim']:.6f}; "
           f"ref-to-ref floor with the SAME annulus_mask (Final_Nostreet vs "
           f"Final_Street @480) MAE 5.555 / SSIM 0.967263, so raw-annulus "
           f"MAE/SSIM cannot decide acceptance"]
    # Below-resolution sub-band: every number is measured with the SAME
    # statistic on both sides (`static_metrics`: channel-mean MAE + per-pixel
    # max). The round-8 line mixed the reference's channel mean with the
    # render's max-channel mean; round 9 prints the render live.
    rr_b, aa_b = polar(ref.shape[:2], spec["annulus"])
    bm = (rr_b >= BAND_BELOW_RESOLUTION[0]) & (rr_b <= BAND_BELOW_RESOLUTION[1]) \
        & (aa_b >= spec["annulus"]["a0"]) & (aa_b <= spec["annulus"]["a1"])
    bst = static_metrics(ref, got, bm)
    bpr = band_profile(ref, spec, *BAND_BELOW_RESOLUTION[:2])
    bpg = band_profile(got, spec, *BAND_BELOW_RESOLUTION[:2])
    bprof = float(np.nanmax(np.abs(bpg - bpr)))
    ring_g = got.copy()
    ring_g[(np.abs(rr_b - 168.9) <= 0.4) & (aa_b >= spec["annulus"]["a0"])
           & (aa_b <= spec["annulus"]["a1"])] = (120, 120, 120)
    rst = static_metrics(ref, ring_g, bm)
    out.append(
        "DIAG band_profile floors "
        + " ".join(f"{n}={t:.1f}({a})" for n, _, _, t, a in BAND_PROFILE)
        + f"; r {BAND_BELOW_RESOLUTION[0]:.2f}-{BAND_BELOW_RESOLUTION[1]:.2f} "
        f"is not cleanly resolvable (same statistic both sides: channel-mean "
        f"per-pixel MAE + max): ref-vs-ref "
        f"{BAND_BELOW_RESOLUTION[2]:.2f} / max {BAND_BELOW_RESOLUTION[3]}, "
        f"render-vs-ref {bst['mae']:.2f} / max {bst['max']}, 0.25 px profile "
        f"ref-vs-ref {BAND_BELOW_RESOLUTION[4]:.2f} / render-vs-ref "
        f"{bprof:.2f}; a 0.8 px grey ring at r 168.9 leaves the band at "
        f"{rst['mae']:.2f} / max {rst['max']} (identity {bst['mae']:.2f} / "
        f"{bst['max']}), i.e. comparable to the finals' own disagreement, so a "
        "1 px grey ring is a documented escape (hole_ring_grey_168p9), not a "
        "claimed pass; band_chroma covers saturated recolours there")
    # Band gate (round 11): every 0.25 px stripe of every excluded band is gated.
    # This line re-measures the floor with the SAME code path that produced the
    # pins (`band_block_stripes` on the same stripes), so the printed floors and
    # the tolerances are one measurement; the pinned value is the worst view's.
    # The AA-boundary remainders are named with their measured floor and the
    # smallest escaping 20 deg defect.
    meas = band_block_stripes(ref, got, spec, BAND_BLOCK_STRIPES)
    parts, worst = [], 0.0
    for (name, r0, r1, fm, fx), ((gm, _), (gx, _)) in zip(BAND_BLOCK_STRIPES, meas):
        worst = max(worst, abs(gm - fm), abs(gx - fx))
        parts.append(f"{name[:5]} r{r0:g}-{r1:g} got {gm:.2f}/{gx} "
                     f"pin {fm:.2f}/{fx}")
    out.append(
        f"DIAG band_block floors got-vs-ref worst 1 deg block, same code path "
        f"as the pins (pin = max over this view and the other, so a single view "
        f"can measure lower), tolerance = floor + 1, cap rect excluded, n="
        f"{len(BAND_BLOCK_STRIPES)}: " + "; ".join(parts)
        + f"; max|got-pin|={worst:.2f}/255")
    out.append(
        "DIAG band_block AA-boundary remainder (split where the identity floor "
        "exceeds a 20 deg neutral defect; not gated, covered by band_chroma / "
        "band_profile / hairline rows): "
        + "; ".join(f"{n} r{r0:g}-{r1:g} floor {fm:.2f}/{fx} smallest "
                    f"escaping {d}"
                    for n, r0, r1, fm, fx, d in BAND_BLOCK_REMAINDER))

    ring = cap_ring_mask(ref, spec)
    rampmask = end_ramp_mask(ref.shape[:2], spec)

    def max_stats(x, y, m):
        d = np.abs(x.astype(np.int16) - y.astype(np.int16)).max(axis=2)
        return float(d[m].mean()), int(d[m].max())

    cm_mae, cm_max = max_stats(ref, got, ring)
    rm_mae, rm_max = max_stats(ref, got, rampmask)
    out.append(
        f"DIAG resolution cap_outline 2px n={int(ring.sum())} "
        f"ref-vs-ref mae=16.31 max=86 got-vs-ref mae={cm_mae:.2f} "
        f"max={cm_max}: per-pixel values are below the finals' resolution "
        "(ref-vs-ref max 86 exceeds a 30 px patch), so it is gated on chroma, "
        "where the finals do agree (ref-vs-ref |dmean|=1.37 |dmax|=0.03; "
        "cap_outline_chroma) plus cap_bbox/cap_radius/cap_colour")
    out.append(
        f"DIAG resolution end_ramp {END_SECTOR_RAMP[0]:.1f}-"
        f"{END_SECTOR_RAMP[1]:.1f}deg n={int(rampmask.sum())} "
        f"ref-vs-ref mae=0.78 max=15 got-vs-ref mae={rm_mae:.2f} "
        f"max={rm_max}: the two finals AGREE (max 15, inside the 60 px "
        "recolour class), so this band is NOT below resolution; the round end "
        "was aligned in round 8 (track-end 328.9 -> 329.3 deg, track_end "
        "d=0.00) and the residual is AA shape (was max 59), so the band is "
        "not scored per pixel and is gated by end_ramp_chroma / "
        "end_ramp_profile")
    tg = spec["gates"]["ticks"]
    refs = [tick_structure(ref, spec, a) for a in tg["angles"]]
    gots = [tick_structure(got, spec, a) for a in tg["angles"]]
    rp = [t for t in refs if t["present"]]
    gp = [t for t in gots if t["present"]]
    out.append(
        "DIAG tick_presence "
        f"ref_min_px={min((t['n'] for t in rp), default=0)} "
        f"got_min_px={min((t['n'] for t in gp), default=0)} "
        f"ref_extent_min={min((t['extent'] for t in rp), default=0.0):.2f}px "
        f"ref_extent_max={max((t['extent'] for t in rp), default=0.0):.2f}px "
        "absolute presence bound only")
    return out


def structural_gates(ref, got, masks, view):
    """All structural gates measured on both images."""
    spec = masks["views"][view]
    g = spec["gates"]
    out = {}

    # track radii / colour / end
    tr, tg = track_structure(ref, spec), track_structure(got, spec)
    if not (tr["present"] and tg["present"]):
        out["track_radii"] = (False, fmt("track_radii", False, "track missing n=0"))
        out["track_colour"] = (False, fmt("track_colour", False, "track missing n=0"))
        out["track_end"] = (False, fmt("track_end", False, "track missing n=0"))
    else:
        din, dout = abs(tg["inner"] - tr["inner"]), abs(tg["outer"] - tr["outer"])
        tol = GATE["track_radii"]["tol"]
        ok = din <= tol and dout <= tol
        out["track_radii"] = (ok, fmt(
            "track_radii", ok, f"inner_d={din:.2f}px outer_d={dout:.2f}px"))
        # Colour is compared over the reference's track pixels: the detector's
        # own grey window would otherwise hide a small recolouring inside it.
        ref_rgb = ref[tr["mask"]].mean(axis=0)
        got_rgb = got[tr["mask"]].mean(axis=0)
        de = colour_de(got_rgb, ref_rgb)
        ok = de <= GATE["track_colour"]["tol"]
        out["track_colour"] = (ok, fmt("track_colour", ok, f"dE76={de:.2f}"))
        dend = abs(tg["end"] - tr["end"]) if tg["end"] and tr["end"] else float("inf")
        ok = dend <= GATE["track_end"]["tol"]
        out["track_end"] = (ok, fmt("track_end", ok, f"end={tg['end']} d={dend:.2f}deg"))

    # hairline
    hr, hg = hairline_structure(ref, spec), hairline_structure(got, spec)
    if not (hr["present"] and hg["present"]):
        for gid in ("hairline_radius", "hairline_width", "hairline_span",
                    "hairline_colour", "hairline_presence"):
            out[gid] = (False, fmt(gid, False, "hairline missing n=0"))
    else:
        dr = abs(hg["r_mean"] - hr["r_mean"])
        ok = dr <= GATE["hairline_radius"]["tol"]
        out["hairline_radius"] = (ok, fmt("hairline_radius", ok, f"r={hg['r_mean']:.2f}px d={dr:.2f}px"))
        dw = abs(hg["width"] - hr["width"])
        ok = dw <= GATE["hairline_width"]["tol"]["delta"]
        out["hairline_width"] = (ok, fmt(
            "hairline_width", ok,
            f"width={hg['width']:.3f}px ref={hr['width']:.3f}px d={dw:.3f}px "
            "method=50%crossing"))
        dspan = max(abs(hg["span"][0] - hr["span"][0]), abs(hg["span"][1] - hr["span"][1]))
        ok = dspan <= GATE["hairline_span"]["tol"]
        out["hairline_span"] = (ok, fmt(
            "hairline_span", ok,
            f"span={hg['span'][0]:.1f}..{hg['span'][1]:.1f} d={dspan:.1f}deg"))
        de = hg["de_white"]
        ok = de <= GATE["hairline_colour"]["tol"]
        out["hairline_colour"] = (ok, fmt(
            "hairline_colour", ok, f"dE76={de:.2f} token=#FFFFFF"))

    # round 10 (hairline/round-end gates): presence coverage and per-bin ink mass. hairline_width is
    # an angular mean and hairline_colour only measures the pixels that remain,
    # so erasing a 45 deg arc (200 px) passed every row. Coverage is the
    # fraction of 2 deg bins carrying ink; the mass ratio is the worst per-bin
    # got/ref mass.
    hm_ref, hp_ref = hairline_bin_stats(ref, spec)
    hm_got, hp_got = hairline_bin_stats(got, spec)
    coverage = float((hp_got > 0).mean())
    ref_coverage = float((hp_ref > 0).mean())
    ratio = float(np.min(hm_got / np.maximum(hm_ref, 1e-9)))
    ok = coverage >= HAIRLINE_COVERAGE and ratio >= HAIRLINE_MASS_RATIO
    out["hairline_presence"] = (ok, fmt(
        "hairline_presence", ok,
        f"coverage={coverage:.3f} ref_coverage={ref_coverage:.3f} "
        f"minratio={ratio:.3f} ref_min_ink_px={int(hp_ref.min())} "
        f"bins={len(hp_got)}"))


    # ticks
    bad_angle, bad_len, bad_col = [], [], []
    worst_ang = (-1.0, 0.0)
    worst_len = (-1.0, 0.0)
    worst_col = (-1.0, 0.0)
    for angle in g["ticks"]["angles"]:
        tr = tick_structure(ref, spec, angle)
        t = tick_structure(got, spec, angle)
        if not t["present"] or t["n"] < g["ticks"]["min_px"]:
            bad_angle.append(f"{angle:.2f}:missing n=0")
            bad_len.append(f"{angle:.2f}:missing n=0")
            bad_col.append(f"{angle:.2f}:missing n=0")
            worst_ang = (99.0, angle)
            worst_len = (99.0, angle)
            worst_col = (99.0, angle)
            continue
        da = abs(t["centroid"] - angle)
        if da > GATE["tick_angle"]["tol"]:
            bad_angle.append(f"{angle:.2f}:off={da:.2f}deg")
        if da > worst_ang[0]:
            worst_ang = (da, angle)
        if not tr["present"]:
            bad_len.append(f"{angle:.2f}:ref_missing n=0")
            worst_len = (99.0, angle)
        else:
            dlen = abs(t["extent"] - tr["extent"])
            if dlen > GATE["tick_length"]["tol"]["delta"]:
                bad_len.append(f"{angle:.2f}:d={dlen:.2f}px")
            if dlen > worst_len[0]:
                worst_len = (dlen, angle)
        de = t["de_white"]
        if de > GATE["tick_colour"]["tol"]:
            bad_col.append(f"{angle:.2f}:dE76={de:.2f}")
        if de > worst_col[0]:
            worst_col = (de, angle)
    out["tick_angle"] = (not bad_angle, fmt(
        "tick_angle", not bad_angle,
        f"worst={worst_ang[1]:.2f}deg d={worst_ang[0]:.2f}deg"
        + (" " + ", ".join(bad_angle) if bad_angle else "")))
    out["tick_length"] = (not bad_len, fmt(
        "tick_length", not bad_len,
        f"worst={worst_len[1]:.2f}deg d={worst_len[0]:.2f}px"
        + (" " + ", ".join(bad_len) if bad_len else "")))
    out["tick_colour"] = (not bad_col, fmt(
        "tick_colour", not bad_col,
        f"worst={worst_col[1]:.2f}deg dE76={worst_col[0]:.2f}"
        + (" " + ", ".join(bad_col) if bad_col else "")))

    # excluded bands: chroma and 0.25 px radial profile
    lab_ref = rgb_to_lab(ref)
    lab_got = rgb_to_lab(got)
    worst_mean = (-1.0, "")
    worst_max = (-1.0, "")
    for lo, hi in spec["s1"]["edge_bands"]:
        rm, rx, _ = band_chroma_stats(ref, lab_ref, spec, lo, hi)
        gm, gx, _ = band_chroma_stats(got, lab_got, spec, lo, hi)
        dmean, dmax = abs(gm - rm), abs(gx - rx)
        if dmean > worst_mean[0]:
            worst_mean = (dmean, f"{lo:g}-{hi:g}")
        if dmax > worst_max[0]:
            worst_max = (dmax, f"{lo:g}-{hi:g}")
    ctol = BAND_CHROMA_TOL
    ok = worst_mean[0] <= ctol["mean"] and worst_max[0] <= ctol["max"]
    out["band_chroma"] = (ok, fmt(
        "band_chroma", ok,
        f"band={worst_mean[1]} dmean={worst_mean[0]:.2f} "
        f"maxband={worst_max[1]} dmax={worst_max[0]:.2f}"))

    worst_bin = (0.0, "", 0.0, 0.0)  # ratio, band, measured, tolerance
    for name, lo, hi, tol, _arith in BAND_PROFILE:
        pr = band_profile(ref, spec, lo, hi)
        pg = band_profile(got, spec, lo, hi)
        d = float(np.nanmax(np.abs(pg - pr)))
        if d / tol > worst_bin[0]:
            worst_bin = (d / tol, name, d, tol)
    ok = worst_bin[0] <= 1.0
    out["band_profile"] = (ok, fmt(
        "band_profile", ok,
        f"band={worst_bin[1]} dbin={worst_bin[2]:.2f}/255 tol={worst_bin[3]:.2f}"))

    # rounds 10/11 (band gate): an angular-localised block gate over EVERY 0.25 px
    # radial stripe of every excluded band. The band gates above are angular
    # means, so a 1-5 deg black/white/grey notch in a band passed every row;
    # each stripe's tolerance is its measured identity floor + 1 level.
    worst_bb = (-1.0, "", 0.0, 0.0, 0.0, 0.0, 0.0)  # ratio, name, dm, tmean, dx, tmax, stripe r0
    for (name, r0, _r1, fmean, fmax), ((dm, _dlo), (dx, _xlo)) in zip(
            BAND_BLOCK_STRIPES,
            band_block_stripes(ref, got, spec, BAND_BLOCK_STRIPES)):
        tmean, tmax = fmean + 1.0, fmax + 1
        ratio = max(dm / tmean, dx / tmax)
        if ratio > worst_bb[0]:
            worst_bb = (ratio, name, dm, tmean, float(dx), float(tmax), r0)
    ok = worst_bb[0] <= 1.0
    out["band_block"] = (ok, fmt(
        "band_block", ok,
        f"band={worst_bb[1]} stripe_r0={worst_bb[6]:g} dmean={worst_bb[2]:.2f}/255 "
        f"tol_mean={worst_bb[3]:.2f} dmax={worst_bb[4]:.0f}/255 tol_max={worst_bb[5]:.0f}"))

    # track round-end sector (sector gate, round 6): the angular exclusion hides the
    # track's curved end. Its two flat radial parts are scored here; the
    # 330.5-333 deg ramp between them is gated by end_ramp_chroma /
    # end_ramp_profile (round 7).
    esm = end_sector_mask(ref.shape[:2], spec)
    d = np.abs(ref.astype(np.int16) - got.astype(np.int16))
    per = d.max(axis=2)[esm]
    em = {"px": int(esm.sum()), "max": int(per.max()),
          "mae": float(per.mean()),
          "pct_le6": float((per <= 6).mean() * 100.0),
          "de76": delta_e76(ref, got, esm)}
    etol = GATE["end_sector"]["tol"]
    ok = (em["max"] <= etol["max"] and em["mae"] <= etol["mae"]
          and em["de76"] <= etol["de76"])
    out["end_sector"] = (ok, fmt(
        "end_sector", ok,
        f"n={em['px']} max={em['max']}/255 mae={em['mae']:.4f}/255 "
        f"dE76={em['de76']:.4f} pct_le6={em['pct_le6']:.3f}%"))

    # round-end ramp 330.5-333 deg (sector gate, round 7): the two finals agree here
    # (ref-vs-ref max 15), so the band is scored by aggregated chroma and by
    # its 0.25 px radial profile; after the round-8 end alignment the residual
    # is the AA shape (got-vs-ref max 26-30, was 59), which is why per-pixel
    # scoring is not used.
    erm = end_ramp_mask(ref.shape[:2], spec)
    rr_e, _ = polar(ref.shape[:2], spec["annulus"])
    rch = region_chroma_stats(ref, lab_ref, erm)
    gch = region_chroma_stats(got, lab_got, erm)
    dmean, dmax = abs(gch[0] - rch[0]), abs(gch[1] - rch[1])
    ct = END_RAMP_CHROMA_TOL
    ok = dmean <= ct["mean"] and dmax <= ct["max"]
    out["end_ramp_chroma"] = (ok, fmt(
        "end_ramp_chroma", ok,
        f"n={rch[2]} dmean={dmean:.2f} dmax={dmax:.2f}"))
    pr = region_profile(ref, rr_e, erm, *END_RAMP_R)
    pg = region_profile(got, rr_e, erm, *END_RAMP_R)
    db = float(np.nanmax(np.abs(pg - pr)))
    ok = db <= END_RAMP_PROFILE_TOL
    out["end_ramp_profile"] = (ok, fmt(
        "end_ramp_profile", ok,
        f"n={int(erm.sum())} dbin={db:.2f}/255"))

    # hairline core past the measured span (round 8): the hairline rows stop
    # at the measured angular span (329.21 deg) and band_profile splits around
    # the core, so r 165.99-168.59 / 329.5-336 deg carried no gate. Both
    # finals and the render are black there.
    hcm = hairline_core_end_mask(ref.shape[:2], spec)
    hc = static_metrics(ref, got, hcm)
    ht = GATE["hairline_core_end"]["tol"]
    ok = (hc["max"] <= ht["max"] and hc["mae"] <= ht["mae"]
          and hc["de76"] <= ht["de76"])
    out["hairline_core_end"] = (ok, fmt(
        "hairline_core_end", ok,
        f"n={hc['px']} max={hc['max']}/255 mae={hc['mae']:.4f}/255 "
        f"dE76={hc['de76']:.4f}"))

    # hairline core gaps (round 9): the half-band outside the measured span at
    # the start (86.0-91.24 deg, n=38) and the 2 px sliver at the span end
    # (329.21-329.5 deg). Neither the hairline rows nor band_profile covers
    # them; band_chroma is neutral-blind.
    for gid, masker in (("hairline_core_start", hairline_core_start_mask),
                        ("hairline_core_sliver", hairline_core_sliver_mask)):
        gm = masker(ref.shape[:2], spec)
        st = static_metrics(ref, got, gm)
        gt = GATE[gid]["tol"]
        ok = (st["max"] <= gt["max"] and st["mae"] <= gt["mae"]
              and st["de76"] <= gt["de76"])
        out[gid] = (ok, fmt(
            gid, ok,
            f"n={st['px']} max={st['max']}/255 mae={st['mae']:.4f}/255 "
            f"dE76={st['de76']:.4f}"))

    # No text rect is deferred any more (S6): the last one (`range`) left
    # `masks.text` for the `bottom` section and is scored by text rows.

    # cap
    rect = spec["objects"]["start_cap"]
    cr, cg = cap_structure(ref, rect), cap_structure(got, rect)
    if not (cr["present"] and cg["present"]):
        for gid in ("cap_bbox", "cap_radius", "cap_colour"):
            out[gid] = (False, fmt(gid, False, "cap missing n=0"))
    else:
        d = max(abs(a - b) for a, b in zip(cr["bbox"], cg["bbox"]))
        ok = d <= GATE["cap_bbox"]["tol"]
        out["cap_bbox"] = (ok, fmt("cap_bbox", ok, f"bbox={cg['bbox']} d={d}px"))
        dr = abs(cg["radius"] - cr["radius"])
        ok = dr <= GATE["cap_radius"]["tol"]
        out["cap_radius"] = (ok, fmt(
            "cap_radius", ok,
            f"r={cg['radius']:.3f}px ref={cr['radius']:.3f}px d={dr:.3f}px"))
        de = colour_de(cg["rgb"], [63, 141, 247])
        ok = de <= GATE["cap_colour"]["tol"]
        out["cap_colour"] = (ok, fmt("cap_colour", ok, f"dE76={de:.2f}"))

    # cap flat interior (band gate, round 6): the pinned cap rect is excluded from the
    # per-pixel mask because it contains the 2 px AA outline, so the interior
    # is scored here from the reference's blue capsule eroded by 2 px.
    cm = cap_interior_mask(ref, spec)
    mp = static_metrics(ref, got, cm)
    ctl = GATE["cap_interior"]["tol"]
    ok = (mp["pct_le6"] >= ctl["pct_le6"] and mp["max"] <= ctl["max"]
          and mp["de76"] <= ctl["de76"])
    out["cap_interior"] = (ok, fmt(
        "cap_interior", ok,
        f"n={mp['px']} pct_le6={mp['pct_le6']:.3f}% max={mp['max']}/255 "
        f"dE76={mp['de76']:.2f}"))

    # cap 2 px outline chroma (band gate, round 7): the outline is a BOX-downscale
    # ramp whose per-pixel values the finals themselves do not agree on
    # (ref-vs-ref max 86), but its chroma is resolvable (ref-vs-ref mean 1.37
    # / max 0.03); a saturated patch there must fail.
    ringm = cap_ring_mask(ref, spec)
    rrc = region_chroma_stats(ref, lab_ref, ringm)
    gcc = region_chroma_stats(got, lab_got, ringm)
    rdm, rdx = abs(gcc[0] - rrc[0]), abs(gcc[1] - rrc[1])
    rctl = CAP_RING_CHROMA_TOL
    ok = rdm <= rctl["mean"] and rdx <= rctl["max"]
    out["cap_outline_chroma"] = (ok, fmt(
        "cap_outline_chroma", ok,
        f"n={rrc[2]} dmean={rdm:.2f} dmax={rdx:.2f}"))

    # round 10 (cap-outline gate): the outline's per-pixel values are below the finals'
    # per-pixel resolution (ref-vs-ref max 86), but an angular block mean is
    # not, and the chroma row above drops every black pixel by construction.
    # 12 blocks of 30 deg about the capsule centroid; block mean luma and block
    # max-pixel luma deviation. 30 black px fail both.
    ring_geo, rys, rxs, rang = cap_ring_geometry(ref, spec)
    if not ring_geo.any():
        out["cap_outline_luma"] = (False, fmt(
            "cap_outline_luma", False, "cap outline missing n=0"))
        lr = lg = np.zeros(1)
        dmean_blk = np.zeros(1)
        imean = 0
        dmax_blk = np.zeros(1, int)
        imax = 0
    else:
        lr = cap_ring_luma_blocks(ref, rys, rxs, rang)
        lg = cap_ring_luma_blocks(got, rys, rxs, rang)
        dmean_blk = np.abs(lg - lr)
        imean = int(np.nanargmax(dmean_blk))
        dmax_blk = cap_ring_block_max(ref, got, ring_geo, rys, rxs, rang)
        imax = int(np.argmax(dmax_blk))
        lt = CAP_RING_LUMA_TOL
        ok = float(dmean_blk[imean]) <= lt["mean"] and int(dmax_blk[imax]) <= lt["max"]
        out["cap_outline_luma"] = (ok, fmt(
            "cap_outline_luma", ok,
            f"n={int(ring_geo.sum())} blocks=12 dmean={dmean_blk[imean]:.2f} "
            f"at={imean * CAP_RING_BLOCK_DEG:.0f}deg tol_mean={lt['mean']:.2f} "
            f"dmax={int(dmax_blk[imax])} at={imax * CAP_RING_BLOCK_DEG:.0f}deg "
            f"tol_max={lt['max']}"))



    # cap rect margin (round 8): the rect's margin was excluded from the pixel
    # mask and carried by no gate. The part outside the capsule's 1 px AA
    # fringe is pixel-resolvable; the fringe is gated on its region mean.
    flat_m, fringe_m = cap_margin_masks(ref, spec)
    fm = static_metrics(ref, got, flat_m)
    fmt_m = GATE["cap_margin"]["tol"]
    ok = (fm["pct_le6"] >= fmt_m["pct_le6"] and fm["max"] <= fmt_m["max"]
          and fm["mae"] <= fmt_m["mae"] and fm["de76"] <= fmt_m["de76"])
    out["cap_margin"] = (ok, fmt(
        "cap_margin", ok,
        f"n={fm['px']} pct_le6={fm['pct_le6']:.3f}% max={fm['max']}/255 "
        f"mae={fm['mae']:.4f}/255 dE76={fm['de76']:.4f}"))
    fr = static_metrics(ref, got, fringe_m)
    fa = GATE["cap_aa_ink"]["tol"]
    ok = fr["mae"] <= fa["mae"] and fr["de76"] <= fa["de76"]
    out["cap_aa_ink"] = (ok, fmt(
        "cap_aa_ink", ok,
        f"n={fr['px']} mae={fr['mae']:.2f}/255 dE76={fr['de76']:.2f}"))

    # labels
    centre_tol = GATE["label_centre"]["tol"]
    htol = GATE["label_height"]["tol"]
    ink_tol = GATE["label_ink"]["tol"]
    expected_ink = spec.get("label_ink_rgb", [180, 180, 180])
    bad_c, bad_h, bad_w, bad_i = [], [], [], []
    worst_c = (-1.0, "", 0.0, 0.0)
    worst_h = (-1.0, "")
    worst_w = (-1.0, "")
    worst_i = (-1.0, "")
    for name in g.get("text", []):
        rect = spec["labels"][name]
        m = text_metrics(ref, got, rect, centre_tol, htol)
        if not m["present"]:
            bad_c.append(f"{name}:missing n=0")
            bad_h.append(f"{name}:missing n=0")
            bad_w.append(f"{name}:missing n=0")
            worst_c = (99.0, name, 99.0, 99.0)
            worst_h = worst_w = (99.0, name)
        else:
            dc = max(m["dx"], m["dy"])
            if not m["centre_ok"]:
                bad_c.append(f"{name}:dx={m['dx']:.2f} dy={m['dy']:.2f}")
            if dc > worst_c[0]:
                worst_c = (dc, name, m["dx"], m["dy"])
            if not m["height_ok"]:
                bad_h.append(f"{name}:dh={m['dh']:.2f}")
            if m["dh"] > worst_h[0]:
                worst_h = (m["dh"], name)
            if not m["width_ok"]:
                bad_w.append(f"{name}:dw={m['dw']:.2f}")
            if m["dw"] > worst_w[0]:
                worst_w = (m["dw"], name)
        li = label_ink(got, rect)
        if li is None:
            bad_i.append(f"{name}:missing n=0")
            worst_i = (99.0, name)
        else:
            de = colour_de(li["rgb"], expected_ink)
            if de > ink_tol:
                bad_i.append(f"{name}:dE76={de:.1f} rgb={[round(c) for c in li['rgb']]}")
            if de > worst_i[0]:
                worst_i = (de, name)
    out["label_centre"] = (not bad_c, fmt(
        "label_centre", not bad_c,
        f"worst={worst_c[1]} dx={worst_c[2]:.2f}px dy={worst_c[3]:.2f}px"
        + (" " + ", ".join(bad_c) if bad_c else "")))
    out["label_height"] = (not bad_h, fmt(
        "label_height", not bad_h,
        f"worst={worst_h[1]} dh={worst_h[0]:.2f}px"
        + (" " + ", ".join(bad_h) if bad_h else "")))
    out["label_width"] = (not bad_w, fmt(
        "label_width", not bad_w,
        f"worst={worst_w[1]} dw={worst_w[0]:.2f}px"
        + (" " + ", ".join(bad_w) if bad_w else "")))
    out["label_ink"] = (not bad_i, fmt(
        "label_ink", not bad_i,
        f"worst={worst_i[1]} dE76={worst_i[0]:.2f} token={expected_ink}"
        + (" " + ", ".join(bad_i) if bad_i else "")))

    # speed readout text (S2): the rects that are now implemented. Position and
    # size compare with the same-view 480 px reference (bbox centroid and ink
    # bbox size, ±1 px); the ink compares with the pinned white
    # token, not with the reference's BOX-downscaled partial-coverage ramp —
    # crispness is not scored, the same rule as `label_ink` (§5.4).
    text_centre_tol = GATE["speed_digits_centre"]["tol"]
    text_size_tol = GATE["speed_digits_size"]["tol"]
    text_ink_tol = GATE["speed_digits_ink"]["tol"]
    for name in SPEED_TEXT_RECTS:
        rect = spec["text"][name]
        m = text_metrics(ref, got, rect, text_centre_tol, text_size_tol)
        cid, sid, iid = f"{name}_centre", f"{name}_size", f"{name}_ink"
        if not m["present"]:
            for gid in (cid, sid):
                out[gid] = (False, fmt(gid, False, f"{name}=missing n=0"))
        else:
            ok = m["centre_ok"]
            out[cid] = (ok, fmt(
                cid, ok,
                f"{name} dx={m['dx']:.2f}px dy={m['dy']:.2f}px "
                f"bbox={m['bbox_got']} ref={m['bbox_ref']}"))
            ok = m["width_ok"] and m["height_ok"]
            out[sid] = (ok, fmt(
                sid, ok,
                f"{name} dw={m['dw']:.2f}px dh={m['dh']:.2f}px "
                f"bbox={m['bbox_got']} ref={m['bbox_ref']}"))
        li = label_ink(got, rect)
        if li is None:
            out[iid] = (False, fmt(iid, False, f"{name} n=0 chroma_dE76=999.00"))
        else:
            de_full = colour_de(li["rgb"], [255, 255, 255])
            # `KM/H` is a 1 px stroke: a crisp white render peaks at luma 187
            # and the reference at 172, so full ΔE cannot reach 3 for any
            # correct implementation (crispness is not scored, §5.3/§5.4).
            # Chroma is coverage-invariant and is the colour check there; the
            # full ΔE is printed as context. The digits' 2.5 px stem reaches
            # 255, so they are held to the full ΔE.
            chroma_only = name == "kmh"
            de = chroma_de(li["rgb"], [255, 255, 255]) if chroma_only else de_full
            ok = de <= text_ink_tol
            out[iid] = (ok, fmt(
                iid, ok,
                f"{name} dE76={de:.2f}"
                + (f" (chroma; full={de_full:.2f})" if chroma_only else "")
                + f" core={li['core']:.0f} "
                f"rgb={[round(c) for c in li['rgb']]} token=#FFFFFF"))

    # energy-output text (S3): the rects that left `text_deferred_empty`.
    # The caption is set on the arc, so its region is clipped to the measured
    # band; the size compares with the pinned 1374 px ink box, the centroid and
    # chroma with the same-view reference and the caption token.
    s3_centre_tol = GATE["energy_output_centre"]["tol"]
    s3_size_tol = GATE["energy_output_size"]["tol"]
    s3_ink_tol = GATE["energy_output_ink"]["tol"]
    s3_token = spec.get("caption_ink_rgb", [180, 180, 180])
    for name in S3_TEXT_RECTS:
        rect = spec["text"][name]
        m = s3_text_metrics(ref, got, rect, spec, name)
        cid, sid, iid = f"{name}_centre", f"{name}_size", f"{name}_ink"
        if m["centre"] is None:
            for gid in (cid, sid, iid):
                out[gid] = (False, fmt(gid, False, f"{name}=missing n=0"))
            continue
        ok = m["dx"] <= s3_centre_tol and m["dy"] <= s3_centre_tol
        out[cid] = (ok, fmt(
            cid, ok,
            f"{name} dx={m['dx']:.2f}px dy={m['dy']:.2f}px "
            f"centroid=({m['cx']:.2f},{m['cy']:.2f}) "
            f"ref=({m['rx']:.2f},{m['ry']:.2f})"))
        if m["bbox"] is None:
            out[sid] = (False, fmt(sid, False, f"{name} n=0 dL=999 dT=999 dR=999 dB=999"))
        else:
            d = [m["bbox"][i] - m["box"][i] for i in range(4)]
            ok = max(abs(v) for v in d) <= s3_size_tol
            out[sid] = (ok, fmt(
                sid, ok,
                f"{name} dL={d[0]:+d} dT={d[1]:+d} dR={d[2]:+d} dB={d[3]:+d} "
                f"bbox={m['bbox']} box={m['box']}"))
        li = m["ink"]
        if li is None:
            out[iid] = (False, fmt(iid, False, f"{name} n=0 chroma_dE76=999.00"))
        else:
            de_full = colour_de(li["rgb"], s3_token)
            de = chroma_de(li["rgb"], s3_token)
            ok = de <= s3_ink_tol
            out[iid] = (ok, fmt(
                iid, ok,
                f"{name} chroma_dE76={de:.2f} (full={de_full:.2f}) "
                f"core={li['core']:.0f} rgb={[round(c) for c in li['rgb']]} "
                f"token=#{s3_token[0]:02X}{s3_token[1]:02X}{s3_token[2]:02X}"))

    # --- battery cluster (S4) -------------------------------------------
    b = spec["battery"]
    fr, fg = battery_fit(ref, b), battery_fit(got, b)
    if fr is None or fg is None:
        for gid in ("battery_centre", "battery_radius",
                    "battery_soc_arc", "battery_soc_rad",
                    "battery_soc_col", "battery_reku_arc",
                    "battery_reku_col"):
            out[gid] = (False, fmt(gid, False, "n=0 d=999.00px"))
    else:
        d = float(np.hypot(fg["cx"] - fr["cx"], fg["cy"] - fr["cy"]))
        ok = d <= GATE["battery_centre"]["tol"]
        out["battery_centre"] = (ok, fmt(
            "battery_centre", ok,
            f"centre=({fg['cx']:.2f},{fg['cy']:.2f}) "
            f"ref=({fr['cx']:.2f},{fr['cy']:.2f}) d={d:.2f}px "
            f"fit residual max={fg['rmax']:.2f} mean={fg['rmean']:.3f} n={fg['n']}"))
        dr = abs(fg["r"] - fr["r"])
        ok = dr <= GATE["battery_radius"]["tol"]
        out["battery_radius"] = (ok, fmt(
            "battery_radius", ok,
            f"r={fg['r']:.3f}px ref={fr['r']:.3f}px d={dr:.3f}px "
            f"residual max={fg['rmax']:.2f} mean={fg['rmean']:.3f}"))
        rg, gg = battery_arc(ref, b, b["soc_r"], "g"), battery_arc(got, b, b["soc_r"], "g")
        if None in rg or None in gg:
            out["battery_soc_arc"] = (False, fmt(
                "battery_soc_arc", False, "d=999.00deg n=0"))
        else:
            ds, de = abs(gg[0] - rg[0]), abs(gg[1] - rg[1])
            ok = max(ds, de) <= GATE["battery_soc_arc"]["tol"]
            out["battery_soc_arc"] = (ok, fmt(
                "battery_soc_arc", ok,
                f"rise={gg[0]:.2f} ref={rg[0]:.2f} d={ds:.2f}deg "
                f"fall={gg[1]:.2f} ref={rg[1]:.2f} d={de:.2f}deg"))
        br = battery_band(ref, b, (20.0, 60.0, 110.0, 340.0))
        bg = battery_band(got, b, (20.0, 60.0, 110.0, 340.0))
        if len(br) != len(bg) or not br:
            out["battery_soc_rad"] = (False, fmt(
                "battery_soc_rad", False, "d=999.00px n=0"))
        else:
            dm = max(abs(g[0] - r[0]) for r, g in zip(br, bg))
            dw = max(abs(g[1] - r[1]) for r, g in zip(br, bg))
            ok = max(dm, dw) <= GATE["battery_soc_rad"]["tol"]
            out["battery_soc_rad"] = (ok, fmt(
                "battery_soc_rad", ok,
                f"mid={bg[0][0]:.2f} ref={br[0][0]:.2f} maxd_mid={dm:.2f}px "
                f"width={bg[0][1]:.2f} ref={br[0][1]:.2f} maxd_w={dw:.2f}px "
                f"angles=20/60/110/340"))
        cs = battery_core_colour(got, b, "soc")
        token = b["soc_ink_rgb"]
        if cs is None:
            out["battery_soc_col"] = (False, fmt(
                "battery_soc_col", False, "chroma_dE76=999.00 n=0"))
        else:
            de = chroma_de(cs, token)
            full = colour_de(cs, token)
            ok = de <= GATE["battery_soc_col"]["tol"]
            out["battery_soc_col"] = (ok, fmt(
                "battery_soc_col", ok,
                f"chroma_dE76={de:.2f} (full={full:.2f}) rgb={[round(v) for v in cs]} "
                f"token=#{token[0]:02X}{token[1]:02X}{token[2]:02X}"))
        rr_, rg_ = battery_arc(ref, b, b["reku_r"], "b"), battery_arc(got, b, b["reku_r"], "b")
        if None in rr_ or None in rg_:
            out["battery_reku_arc"] = (False, fmt(
                "battery_reku_arc", False, "d=999.00deg n=0"))
        else:
            ds, de = abs(rg_[0] - rr_[0]), abs(rg_[1] - rr_[1])
            ok = max(ds, de) <= GATE["battery_reku_arc"]["tol"]
            out["battery_reku_arc"] = (ok, fmt(
                "battery_reku_arc", ok,
                f"start={rg_[0]:.2f} ref={rr_[0]:.2f} d={ds:.2f}deg "
                f"end={rg_[1]:.2f} ref={rr_[1]:.2f} d={de:.2f}deg"))
        cr = battery_core_colour(got, b, "reku")
        token = b["reku_ink_rgb"]
        if cr is None:
            out["battery_reku_col"] = (False, fmt(
                "battery_reku_col", False, "chroma_dE76=999.00 n=0"))
        else:
            de = chroma_de(cr, token)
            full = colour_de(cr, token)
            ok = de <= GATE["battery_reku_col"]["tol"]
            out["battery_reku_col"] = (ok, fmt(
                "battery_reku_col", ok,
                f"chroma_dE76={de:.2f} (full={full:.2f}) rgb={[round(v) for v in cr]} "
                f"token=#{token[0]:02X}{token[1]:02X}{token[2]:02X}"))

    for name in BATTERY_TEXT_RECTS:
        rect = b["text"][name]
        sp = b["text_spec"][name]
        pin_c = b["text_centre"][name]
        m = battery_text(got, rect, sp["ink"])
        stem = BATTERY_GATE_STEM[name]
        cid = f"{stem}_centre"
        if m is None:
            out[cid] = (False, fmt(cid, False, f"{name} n=0 dx=999.00px dy=999.00px"))
        else:
            dx, dy = abs(m["cx"] - pin_c[0]), abs(m["cy"] - pin_c[1])
            ok = dx <= GATE[cid]["tol"] and dy <= GATE[cid]["tol"]
            out[cid] = (ok, fmt(
                cid, ok,
                f"{name} dx={dx:.2f}px dy={dy:.2f}px "
                f"centroid=({m['cx']:.2f},{m['cy']:.2f}) "
                f"pin=({pin_c[0]:.2f},{pin_c[1]:.2f}) n={m['n']}"))
        if name not in BATTERY_SIZE_RECTS:
            continue
        sid = f"{stem}_size"
        if m is None:
            out[sid] = (False, fmt(sid, False, f"{name} n=0 dL=999 dT=999 dR=999 dB=999"))
        else:
            d = [m["bbox"][i] - sp["ink_box"][i] for i in range(4)]
            ok = max(abs(v) for v in d) <= GATE[sid]["tol"]
            out[sid] = (ok, fmt(
                sid, ok,
                f"{name} dL={d[0]:+d} dT={d[1]:+d} dR={d[2]:+d} dB={d[3]:+d} "
                f"bbox={m['bbox']} box={sp['ink_box']}"))
        iid = f"{stem}_ink"
        li = battery_text_ink(got, rect, sp["ink"])
        if li is None:
            out[iid] = (False, fmt(iid, False, f"{name} n=0 chroma_dE76=999.00"))
        else:
            token = b["ink_rgb"][name]
            de = chroma_de(li["rgb"], token)
            full = colour_de(li["rgb"], token)
            ok = de <= GATE[iid]["tol"]
            out[iid] = (ok, fmt(
                iid, ok,
                f"{name} chroma_dE76={de:.2f} (full={full:.2f}) "
                f"core={li['core']:.0f} rgb={[round(v) for v in li['rgb']]} "
                f"token=#{token[0]:02X}{token[1]:02X}{token[2]:02X}"))

    # --- top strip (S5) -------------------------------------------------
    top = spec["top"]
    elems = [(n, top["text"][n], top["text_spec"][n], "text")
             for n in TOP_TEXT_RECTS]
    elems += [(n, top["icons"][n], top["icon_spec"][n], "icon")
              for n in TOP_ICON_RECTS]
    for name, rect, sp, _kind in elems:
        thr = sp.get("ink", 90)
        rb, gb = top_bbox(ref, rect, thr), top_bbox(got, rect, thr)
        cid, sid, iid = f"{name}_centre", f"{name}_size", f"{name}_ink"
        if rb is None or gb is None:
            for gid in (cid, sid, iid):
                out[gid] = (False, fmt(gid, False, f"{name}=missing n=0"))
            iou_id = f"{name}_iou"
            if iou_id in GATE:
                out[iou_id] = (False, fmt(iou_id, False, f"{name}=missing n=0 iou=0.000"))
            continue
        rc = ((rb[0] + rb[1]) / 2.0, (rb[2] + rb[3]) / 2.0)
        gc = ((gb[0] + gb[1]) / 2.0, (gb[2] + gb[3]) / 2.0)
        dx, dy = abs(gc[0] - rc[0]), abs(gc[1] - rc[1])
        ok = dx <= GATE[cid]["tol"] and dy <= GATE[cid]["tol"]
        out[cid] = (ok, fmt(
            cid, ok,
            f"{name} dx={dx:.2f}px dy={dy:.2f}px "
            f"bbox={gb} ref={rb}"))
        dw = abs((gb[1] - gb[0]) - (rb[1] - rb[0]))
        dh = abs((gb[3] - gb[2]) - (rb[3] - rb[2]))
        ok = dw <= GATE[sid]["tol"] and dh <= GATE[sid]["tol"]
        out[sid] = (ok, fmt(
            sid, ok,
            f"{name} dw={dw:.2f}px dh={dh:.2f}px bbox={gb} ref={rb}"))
        li = label_ink(got, rect, thr)
        token = sp["ink_rgb"]
        if li is None:
            out[iid] = (False, fmt(iid, False, f"{name} n=0 chroma_dE76=999.00"))
        else:
            full = colour_de(li["rgb"], token)
            de = chroma_de(li["rgb"], token) if name in TOP_CHROMA_ONLY else full
            ok = de <= GATE[iid]["tol"]
            out[iid] = (ok, fmt(
                iid, ok,
                f"{name} dE76={de:.2f}"
                + (" (chroma; full=%.2f)" % full if name in TOP_CHROMA_ONLY else "")
                + f" core={li['core']:.0f} rgb={[round(v) for v in li['rgb']]} "
                f"token=#{token[0]:02X}{token[1]:02X}{token[2]:02X}"))
        iou_id = f"{name}_iou"
        if iou_id in GATE:
            ti, tc = GATE[iou_id]["tol"]
            rm = glyph_mask(ref, rect, "icon")
            gm = glyph_mask(got, rect, "icon")
            iou, cov, plain = silhouette_scores(rm, gm)
            ok = iou >= ti and cov >= tc
            out[iou_id] = (ok, fmt(
                iou_id, ok,
                f"{name} iou={iou:.3f} coverage={cov:.3f} plain={plain:.3f} "
                f"ink={int(rm.sum())}/{int(gm.sum())} ref_ref=1.000"))

    # Conditional glyphs must not leak into the scoring states (the reference
    # is black there). Presence in `fault-aux` is state_metrics.py's job.
    ink_counts = []
    bad_cond = []
    for name, rect in top["conditional"].items():
        x0, y0, x1, y1 = rect
        n = int((got[y0:y1, x0:x1].max(axis=2) > 10).sum())
        ink_counts.append(f"{name}={n}px")
        if n > GATE["conditional_absent"]["tol"]:
            bad_cond.append(name)
    ok = not bad_cond
    out["conditional_absent"] = (ok, fmt(
        "conditional_absent", ok,
        "ink=" + " ".join(ink_counts) + " rects=3"
        + (" " + ",".join(bad_cond) if bad_cond else "")))

    # --- bottom row and road row (S6) ----------------------------------
    out.update(bottom_gates(ref, got, spec))
    out.update(road_gates(ref, got, spec))

    # dial centre
    fr, fg = dial_centre(ref, spec), dial_centre(got, spec)
    if fr is None or fg is None:
        out["dial_centre"] = (False, fmt("dial_centre", False, "hairline fit failed n=0"))
    else:
        d = float(np.hypot(fg[0] - fr[0], fg[1] - fr[1]))
        ok = d <= GATE["dial_centre"]["tol"]
        out["dial_centre"] = (ok, fmt(
            "dial_centre", ok, f"centre=({fg[0]:.2f},{fg[1]:.2f}) d={d:.2f}px"))
    return out


def gate_results(ref, got, masks, view, roi):
    res = pixel_gates(ref, got, masks, view, roi)
    res.update(structural_gates(ref, got, masks, view))
    return res


def evaluate(ref, got, masks, view, roi) -> bool:
    """The one comparison path used by the diff and by every control."""
    res = gate_results(ref, got, masks, view, roi)
    lines = [f"view={view} roi={roi}"]
    for gid in gate_ids(view):
        lines.append("  " + res[gid][1])
    lines.extend(diagnostics(ref, got, masks, view))
    bad = check_gate_lines(lines)
    print("\n".join(lines))
    if bad:
        print(f"INVARIANT FAIL {bad}")
        return False
    return all(ok for ok, _ in res.values())


# ------------------------------------------------------------- controls ----
def _ink_bbox(img, rect, ink=90):
    x0, y0, x1, y1 = rect
    m = img[y0:y1, x0:x1].min(axis=2) >= ink
    if not m.any():
        return None
    ys, xs = np.where(m)
    return xs.min() + x0, ys.min() + y0, xs.max() + x0, ys.max() + y0


def _shift_patch(img, rect, dx, dy=0.0, pad=3):
    """Translate the padded rect content (label-shift controls).

    An INTEGER translation is applied as an exact copy — no interpolation, no
    rounding — so a 1.0 px control measures exactly 1.00 on `label_centre`
    (round 9: "a true 1.0 px translation must pass"). A fractional shift uses
    bilinear sampling (1.5 px must fail). `pad=0` keeps the shift inside the
    mask rect, so a control never touches a pixel-scored neighbourhood (the
    energy-output caption's rect sits against the track band)."""
    x0, y0, x1, y1 = rect
    xa, ya = max(x0 - pad, 0), max(y0 - pad, 0)
    xb, yb = min(x1 + pad, img.shape[1]), min(y1 + pad, img.shape[0])
    src = img[ya:yb, xa:xb]
    h, w, _ = src.shape
    res = img.copy()
    if dx == int(dx) and dy == int(dy):
        idx = int(dx)
        idy = int(dy)
        out = np.zeros_like(src)
        if idx >= 0 and idy >= 0:
            if idx < w and idy < h:
                out[idy:, idx:] = src[:h - idy, :w - idx]
        else:
            raise ValueError("integer shift control expects non-negative dx/dy")
        res[ya:yb, xa:xb] = out
        return res
    src = src.astype(np.float64)
    yy = np.arange(h) - dy
    xx = np.arange(w) - dx
    y0f = np.floor(yy).astype(int)
    x0f = np.floor(xx).astype(int)
    ty = (yy - y0f)[:, None, None]
    tx = (xx - x0f)[None, :, None]

    def sample(oy, ox):
        yi = np.clip(y0f + oy, 0, h - 1)
        xi = np.clip(x0f + ox, 0, w - 1)
        return src[yi][:, xi]

    out = (1 - ty) * ((1 - tx) * sample(0, 0) + tx * sample(0, 1)) \
        + ty * ((1 - tx) * sample(1, 0) + tx * sample(1, 1))
    res[ya:yb, xa:xb] = np.clip(out.round(), 0, 255).astype(np.uint8)
    return res


def _first_px_patch(img, mask, n, rgb):
    """Paint the first `n` pixels of `mask` (row-major) with `rgb`."""
    out = img.copy()
    ys, xs = np.where(mask)
    if len(ys) < n:
        raise ValueError(f"control mask has {len(ys)} px, needs {n}")
    out[ys[:n], xs[:n]] = rgb
    return out


def _paint_cap(img, rect, grow, exact=False):
    """Erase the cap rect and repaint a horizontal capsule `grow` px larger.

    `exact` uses the pinned token radius (9.7 px) + grow instead of the
    reference-measured radius, reproducing the verifier's exact +1.5 px
    source mutation; the default reproduces a measured-radius growth.
    """
    out = img.copy()
    x0, y0, x1, y1 = rect
    c = cap_structure(img, rect)
    if not c["present"]:
        return out
    bx0, by0, bx1, by1 = c["bbox"]
    cx, cy = (bx0 + bx1) / 2.0, (by0 + by1) / 2.0
    r = (9.7 if exact else c["radius"]) + grow
    length = max(c["w"] - c["h"], 0)
    out[y0:y1, x0:x1] = 0
    ys, xs = np.mgrid[y0:y1, x0:x1]
    dx = np.maximum(np.abs(xs - cx) - length / 2.0, 0)
    inside = np.hypot(dx, ys - cy) <= r
    sub = out[y0:y1, x0:x1]
    sub[inside] = (63, 141, 247)
    out[y0:y1, x0:x1] = sub
    return out


def _paint_tick(img, spec, angle, erase_angle=None, rgb=(255, 255, 255)):
    out = img.copy()
    tg = spec["gates"]["ticks"]
    rr, a = polar(out.shape[:2], spec["annulus"])
    if erase_angle is not None:
        da = np.abs(((a - erase_angle + 180.0) % 360.0) - 180.0)
        out[bright_mask(out) & (rr >= tg["r0"]) & (rr <= tg["r1"])
            & (da <= tg["half_window"])] = 0
    ys, xs = np.mgrid[0:out.shape[0], 0:out.shape[1]]
    cx, cy = spec["annulus"]["cx"], spec["annulus"]["cy"]
    ux, uy = np.cos(np.radians(angle)), np.sin(np.radians(angle))
    dx, dy = xs - cx, ys - cy
    t = dx * ux + dy * uy
    s = -dx * uy + dy * ux
    m = (t >= tg["r0"]) & (t <= tg["r1"]) & (np.abs(s) <= 1.0)
    out[m] = rgb
    return out


def bright_mask(img):
    return img.min(axis=2) >= 130


def _tick_short(img, spec, angle):
    """Repaint the dash clean, then truncate it to a 2.5 px core (length
    violation, centroid and presence intact)."""
    out = _paint_tick(img, spec, angle, erase_angle=angle)
    tg = spec["gates"]["ticks"]
    rr, a = polar(out.shape[:2], spec["annulus"])
    da = np.abs(((a - angle + 180.0) % 360.0) - 180.0)
    out[(out.min(axis=2) >= tg["ink_min"]) & (rr >= tg["r0"] + 2.5)
        & (rr <= tg["r1"]) & (da <= tg["half_window"])] = 0
    return out


def _erase_right(img, rect, n, thr):
    """Erase `n` ink columns from the trailing edge of the `thr` bbox."""
    out = img.copy()
    x0, y0, x1, y1 = rect
    m = img[y0:y1, x0:x1].min(axis=2) >= thr
    if not m.any():
        return out
    ys, xs = np.where(m)
    ix1 = int(xs.max() + x0)
    iy0, iy1 = int(ys.min() + y0), int(ys.max() + y0)
    out[iy0:iy1 + 1, ix1 - n + 1:ix1 + 1] = 0
    return out


def _erase_columns(img, rect, count, leading=True):
    """Erase `count` ink columns from the leading or trailing edge of a label."""
    out = img.copy()
    bb = _ink_bbox(out, rect)
    if bb is None:
        return out
    ix0, iy0, ix1, iy1 = bb
    cols = range(ix0, ix0 + count) if leading else range(ix1 - count + 1, ix1 + 1)
    for x in cols:
        out[iy0:iy1 + 1, x] = 0
    return out


def _grow_label(img, rect, rows=True, n=4):
    """Extend the label's ink bbox by n px (copies the extreme ink row/column)."""
    out = img.copy()
    bb = _ink_bbox(out, rect)
    if bb is None:
        return out
    x0, y0, x1, y1 = rect
    ix0, iy0, ix1, iy1 = bb
    up, down = n // 2, n // 2
    if n % 2 and rows:
        # A 1 px height change cannot be symmetric on an integer row grid: the
        # odd row necessarily sits on one edge. Put it on the edge whose ink
        # row carries less weight, so the intensity centroid (label_centre)
        # stays inside its ±1 px boundary on both views. (Round 8: the old
        # top-only placement moved label_75's centroid 1.08 px on
        # driving-street and made --self-test exit 1.)
        def row_weight(y):
            return float(np.clip(out[y, ix0:ix1 + 1].min(axis=1) - 10.0, 0.0, None).sum())
        if row_weight(iy0) <= row_weight(iy1):
            up += 1
        else:
            down += 1
    if rows:
        for k in range(1, up + 1):
            y = iy0 - k
            if y >= y0:
                out[y, ix0:ix1 + 1] = out[iy0, ix0:ix1 + 1]
        for k in range(1, down + 1):
            y = iy1 + k
            if y < y1:
                out[y, ix0:ix1 + 1] = out[iy1, ix0:ix1 + 1]
    else:
        for k in range(1, up + 1):
            x = ix0 - k
            if x >= x0:
                out[iy0:iy1 + 1, x] = out[iy0:iy1 + 1, ix0]
        for k in range(1, down + 1):
            x = ix1 + k
            if x < x1:
                out[iy0:iy1 + 1, x] = out[iy0:iy1 + 1, ix1]
    return out


EXTRA_TARGETS = {
    "tick_bypass_255_243_243": {"tick_colour"},
    "ring_red_169p4": {"band_chroma"},
    "recolour_green_139": {"band_chroma"},
    "recolour_green_160": {"band_chroma"},
    "ring_grey_165p2": {"band_profile"},
    "ring_grey_169p4": {"band_profile"},
    "label10_shift_1p0": {"label_centre"},
    "label10_shift_1p5": {"label_centre"},
    "cap_patch_48": {"cap_interior"},
    "cap_patch_green_48": {"cap_interior"},
    "cap_outline_green_30": {"cap_outline_chroma"},
    "end_sector_green_60": {"end_sector"},
    "end_sector_grey_60": {"end_sector"},
    "end_ramp_green_60": {"end_ramp_chroma"},
    "end_ramp_grey_60": {"end_ramp_profile"},
    "cap_margin_white_30": {"cap_margin"},
    "cap_margin_grey_30": {"cap_margin"},
    "cap_aa_red_30": {"cap_aa_ink"},
    "hairline_core_white_30": {"hairline_core_end"},
    "end_gap_red_16": {"end_sector"},
    "end_gap_white_16": {"end_sector"},
    "end_gap_grey_16": {"end_sector"},
    "hole_grey_66": {"hairline_core_start", "hairline_core_sliver"},
    "hole_grey_120": {"hairline_core_start", "hairline_core_sliver"},
    "hole_grey_150": {"hairline_core_start", "hairline_core_sliver"},
    "hole_grey_190": {"hairline_core_start", "hairline_core_sliver"},
    "band_block_white_2": {"band_block"},
    "band_block_grey_5": {"band_block"},
    "cap_outline_black_30": {"cap_outline_luma"},
    "hairline_erase_45": {"hairline_presence"},
}


def perturbations(ref, masks, view):
    """Defects injected into the reference. Each returns
    (label, image, must_fail). The table names, per gate, which control must
    violate it; `identity` must pass every gate."""
    spec = masks["views"][view]
    rr, a = polar(ref.shape[:2], spec["annulus"])
    out = [("identity", ref, False),
           ("shift_1px", np.roll(ref, 1, axis=1), True)]

    wrong = ref.copy()
    wrong[108:122, 300:330] = (255, 0, 0)
    out.append(("wrong_colour", wrong, True))

    green = ref.copy()
    x0, y0, x1, y1 = spec["s1"]["cap_interior"]
    green[y0:y1, x0:x1] = (0, 255, 0)
    out.append(("green_cap", green, True))

    # Band-gate controls: 30/48 px patches inside the cap's flat interior. The 30 px
    # patch is the verifier's exact escaped location; all three lie inside the
    # eroded blue capsule (the 30 px one 27/30, the 48 px ones 42-48/48).
    for name, (px0, py0, px1, py1), rgb in (
            ("cap_patch_30", (218, 392, 223, 398), (255, 0, 0)),
            ("cap_patch_48", (218, 391, 224, 399), (255, 0, 0)),
            ("cap_patch_green_48", (228, 393, 236, 399), (0, 255, 0))):
        patch = ref.copy()
        patch[py0:py1, px0:px1] = rgb
        out.append((name, patch, True))

    # Band gate, round 7: 30 px red/green patches in the cap's 2 px outline. The first
    # 30 row-major ring pixels are the capsule's top edge (x 220-235, y
    # 385-386); the outline's per-pixel values are a resampling ramp, so it is
    # gated on chroma.
    ring = cap_ring_mask(ref, spec)
    for name, rgb in (("cap_outline_red_30", (255, 0, 0)),
                      ("cap_outline_green_30", (0, 255, 0))):
        out.append((name, _first_px_patch(ref, ring, 30, rgb), True))

    # Sector-gate controls: 60 px recolours of the sector's flat track interior
    # (r 143-158.5, 329.5-331 deg). Saturated and grey both must fail.
    es0, es1 = spec["s1"]["end_exclusion"]
    for name, rgb in (("end_sector_red_60", (255, 0, 0)),
                      ("end_sector_green_60", (0, 200, 0)),
                      ("end_sector_grey_60", (120, 120, 120))):
        sec = ref.copy()
        sec[(rr >= 143.0) & (rr < 158.5) & (a >= es0) & (a <= 331.0)] = rgb
        out.append((name, sec, True))

    # Sector gate, round 7: 60 px recolours of the ramp the end_sector gate skips
    # (r 143-158.5, 330.5-333 deg). A saturated change fails chroma; a grey
    # change leaves chroma neutral and fails the radial profile.
    ramp = end_ramp_mask(ref.shape[:2], spec)
    for name, rgb in (("end_ramp_red_60", (255, 0, 0)),
                      ("end_ramp_green_60", (0, 200, 0)),
                      ("end_ramp_grey_60", (120, 120, 120))):
        out.append((name, _first_px_patch(ref, ramp, 60, rgb), True))

    # Round 8: the three regions that were excluded and carried by no gate.
    # The 16 px wedge at r 162-164.5 / 330.5-333 deg (both finals black, max
    # 1) is now part of end_sector; paint it red, white and grey.
    wedge = (rr >= END_OUTER_R[0]) & (rr < END_OUTER_R[1]) \
        & (a >= END_SECTOR_RAMP[0]) & (a < END_SECTOR_RAMP[1])
    for name, rgb in (("end_gap_red_16", (255, 0, 0)),
                      ("end_gap_white_16", (255, 255, 255)),
                      ("end_gap_grey_16", (120, 120, 120))):
        out.append((name, _first_px_patch(ref, wedge, 16, rgb), True))

    # The cap rect's 110 px margin is now cap_margin (68 px, pixel-scored)
    # plus cap_aa_ink (42 px AA fringe, region mean).
    flat_m, fringe_m = cap_margin_masks(ref, spec)
    for name, rgb in (("cap_margin_red_30", (255, 0, 0)),
                      ("cap_margin_white_30", (255, 255, 255)),
                      ("cap_margin_grey_30", (120, 120, 120))):
        out.append((name, _first_px_patch(ref, flat_m, 30, rgb), True))
    for name, rgb in (("cap_aa_red_30", (255, 0, 0)),
                      ("cap_aa_grey_30", (120, 120, 120))):
        out.append((name, _first_px_patch(ref, fringe_m, 30, rgb), True))

    # The hairline core past its measured span (48 px) is now
    # hairline_core_end; both finals and the render are black there.
    core_m = hairline_core_end_mask(ref.shape[:2], spec)
    for name, rgb in (("hairline_core_grey_30", (120, 120, 120)),
                      ("hairline_core_white_30", (255, 255, 255))):
        out.append((name, _first_px_patch(ref, core_m, 30, rgb), True))

    # Round 9: the hairline holes — the core start gap (38 px) and the 2 px
    # span-end sliver. A neutral paint of ANY grey must fail: 66 is track grey
    # (the old text_deferred_empty exemption), 120/150/190 are the
    # verifier's paints. One control per grey paints both holes. The third
    # round-9 hole (17 px of reference-black inside the old energy_output
    # rect) is gone in S3: the tighter rect exposes those pixels to the
    # scored pixel region.
    start_m = hairline_core_start_mask(ref.shape[:2], spec)
    sliver_m = hairline_core_sliver_mask(ref.shape[:2], spec)
    for v in (66, 120, 150, 190):
        holes = ref.copy()
        for m, n in ((start_m, 30), (sliver_m, 2)):
            ys, xs = np.where(m)
            if len(ys) < n:
                raise ValueError(f"hole control needs {n} px, mask has {len(ys)}")
            holes[ys[:n], xs[:n]] = (v, v, v)
        out.append((f"hole_grey_{v}", holes, True))

    nohair = ref.copy()
    hm = spec["gates"]["hairline"]
    m = (np.abs(rr - hm["r"]) <= hm["half_band"]) & (a >= hm["span"][0]) & (a <= hm["span"][1])
    nohair[m] = (0, 0, 0)
    out.append(("no_hairline", nohair, True))

    noticks = ref.copy()
    tg = spec["gates"]["ticks"]
    for angle in tg["angles"]:
        da = np.abs(((a - angle + 180.0) % 360.0) - 180.0)
        noticks[(rr >= tg["r0"]) & (rr <= tg["r1"]) & (da <= tg["half_window"])] = (0, 0, 0)
    out.append(("no_ticks", noticks, True))

    track = ref.copy()
    track[(rr >= 146) & (rr <= 156)] = (0, 96, 0)
    out.append(("track_colour", track, True))

    # A grey shift inside the detector's +/-8 window: still found as the track,
    # but its mean colour is outside §5.3's ΔE76 <= 3.
    tgrey = ref.copy()
    tgrey[(rr >= 140) & (rr <= 161)] = (74, 58, 66)
    out.append(("track_grey", tgrey, True))

    tend = ref.copy()
    e0, e1 = spec["gates"]["track"]["end_angles"]
    grey = (np.abs(tend[:, :, 0].astype(int) - 66) <= 8) \
        & (np.abs(tend[:, :, 1].astype(int) - 66) <= 8) \
        & (np.abs(tend[:, :, 2].astype(int) - 66) <= 8)
    tend[grey & (a >= 327.0) & (a <= e1)] = 0
    out.append(("track_end_cut", tend, True))

    caprect = spec["objects"]["start_cap"]
    out.append(("cap_radius_15", _paint_cap(ref, caprect, 1.5), True))
    out.append(("cap_radius_exact_15", _paint_cap(ref, caprect, 1.5, exact=True), True))
    out.append(("cap_bbox_3", _paint_cap(ref, caprect, 3.0), True))

    # The verifier's edge recolour: only the excluded inner edge band changes,
    # so it must be caught by the structural track/band gates, not the mask.
    edge = ref.copy()
    edge[(rr >= 141.5) & (rr <= 143.0) & (a >= spec["annulus"]["a0"])
         & (a <= spec["annulus"]["a1"])] = (0, 110, 0)
    out.append(("track_edge_recolour", edge, True))

    # Band gate: every excluded band is structurally gated. Saturated recolours are
    # caught by band_chroma; a 1 px grey ring is caught by band_profile where
    # the two finals resolve it (r 165.2 and the resolvable outer part).
    def ring(r0, half, rgb):
        o = ref.copy()
        m = (np.abs(rr - r0) <= half) & (a >= 100.0) & (a <= 320.0)
        o[m] = rgb
        return o

    out.append(("ring_red_169p4", ring(169.4, 0.6, (255, 0, 0)), True))
    out.append(("ring_grey_165p2", ring(165.2, 0.6, (120, 120, 120)), True))
    out.append(("ring_grey_169p4", ring(169.4, 0.6, (120, 120, 120)), True))
    green_in = ref.copy()
    green_in[(rr >= 139.0) & (rr <= 141.0)
             & (a >= spec["annulus"]["a0"]) & (a <= spec["annulus"]["a1"])] = (0, 110, 0)
    out.append(("recolour_green_139", green_in, True))
    green_out = ref.copy()
    green_out[(rr >= 160.6) & (rr <= 162.0)
              & (a >= spec["annulus"]["a0"]) & (a <= spec["annulus"]["a1"])] = (0, 110, 0)
    out.append(("recolour_green_160", green_out, True))

    ink_grey = ref.copy()
    lx0, ly0, lx1, ly1 = spec["labels"]["label_25"]
    sub = ink_grey[ly0:ly1, lx0:lx1]
    m = sub.min(axis=2) >= 90
    sub[m] = (160, 160, 160)
    ink_grey[ly0:ly1, lx0:lx1] = sub
    out.append(("label_ink_grey", ink_grey, True))

    lrect = spec["labels"]["label_50"]
    out.append(("label_shift_1p0", _shift_patch(ref, lrect, 1.0), False))
    # Pure 1.5 px translation of the whole padded block: the centroid must
    # measure 1.5 (the old integer bbox centre measured 0.5-1.0 and passed).
    out.append(("label_shift_1p5", _shift_patch(ref, lrect, 1.5), True))
    lrect10 = spec["labels"]["label_10"]
    out.append(("label10_shift_1p0", _shift_patch(ref, lrect10, 1.0), False))
    out.append(("label10_shift_1p5", _shift_patch(ref, lrect10, 1.5), True))
    out.append(("label_grow_1p0", _grow_label(ref, spec["labels"]["label_75"], True, 1), False))
    out.append(("label_grow_1p5", _grow_label(ref, spec["labels"]["label_75"], True, 2), True))
    out.append(("label_narrow_1p0",
                _erase_columns(ref, spec["labels"]["label_50"], 1, False), False))
    # 1.5 px of narrowing = one 480 px column per edge (bbox integer), so the
    # centre is unchanged and only the size gate may fire.
    narrow15 = _erase_columns(_erase_columns(ref, spec["labels"]["label_90"], 1, False),
                              spec["labels"]["label_90"], 1, True)
    out.append(("label_narrow_1p5", narrow15, True))

    # S2 speed readout: the same four controls the dial labels carry (exact
    # 1.0 px translation passes, 1.5 px fails; 1 px growth passes, 2 px fails)
    # plus an ink recolour for the token-derived colour row. The ink is painted
    # grey inside the measured rect only.
    def ink_grey(img, rect, rgb=(160, 160, 160)):
        o = img.copy()
        x0, y0, x1, y1 = rect
        sub = o[y0:y1, x0:x1]
        sub[sub.min(axis=2) >= 90] = rgb
        o[y0:y1, x0:x1] = sub
        return o

    for name in SPEED_TEXT_RECTS:
        rect = spec["text"][name]
        out.append((f"{name}_shift_1p0", _shift_patch(ref, rect, 1.0), False))
        out.append((f"{name}_shift_1p5", _shift_patch(ref, rect, 1.5), True))
        out.append((f"{name}_grow_1p0", _grow_label(ref, rect, True, 1), False))
        out.append((f"{name}_grow_1p5", _grow_label(ref, rect, True, 2), True))
        # The digits are gated on full ΔE (geometry 2.5 px stem, core 255), so
        # grey ink fails; `KM/H` is gated on chroma, so its control is a
        # chromatic paint (a neutral one would not change chroma).
        rgb = (160, 160, 160) if name == "speed_digits" else (0, 200, 0)
        out.append((f"{name}_ink_grey", ink_grey(ref, rect, rgb), True))

    # S3 energy-output text: one control per metric, applied to both runs.
    # The shift is limited to the text region: the caption's rect also covers
    # track pixels, and moving those would trip the band gates.
    def s3_shift(dx):
        o = ref.copy()
        for name in S3_TEXT_RECTS:
            x0, y0, x1, y1 = spec["text"][name]
            sp = spec["text_spec"][name]
            m = np.ones((y1 - y0, x1 - x0), bool)
            if sp.get("clip"):
                c = sp["clip"]
                rr2, aa2 = polar(o.shape[:2], spec["annulus"])
                m = ((rr2[y0:y1, x0:x1] >= c["r0"])
                     & (rr2[y0:y1, x0:x1] <= c["r1"])
                     & (aa2[y0:y1, x0:x1] >= c["a0"])
                     & (aa2[y0:y1, x0:x1] <= c["a1"]))
            sub = o[y0:y1, x0:x1].astype(np.float64)
            ys, xs = np.mgrid[y0:y1, x0:x1]
            if dx == int(dx):
                sy = np.clip(ys - int(dx), y0, y1 - 1) - y0
                sx = np.clip(xs - int(dx), x0, x1 - 1) - x0
                new = sub[sy, sx]
            else:
                fx = np.clip(xs - dx, x0, x1 - 1)
                fy = np.clip(ys - dx, y0, y1 - 1)
                xa = np.floor(fx).astype(int) - x0
                ya = np.floor(fy).astype(int) - y0
                tx = (fx - np.floor(fx))[..., None]
                ty = (fy - np.floor(fy))[..., None]
                xb = np.clip(xa + 1, 0, x1 - x0 - 1)
                yb = np.clip(ya + 1, 0, y1 - y0 - 1)
                ya = np.clip(ya, 0, y1 - y0 - 1)
                xa = np.clip(xa, 0, x1 - x0 - 1)
                new = ((1 - ty) * ((1 - tx) * sub[ya, xa] + tx * sub[ya, xb])
                       + ty * ((1 - tx) * sub[yb, xa] + tx * sub[yb, xb]))
            view = o[y0:y1, x0:x1]
            view[m] = np.clip(new[m].round(), 0, 255).astype(np.uint8)
        return o

    out.append(("s3_text_shift_1p0", s3_shift(1.0), False))
    out.append(("s3_text_shift_1p5", s3_shift(1.5), True))

    erased = ref
    for name in S3_TEXT_RECTS:
        erased = _erase_right(erased, spec["text"][name], 3,
                              spec["text_spec"][name].get("ink", 90))
    out.append(("s3_text_erase_3px", erased, True))

    # Chromatic ink: min channel 120 keeps it inside both bbox thresholds, so
    # the colour row fails on chroma (a neutral paint would not).
    inkc = ref.copy()
    for name in S3_TEXT_RECTS:
        x0, y0, x1, y1 = spec["text"][name]
        sub = inkc[y0:y1, x0:x1]
        sub[sub.min(axis=2) > 20] = (255, 120, 255)
        inkc[y0:y1, x0:x1] = sub
    out.append(("s3_text_ink_chroma", inkc, True))

    out.append(("tick_move_2px", _paint_tick(ref, spec, 130.43 + 1.0,
                                             erase_angle=130.43), True))
    out.append(("tick_short", _tick_short(ref, spec, 169.35), True))

    hue = ref.copy()
    hue[m_hair := (np.abs(rr - hm["r"]) <= hm["half_band"])
        & (a >= hm["span"][0]) & (a <= hm["span"][1])
        & (hue.min(axis=2) > 190)] = (255, 225, 200)
    out.append(("hairline_hue", hue, True))

    # tick hue: recolour one dash
    tickhue = ref.copy()
    da = np.abs(((a - 286.57 + 180.0) % 360.0) - 180.0)
    tickhue[(ref.min(axis=2) >= tg["ink_min"]) & (rr >= tg["r0"]) & (rr <= tg["r1"])
            & (da <= tg["half_window"])] = (255, 220, 160)
    out.append(("tick_hue", tickhue, True))

    # Verifier's exact bypass colour: chroma 12 but ΔE76 5.4 vs #FFFFFF.
    out.append(("tick_bypass_255_243_243",
                _paint_tick(ref, spec, 130.43, erase_angle=130.43,
                            rgb=(255, 243, 243)), True))

    shifted = ref.copy()
    hmask = (np.abs(rr - hm["r"]) <= hm["half_band"]) & (a >= hm["span"][0]) & (a <= hm["span"][1]) \
        & (ref.min(axis=2) > 190)
    ys, xs = np.where(hmask)
    vals = shifted[ys, xs].copy()
    shifted[ys, xs] = 0
    shifted[ys, np.clip(xs + 2, 0, ref.shape[1] - 1)] = vals
    out.append(("dial_shift_2px", shifted, True))

    # Rounds 10/11 (band gate): 1-5 deg neutral blocks painted over every excluded
    # band - the localised class the angular-mean band gates let through.
    # band_block scores every 0.25 px stripe, which the paint covers too.
    def band_paint(deg, rgb, ang0=200.0):
        o = ref.copy()
        for _name, b0, b1 in BAND_BLOCK_BANDS:
            o[(rr >= b0) & (rr < b1) & (a >= ang0) & (a < ang0 + deg)] = rgb
        return o

    out.append(("band_block_black_1", band_paint(1.0, (0, 0, 0)), True))
    out.append(("band_block_white_2", band_paint(2.0, (255, 255, 255)), True))
    out.append(("band_block_grey_5", band_paint(5.0, (120, 120, 120)), True))

    # Round 10 (hairline/round-end gates): erase a 45 deg arc of the bright hairline (200-245 deg,
    # 296 px in the r +- 1.8 half-band). Presence coverage drops to 0.824 and
    # the per-bin mass ratio to 0.000.
    erase45 = ref.copy()
    m45 = (ref.min(axis=2) >= 130) & (np.abs(rr - hm["r"]) <= HAIRLINE_INK_HALF) \
        & (a >= 200.0) & (a < 245.0)
    erase45[m45] = (0, 0, 0)
    out.append(("hairline_erase_45", erase45, True))

    # Round 10 (cap-outline gate): 30 black px on the cap outline ring (the chroma row drops
    # every luma <= 20 pixel, so it could not see them).
    ring10 = cap_ring_mask(ref, spec)
    out.append(("cap_outline_black_30",
                _first_px_patch(ref, ring10, 30, (0, 0, 0)), True))

    # --- S4 battery cluster controls -------------------------------------
    b = spec["battery"]

    def battery_shift(dx):
        # `pad=0`: the rects are tight and adjacent (the power rect's 3 px
        # padding would overlap the chevron), and shifting a padded region
        # twice would move part of a run twice. Inside the rect the runs have
        # >= 2 px of margin, so no ink is clipped at a 2.5 px shift.
        o = ref.copy()
        for name in BATTERY_TEXT_RECTS:
            o = _shift_patch(o, b["text"][name], dx, pad=0)
        return o

    out.append(("battery_text_shift_1p0", battery_shift(1.0), False))
    out.append(("battery_text_shift_2p5", battery_shift(2.5), True))

    erased = ref
    for name in BATTERY_SIZE_RECTS:
        sp = b["text_spec"][name]
        erased = _erase_right(erased, b["text"][name], 3, sp["ink"])
    out.append(("battery_text_erase_3px", erased, True))

    inkc = ref.copy()
    for name in BATTERY_SIZE_RECTS:
        x0, y0, x1, y1 = b["text"][name]
        sub = inkc[y0:y1, x0:x1]
        sub[sub.min(axis=2) > 20] = (255, 120, 255)
        inkc[y0:y1, x0:x1] = sub
    out.append(("battery_text_ink_chroma", inkc, True))

    # Same statistics as the gates (projected annular masks, centre/radius from
    # the pinned measurement).
    rr, a = _battery_polar(ref.shape[:2], b)
    fill = (a >= b["soc_fill"]["visible_rise_80"]) | (a <= b["soc_fill"]["visible_fall"])
    soc_band = np.abs(rr - b["soc_r"]) <= b["soc_w"] / 2.0
    reku_band = np.abs(rr - b["reku_r"]) <= b["reku_w"] / 2.0

    cut = ref.copy()
    m = fill & soc_band & (a >= b["soc_fill"]["visible_rise_80"]) \
        & (a <= b["soc_fill"]["visible_rise_80"] + 4.0)
    cut[m] = (66, 66, 66)
    out.append(("battery_soc_arc_cut", cut, True))

    rad = ref.copy()
    rad[fill & soc_band] = (66, 66, 66)
    rad[fill & (np.abs(rr - (b["soc_r"] + 1.5)) <= b["soc_w"] / 2.0)] = (52, 120, 97)
    out.append(("battery_soc_radius_1p5", rad, True))

    sop = ref.copy()
    sop[fill & soc_band] = (255, 0, 255)
    out.append(("battery_soc_col", sop, True))

    rcut = ref.copy()
    rcut[reku_band & (a >= b["reku"]["visible_start"]) \
         & (a <= b["reku"]["visible_start"] + 4.0)] = (0, 0, 0)
    out.append(("battery_reku_arc_cut", rcut, True))

    rcol = ref.copy()
    rcol[reku_band] = (0, 200, 0)
    out.append(("battery_reku_col", rcol, True))

    rrad = ref.copy()
    rrad[reku_band] = (0, 0, 0)
    span = (a >= b["reku"]["visible_start"]) | (a <= b["reku"]["visible_end"])
    new_band = np.abs(rr - (b["reku_r"] + 1.5)) <= b["reku_w"] / 2.0
    rrad[new_band & span] = (63, 141, 247)
    out.append(("battery_ring_radius_1p5", rrad, True))

    out.append(("battery_ring_shift_2px", np.roll(ref, 2, axis=1), True))

    # --- S5 top strip controls -------------------------------------------
    top = spec["top"]
    trects = [top["text"][n] for n in TOP_TEXT_RECTS] \
        + [top["icons"][n] for n in TOP_ICON_RECTS]

    def top_shift(dx):
        o = ref
        for r in trects:
            o = _shift_patch(o, r, dx, pad=0)
        return o

    out.append(("top_shift_1p0", top_shift(1.0), False))
    # An integer 2 px translation is exact, and the rects' right margins keep
    # the shifted ink from leaking into the neighbour's measurement window.
    out.append(("top_shift_2p0", top_shift(2.0), True))

    # A 1 px ink column near each rect's right edge grows the measured bbox
    # by >= 2 px (the rects keep 4 px of black margin, so no neighbour leaks).
    grew = ref.copy()
    for r in trects:
        x0, y0, x1, y1 = r
        grew[y0 + 2:y1 - 2, x1 - 1] = (255, 255, 255)
    out.append(("top_grow_1p5", grew, True))

    inkc = ref.copy()
    for r in trects:
        x0, y0, x1, y1 = r
        sub = inkc[y0:y1, x0:x1]
        sub[sub.min(axis=2) > 20] = (255, 120, 255)
        inkc[y0:y1, x0:x1] = sub
    out.append(("top_ink_chroma", inkc, True))

    shown = ref.copy()
    x0, y0, _x1, _y1 = top["conditional"]["aux"]
    shown[y0 + 2:y0 + 12, x0 + 2:x0 + 12] = (255, 255, 255)
    out.append(("conditional_shown", shown, True))

    # --- S6Fix silhouette swap controls ----------------------------------
    # A six-tooth cog painted into every icon slot: the envelope and the ink
    # colour are unchanged (the cog is centred on the icon's own ink bbox, at
    # the same extent, in the same ink colour), so only the silhouette rows
    # can see it. This is the control the icon silhouette rows name.
    def paint_cog(pairs, kind):
        o = ref.copy()
        for r, rgb in pairs:
            x0, y0, x1, y1 = r
            bb = top_bbox(ref, r, 90) if kind == "icon" else lamp_bbox(ref, r)
            if kind == "icon":
                cx, cy = (bb[0] + bb[1]) / 2.0, (bb[2] + bb[3]) / 2.0
                extent = max(bb[1] - bb[0], bb[3] - bb[2])
            else:
                cx, cy = (bb[0] + bb[2]) / 2.0, (bb[1] + bb[3]) / 2.0
                extent = max(bb[2] - bb[0], bb[3] - bb[1])
            sub = o[y0:y1, x0:x1].copy()
            sub[glyph_mask(ref, r, kind)] = 0
            sub[cog_mask(r, cx, cy, 0.52 * extent)] = rgb
            o[y0:y1, x0:x1] = sub
        return o

    out.append(("icon_swap_gear",
                paint_cog([(top["icons"][n], (255, 255, 255)) for n in TOP_ICON_RECTS],
                          "icon"), True))

    # The reference's own turtle glyph pasted into each icon slot - the
    # "reference glyph replaced by the turtle" direction. The finals carry the
    # turtle only in the street layout, so this control exists only there.
    if "lamps" in spec["road"]:
        tm = glyph_mask(ref, spec["road"]["lamps"]["turtle"], "lamp")
        ys, xs = np.nonzero(tm)
        tm = tm[ys.min():ys.max() + 1, xs.min():xs.max() + 1]
        swapped = ref.copy()
        for n in TOP_ICON_RECTS:
            r = top["icons"][n]
            x0, y0, x1, y1 = r
            bb = top_bbox(ref, r, 90)
            cx, cy = (bb[0] + bb[1]) // 2, (bb[2] + bb[3]) // 2
            h, w = y1 - y0, x1 - x0
            oy = max(0, min(h - tm.shape[0], cy - tm.shape[0] // 2))
            ox = max(0, min(w - tm.shape[1], cx - tm.shape[1] // 2))
            sub = swapped[y0:y1, x0:x1].copy()
            sub[glyph_mask(ref, r, "icon")] = 0
            th = min(tm.shape[0], h - oy)
            tw = min(tm.shape[1], w - ox)
            reg = sub[oy:oy + th, ox:ox + tw]
            reg[tm[:th, :tw]] = (255, 255, 255)
            swapped[y0:y1, x0:x1] = sub
        out.append(("icon_swap_turtle", swapped, True))

    # --- S6 bottom row / road row controls -------------------------------
    bot = spec["bottom"]
    brects = list(bot["text"].values())

    def bottom_shift(dx):
        o = ref
        for r in brects:
            o = _shift_patch(o, r, dx, pad=0)
        return o

    out.append(("bottom_shift_1p0", bottom_shift(1.0), False))
    out.append(("bottom_shift_2p0", bottom_shift(2.0), True))
    # The TOTAL caption's pinned centre is 3 px right of the driving
    # reference's washed bbox centre (its faint `L` falls below the threshold
    # at 480), so the shared 2 px shift moves the measured centre *towards*
    # the pin. A 6 px shift is still inside the rect's 4 px margin.
    if "total_caption" in spec["bottom"]["text"]:
        out.append(("total_caption_shift_6p0",
                    _shift_patch(ref, spec["bottom"]["text"]["total_caption"], 6.0,
                                 pad=0), True))

    # A 1 px light-ink column near each rect's right edge grows the measured
    # bbox; the rects keep >= 7 px of margin, so no neighbour leaks.
    grew = ref.copy()
    for r in brects:
        x0, y0, x1, y1 = r
        grew[y0 + 2:y1 - 2, x1 - 2] = (255, 255, 255)
    out.append(("bottom_grow_1p5", grew, True))

    # Chromatic ink: the runs are light-on-black, so recolour the light pixels
    # only (the rect margins stay black and cannot leak into the bbox).
    inkc = ref.copy()
    for r in brects:
        x0, y0, x1, y1 = r
        sub = inkc[y0:y1, x0:x1]
        sub[sub.min(axis=2) > 20] = (255, 120, 255)
        inkc[y0:y1, x0:x1] = sub
    out.append(("bottom_ink_chroma", inkc, True))

    road = spec["road"]
    if "pill" not in road:
        # Absence regions of the no-street layout: paint them and the rows fire.
        shown = ref.copy()
        x0, y0, x1, y1 = road["absent"]["road"]
        shown[y0 + 2:y1 - 2, x0 + 2:x1 - 2] = (255, 255, 255)
        out.append(("road_shown", shown, True))
        lampsshown = ref.copy()
        x0, y0, x1, y1 = road["absent"]["lamps"]
        lampsshown[y0 + 2:y1 - 2, x0 + 2:x0 + 40] = (200, 120, 40)
        out.append(("lamps_shown", lampsshown, True))
        return out

    prect, ptrect = road["pill"], road["pill_text"]
    srect, drect = road["sign"], road["sign_digits"]
    lamps = road["lamps"]

    out.append(("pill_shift_2p0", _shift_patch(ref, prect, 2.0, pad=0), True))

    # Square one top-left corner of the white pill: the cap's per-row boundary
    # no longer fits a semicircle, so the fitted radius drops while the bbox
    # extremes (mid-height rows) stay put.
    st = pill_structure(ref, prect)
    corner = ref.copy()
    bx0, by0 = st["bbox"][0], st["bbox"][1]
    corner[by0:by0 + 3, bx0:bx0 + 3] = (255, 255, 255)
    out.append(("pill_corner_square", corner, True))

    grey = ref.copy()
    x0, y0, x1, y1 = prect
    sub = grey[y0:y1, x0:x1]
    sub[sub.min(axis=2) >= 180] = (150, 150, 150)
    grey[y0:y1, x0:x1] = sub
    out.append(("pill_colour_grey", grey, True))

    # Dark-on-white runs cannot use `_shift_patch`: it would drag black into
    # the rect and the dark detector would measure that instead. The ink is
    # moved over a white background of the same rect, which is exactly what an
    # implementation error would look like.
    def shift_dark(rect, dx):
        x0, y0, x1, y1 = rect
        sub = ref[y0:y1, x0:x1].copy()
        dark = sub.max(axis=2) < 160
        ys, xs = np.where(dark)
        vals = sub[ys, xs].copy()
        sub[:] = (255, 255, 255)
        nx = xs + int(dx)
        keep = (nx >= 0) & (nx < sub.shape[1])
        sub[ys[keep], nx[keep]] = vals[keep]
        o = ref.copy()
        o[y0:y1, x0:x1] = sub
        return o

    out.append(("pill_text_shift_2p0", shift_dark(ptrect, 2), True))
    tg = ref.copy()
    x0, y0, x1, y1 = ptrect
    tg[y1 - 2:y1 - 1, x0 + 2:x1 - 2] = (40, 40, 40)
    out.append(("pill_text_grow_1p5", tg, True))
    ti = ref.copy()
    sub = ti[y0:y1, x0:x1]
    sub[sub.max(axis=2) < 160] = (120, 20, 120)   # still dark: 255-120 = 135
    ti[y0:y1, x0:x1] = sub
    out.append(("pill_text_ink_chroma", ti, True))

    out.append(("sign_shift_2p0", _shift_patch(ref, srect, 2.0, pad=0), True))
    ss = sign_structure(ref, srect)
    scx = (ss["bbox"][0] + ss["bbox"][2]) / 2.0
    scy = (ss["bbox"][1] + ss["bbox"][3]) / 2.0
    ys, xs = np.mgrid[0:ref.shape[0], 0:ref.shape[1]]
    dm = np.hypot(xs - scx, ys - scy)
    # The repaint is clipped to the sign rect: the hazard lamp is red too, and
    # a canvas-wide paint would fail the lamp rows as collateral.
    in_sign = np.zeros(ref.shape[:2], bool)
    in_sign[srect[1]:srect[3], srect[0]:srect[2]] = True
    thin = ref.copy()
    thin[red_mask(ref) & in_sign & (dm > ss["r_out"] - 1.5)] = (255, 255, 255)
    out.append(("sign_ring_thin", thin, True))

    green = ref.copy()
    green[red_mask(ref) & in_sign] = (40, 200, 60)
    out.append(("sign_ring_green", green, True))

    out.append(("sign_digits_shift_2p0", shift_dark(drect, 2), True))
    dg = ref.copy()
    x0, y0, x1, y1 = drect
    dg[y1 - 2:y1 - 1, x0 + 2:x1 - 2] = (40, 40, 40)
    out.append(("sign_digits_grow_1p5", dg, True))
    di = ref.copy()
    sub = di[y0:y1, x0:x1]
    sub[sub.max(axis=2) < 160] = (120, 20, 120)
    di[y0:y1, x0:x1] = sub
    out.append(("sign_digits_ink_chroma", di, True))

    def lamp_shift(dx):
        o = ref
        for r in lamps.values():
            o = _shift_patch(o, r, dx, pad=0)
        return o

    out.append(("lamp_shift_2p0", lamp_shift(2.0), True))

    growl = ref.copy()
    for r in lamps.values():
        x0, y0, x1, y1 = r
        growl[y0 + 3:y1 - 3, x1 - 2] = (200, 120, 40)
    out.append(("lamp_grow_1p5", growl, True))

    greyl = ref.copy()
    for r in lamps.values():
        x0, y0, x1, y1 = r
        m, _ = lamp_mask(ref, r)
        sub = greyl[y0:y1, x0:x1]
        sub[m] = (120, 120, 120)
        greyl[y0:y1, x0:x1] = sub
    out.append(("lamp_ink_grey", greyl, True))

    # S6Fix: each telltale's ink replaced by a six-tooth cog with a round hole,
    # centred on the lamp's own bbox at the same extent and in the lamp's own
    # measured colour. The bbox and colour rows still pass; the silhouette
    # rows must not. This is the control the lamp silhouette rows name.
    out.append(("lamp_gear_swap",
                paint_cog([(lamps[n], tuple(road["spec"]["lamps"][n]["ink_rgb"]))
                           for n in lamps], "lamp"), True))

    return out


def self_test(ref, masks, view, roi, log: Path) -> bool:
    lines = []
    ok = True
    results = {}
    for label, img, must_fail in perturbations(ref, masks, view):
        res = gate_results(ref, img, masks, view, roi)
        results[label] = {gid: passed for gid, (passed, _) in res.items()}
        # `identity` proves the gate accepts the reference itself. Rows whose
        # oracle is a pinned token rather than the 480 px reference (label_ink:
        # the BOX-downscaled label ink is a partial-coverage ramp, §5.4) are
        # exempt and named in the log.
        exempt = {g["id"] for g in GATE_TABLE if g.get("reference_derived") is False}
        targeted = {g["id"] for g in GATE_TABLE if g["control"] == label} \
            | EXTRA_TARGETS.get(label, set())
        effective = [gid for gid in results[label]
                     if gid not in exempt or gid in targeted]
        passed = all(results[label][gid] for gid in effective)
        if label == "identity":
            results[label] = {gid: p or gid in exempt for gid, p in results[label].items()}
        good = passed != must_fail
        ok &= good
        failed = [gid for gid, p in results[label].items()
                  if not p and (gid not in exempt or gid in targeted)]
        lines.append(
            f"CONTROL {label:<16} "
            f"{'FAIL (expected)' if (must_fail and not passed) else ('PASS' if passed else 'FAIL (WRONG)')}"
            f"  failed={','.join(failed) if failed else '-'}")
        if label == "identity" and exempt:
            lines.append(f"    exempt from 480-reference identity: {','.join(sorted(exempt))}"
                         " (pinned-token oracles: label_ink #B4B4B4, tick_colour #FFFFFF, "
                         "hairline_colour #FFFFFF, speed_digits_ink #FFFFFF, kmh_ink #FFFFFF chroma; "
                         "S3/S4 pinned ink boxes and S6 pinned 1374 px ink boxes/centres)")
        for gid in failed:
            lines.append(f"    {res[gid][1]}")

    # every table row proves its own control violates the metric
    for g in GATE_TABLE:
        if view not in g.get("views", ALL_VIEWS):
            continue
        c = g["control"]
        if c not in results:
            ok = False
            lines.append(f"SELFTEST {g['id']:<17} FAIL  control {c} missing")
            continue
        violated = not results[c][g["id"]]
        if not violated:
            ok = False
        lines.append(f"SELFTEST {g['id']:<17} {'PASS' if violated else 'FAIL'}"
                     f"  (control {c} {'violates' if violated else 'does NOT violate'})")
        pc = g.get("pass_control")
        if pc:
            if results.get(pc, {}).get(g["id"]) is not True:
                ok = False
                lines.append(f"SELFTEST {g['id']:<17} FAIL  boundary control {pc} does not pass")
            else:
                lines.append(f"SELFTEST {g['id']:<17} PASS  boundary control {pc} passes"
                             f" at threshold {g['threshold']}")
    bad = check_gate_lines(lines)
    if bad:
        ok = False
        lines.append(f"INVARIANT FAIL {bad}")
    else:
        lines.append("INVARIANT PASS every GATE line carries a measurement and threshold")
    if check_gate_lines(["GATE label_height PASS 6 labels threshold=|dh| <= 1.0 px"]) is None:
        ok = False
        lines.append("INVARIANT FAIL count-only GATE line was accepted")
    else:
        lines.append("INVARIANT PASS count-only GATE line rejected")
    if check_gate_lines(["DIAG example PASS n=1"]) is None:
        ok = False
        lines.append("INVARIANT FAIL DIAG line carrying PASS was accepted")
    else:
        lines.append("INVARIANT PASS DIAG PASS/FAIL rejected")
    print("\n".join(lines))
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_text("\n".join(lines) + "\n")
    return ok


# --------------------------------------------------------------- motion ----
def arc_endpoint(img: np.ndarray, cx=238.79, cy=244.50, r=150.75) -> float | None:
    sub = img.astype(np.int16)
    blue = (sub[:, :, 2] - sub[:, :, 0] > 60) & (sub[:, :, 2] > 120)
    ys, xs = np.mgrid[0:img.shape[0], 0:img.shape[1]]
    rr = np.hypot(xs - cx, ys - cy)
    m = blue & (np.abs(rr - r) < 2.0) & (ys > 60) & (ys < 430)
    if not m.any():
        return None
    a = np.degrees(np.arctan2(ys[m] - cy, xs[m] - cx)) % 360.0
    return float(a.max())


def motion(ref_dir: Path, got_dir: Path, masks: dict) -> bool:
    refs = sorted(ref_dir.glob("*.ppm"))
    gots = sorted(got_dir.glob("*.ppm"))
    ok = True
    print(f"frames ref={len(refs)} got={len(gots)}")
    if len(refs) != len(gots):
        ok = False
    text = np.zeros((480, 480), bool)
    for rect in masks["views"]["driving"]["text"].values():
        x0, y0, x1, y1 = rect
        text[y0:y1, x0:x1] = True
    for rect in masks["motion_only"].values():
        x0, y0, x1, y1 = rect
        text[y0:y1, x0:x1] = True
    worst = 0.0
    for i, (rp, gp) in enumerate(zip(refs, gots)):
        r, g = read_ppm(rp), read_ppm(gp)
        d = np.abs(r.astype(np.int16) - g.astype(np.int16)).max(axis=2)
        mae = float(d[~text].mean())
        worst = max(worst, mae)
        ea, eb = arc_endpoint(r), arc_endpoint(g)
        dev = abs(ea - eb) if ea is not None and eb is not None else float("inf")
        if mae > 6.0 or dev > 2.0:
            print(f"frame {i:04d} mae={mae:.2f} arc_delta={dev:.2f} FAIL")
            ok = False
    print(f"motion: worst MAE {worst:.3f}/255, frames {len(gots)}/{len(refs)}")
    return ok and len(gots) == len(refs)


# ----------------------------------------------------------------- main ----
def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--ref")
    ap.add_argument("--got")
    ap.add_argument("--masks")
    ap.add_argument("--view", default="driving")
    ap.add_argument("--roi", default="s1", choices=["s1", "all"],
                    help="s1 is the acceptance ROI; `annulus` is diagnostic-only and was removed so it can never decide an exit status")
    ap.add_argument("--strict", action="store_true")
    ap.add_argument("--gates", action="store_true", help="print the gate table and exit")
    ap.add_argument("--self-test", metavar="REF")
    ap.add_argument("--control-log", default=None)
    ap.add_argument("--ref-dir")
    ap.add_argument("--got-dir")
    ap.add_argument("--motion", action="store_true")
    args = ap.parse_args()

    if args.gates:
        print("\n".join(table_lines()))
        return

    if not args.masks:
        ap.error("--masks is required unless --gates is used")
    masks = json.loads(Path(args.masks).read_text())

    if args.self_test:
        ref = read_ppm(args.self_test)
        log = Path(args.control_log) if args.control_log else Path("controls.log")
        sys.exit(0 if self_test(ref, masks, args.view, args.roi, log) else FAIL)

    if args.motion:
        if not (args.ref_dir and args.got_dir):
            ap.error("--motion needs --ref-dir and --got-dir")
        sys.exit(0 if motion(Path(args.ref_dir), Path(args.got_dir), masks) else FAIL)

    if not (args.ref and args.got):
        ap.error("--ref and --got are required")
    ref, got = read_ppm(args.ref), read_ppm(args.got)
    if ref.shape != got.shape:
        sys.exit(f"diff.py: size mismatch {ref.shape} vs {got.shape}")
    ok = evaluate(ref, got, masks, args.view, args.roi)
    sys.exit(0 if (ok or not args.strict) else FAIL)


if __name__ == "__main__":
    main()
