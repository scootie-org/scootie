# scootie-ui

The live cluster and its menu/lock/overlay backgrounds use the designer dashboard
from `design-template/ui`. The cluster is the first frame; startup does not play
a decorative sweep. The capture harness also uses this same component.

## Live cluster

- Wheel-corrected speed is shown in km/h. Parked at zero shows **P**; motion always
  shows the measured speed, even if the vehicle still reports parked. ECU changes
  update speed and power immediately; only the continuous arcs ease over 80 ms.
  The 200 ms state poll remains the fallback.
- The nonlinear energy dial shows positive motor power as a percentage of the
  existing 3 kW reference, clamped to 0–100%. A second battery does not change this
  scale. Negative motor power fills the separate recuperation bar, scaled against
  0.54 kW for one pack and 1.08 kW for two.
- Battery charge is clamped to 0–100%. Explicit `present=false` clears a stale
  reading; a missing pack is not displayed as 0%. The dual mark appears when both
  packs have charge readings. Battery colors follow the brief: orange at 30%,
  red at 20%.
- Range is estimated at 45 km per full healthy pack, multiplied by state of
  charge and state of health, summed over present packs. Missing health defaults
  to 100%; missing packs show an unavailable range.
- Charging visuals consume an explicit battery `charging` boolean. The current
  BMS producer does not publish an external charging indication, so this state
  can be exercised in the simulator but needs that producer signal on hardware.
  Regeneration never implies external charging.
- Clock uses local system time. Ambient temperature, connectivity and fault lamps
  follow published values; screenshot sample values are cleared before first
  paint. AUX appears below 11.7 V; CBB appears below 50%. The snowflake appears at
  3 °C or below. Turn signals use the video's one-second fade envelope at 25 fps.
- `dashboard.road-display` is a validated setting: `street` (default), `limit`,
  `overspeed`, or `none`. Missing street names fall back to the limit layout;
  missing or nonnumeric speed limits do not create an empty sign.

The existing map and service/menu behavior remain separate from the designer
cluster. Runtime tests cover battery removal, power/recuperation scaling, range,
and overspeed; the offscreen capture tool supports visual checks without a panel.

The power chevron uses a native 180 ms fade. After Effects' horizontal text
squeeze is omitted because the software renderer does not support text scaling;
this is not exact motion parity. Designer screenshots carry an Apple Display ICC
profile; from `scootie/`, `python tools/design/refs.py --no-video` converts them
to sRGB under `target/design-reference/ref`. Historical raw-RGB pixel-difference gates
compare a different color space and are outdated; their limits were not relaxed.

Typography follows the After Effects faces: Light for the clock, road and
captions, Thin for numeric values, and Bold for speed-limit digits. The dial
uses a consistent 17 px size; the second battery percentage is 19 px, giving
33×14 pixels of ink against the reference's 33×15. For the small dial labels
and curved caption, native-size Light better matches the stroke coverage of
the larger Thin text in the downsampled designer export. The large speed digits
keep their measured geometry; FemtoVG/OpenGL draws their strokes heavier than
the software renderer and reference, so the result is not pixel-identical.

## Desktop simulator

From the repository root:

```sh
scootie/scripts/run-sim.sh
```

The launcher builds locally or optionally syncs the Rust workspace to a remote
build host (configured via environment variables such as `SCOOTIE_BUILD_HOST`
and a cache directory like `<build-host-cache>/simulator`), builds the native
MapLibre backend and dashboard, and copies the executable and runtime libraries
to `scootie/target/simulator`. Subsequent launches reuse those caches. Set
`SCOOTIE_MAP_MBTILES` to point to a local offline MBTiles file.

It opens the real dashboard and a desktop control panel. The simulator hosts
the existing Rust broker in a thread, so no separate broker or Redis startup
is needed. Each launch gets a private socket and settings directory under the
system temporary directory. Closing either window or pressing Ctrl-C stops
the dashboard and removes that directory.

The panel provides parked, ready, driving, charging, low-battery and single-pack
scenarios, speed and power sliders, battery charge/presence, vehicle state,
indicators, road-display selection, handlebar inputs, and motor faults. Hold or
double-click the brake/seat/horn buttons to exercise the dashboard's real input
gestures. Auto-drive ramps speed and accumulates trip distance. Select **Berlin ·
Charlottenburg to Moabit** to follow the existing example route: Start advances
GPS position and heading along the route at the target speed, Pause keeps the
current position, Resume continues, and Reset returns to the route start while
paused. **No route** exercises speed and trip values without moving GPS.
Changing manual speed/power/battery or vehicle state stops auto-drive. Presets
stop it before writing their state.
The command field exposes additional controls; `help` prints them to the terminal.

