# Navigation preview fixture

`navigation-preview.png` is a static offline map preview rendered with MapLibre. The
native styles and this fixture share the cluster’s neutral palette, blue route,
and 0.15 building opacity. It is embedded only in the desktop preview/capture
binaries; production navigation uses `scootie-map`.

Inputs:

- Offline Shortbread vector tiles (OpenStreetMap data).
- `scootie-map/assets/styles/mapdark-3d.json`, composed with that MBTiles path.
- Existing `scootie-map/assets/routes/route1.geojson` (Berlin Schillerstraße start).
- Camera: latitude 52.50993, longitude 13.305006, zoom 17, bearing 270°, tilt 60° (the native MapLibre limit).
- Viewport 300×300 logical pixels; rider anchor (150,210), matching 60px follow offset.
- Captured at the desktop's 1.5 pixel ratio (450×450 PNG), without UI overlays.

The simulator labels this as a static map and uses a matching simulated position.
No network tiles, invented roads, image generator, or replacement map engine were used.
Map data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright).