The **Navigation** button opens the circular map; **Cluster** returns to the
normal dial. Selecting the Berlin route also opens the map. The native renderer
follows simulated GPS/course and draws the route; maneuver distance
and guidance advance with route progress. This exercises a bundled route,
without requiring a routing server. `screen map` and `screen cluster` use the
same desktop-only controls from the command field/CLI.

A manually built `--features desktop` binary without `map` retains the clearly
labeled static navigation fixture for visual checks. Use the launcher for the
moving-map simulator.

For terminal-only use (also works without a display):

```sh
scootie/scripts/run-sim.sh --cli
scootie/scripts/run-sim.sh -c 'preset ready' -c 'speed 42' -c 'dump engine-ecu'
scootie/scripts/run-sim.sh --script scenario.txt
```

Scripts accept one command per line and `#` comment lines. A script that leaves
auto-drive running stays alive until route arrival or Ctrl-C; add `stop` or `quit`
to end it. Route selection and pause/resume belong to the current panel, REPL,
or script session; a separately attached CLI does not own that session’s worker.
Invalid scripted commands exit with a nonzero status. `screen shutdown` is a
terminal diagnostic: restart the simulator afterwards, as on a powered-down
scooter. Useful commands include:

```text
route berlin
autodrive 25
pause
resume
reset
route off
preset charging
road Unter den Linden
roadmode overspeed
limit 30
power -2000
aux-voltage 11000
battery 0 50
battery-present 1 0
press brake:left
release brake:left
```

To attach only the controls to an already-running dashboard and broker, pass
`--socket PATH`. This explicitly writes to that bus; it does not launch or stop
the dashboard or clear that bus's settings. Without `--socket`, state is always
isolated and temporary.

The launcher uses `desktop,map`: winit, Slint's FemtoVG OpenGL renderer, and
the native MapLibre backend. Software rendering remains available for offscreen captures. The
ordinary debug build is sufficient for the simulator. The halo images are
pre-rasterized, avoiding SVG rasterization on every animation frame.

On the development desktop's Intel GPU under Wayland, hazards with speed changes
every 250 ms improved from 6 FPS at 99% of one CPU core to 23–27 FPS at 6.5%. Set
`SLINT_DEBUG_PERFORMANCE=refresh_lazy,console` when launching to print frame rates.

The native map keeps one renderer and tile cache, updates camera motion at up
to 20 Hz, and waits when the position stops changing. On the same Intel GPU
under X11, route playback used about 12% of one CPU core versus 3% when paused;
Slint reported 36–37 FPS for the whole UI (including X11 redraws, not the native
map frame rate). These checks cover the desktop; device hardware was not tested.

Validation on the build host, with the native backend environment prepared by
the launcher (`SCOOTIE_MAP_MLN_ROOT`, `SCOOTIE_MAP_MLN_BUILD`, `SCOOTIE_MAP_SLINT_SRC`
and the backend libraries on `LD_LIBRARY_PATH`):

```sh
cargo test -p scootie-ui --features desktop,map --locked
cargo test -p scootie-map --locked
cargo build -p scootie-ui --features desktop,map --bin scootie-ui --bin scootie-sim --locked
```

The halo PNGs are rendered once from their adjacent SVG sources. This keeps
Slint's software renderer from rebuilding full-screen gradients on every blink.
To regenerate from `scootie/` after editing the SVGs (requires `rsvg-convert`):

```sh
for name in ambient left right; do
  rsvg-convert -o crates/scootie-ui/ui/design/halo-$name.png crates/scootie-ui/ui/design/halo-$name.svg
done
```

The pinned native engine supports camera pitch up to 80°, including the rider
padding. The same finite-horizon projection patch is included in the Yocto
recipe and host build. Normal/far dashboard tilt is 60°, easing to 55° near turns.
To render the 80° limit on the build host, with the native environment and library paths
prepared as above and `SCOOTIE_MAP_MBTILES` pointing to the local map:

```sh
cargo build -p scootie-map --bin scootie-map-render --locked
./target/debug/scootie-map-render /tmp/map-80.ppm --pitch 80 --offset 60 --size 300x300 --settle 0
```

## Handlebar menu

The cluster, navigation view and menu share one set of dial, speed and battery
geometry. Native 220 ms transitions move and resize those instruments between
views. Navigation and menus use a compact version of the same battery ring;
the map viewport and rider anchor stay in place during the transition.

While parked on the dashboard or map, double-tap the left brake to open the
graphical menu. Tap left to advance through the choices, tap right to select,
and hold left for 0.8 seconds to go back one level (or close at the root).
Repeated quick taps keep advancing; they do not close the menu. Closing returns
to the same dashboard/map view; leaving parked also closes the menu. The live
view stays beneath the fading overlay; theme and hazard values reflect the
current settings and vehicle state.

The main menu shows one icon choice at a time, with a blue arc indicating its
position. Submenus show compact rows and keep the selected row visible while
scrolling through longer lists.
