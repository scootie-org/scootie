//! Host-side map render probe — a thin CLI over the `scootie-map` FFI shim.
//!
//! Renders one settled frame of the offline vector map to a PPM (the format the
//! parity harness's ImageMagick step consumes) and prints a one-line summary.
//! This is the tool that proves the C++ backend is wired into the Rust build and
//! that the map renders **offline** from the local mbtiles.
//!
//! ```text
//! scootie-map-render OUT.ppm [--mbtiles PATH] [--lat D] [--lon D] [--zoom D]
//!                 [--pitch D] [--bearing D] [--offset D] [--2d] [--light]
//!                 [--route FILE] [--settle MS] [--size WxH]
//! ```
//!
//! Defaults: Berlin Alexanderplatz, zoom 17, pitch 60 (the dashboard's normal
//! 3-D camera tilt), 480×480, dark, and `/data/maps/map.mbtiles` (overridable
//! with `--mbtiles` or `SCOOTIE_MAP_MBTILES`).

fn usage() -> ! {
    eprintln!(
        "usage: scootie-map-render OUT.ppm [--mbtiles PATH] [--lat D] [--lon D] [--zoom D] [--pitch D] [--bearing D] [--offset D] [--2d] [--light] [--route FILE] [--settle MS] [--size WxH]"
    );
    std::process::exit(2)
}

fn main() {
    let mut out = None;
    let mut mbtiles =
        std::env::var("SCOOTIE_MAP_MBTILES").unwrap_or_else(|_| "/data/maps/map.mbtiles".into());
    let mut cam = scootie_map::Camera::default();
    let mut view2d = false;
    let mut dark = true;
    let mut settle = 3000u32;
    let (mut w, mut h) = (480u32, 480u32);
    let mut route: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut next = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--mbtiles" => mbtiles = next(),
            "--lat" => cam.lat = next().parse().unwrap_or_else(|_| usage()),
            "--lon" => cam.lon = next().parse().unwrap_or_else(|_| usage()),
            "--zoom" => cam.zoom = next().parse().unwrap_or_else(|_| usage()),
            "--pitch" => cam.pitch = next().parse().unwrap_or_else(|_| usage()),
            "--bearing" => cam.bearing = next().parse().unwrap_or_else(|_| usage()),
            "--offset" => cam.offset_y = next().parse().unwrap_or_else(|_| usage()),
            "--route" => {
                let f = next();
                route = Some(match std::fs::read_to_string(&f) {
                    Ok(content) => content,
                    Err(e) => {
                        eprintln!("scootie-map-render: read {f}: {e}");
                        std::process::exit(1);
                    }
                });
            }
            "--2d" => view2d = true,
            "--light" => dark = false,
            "--settle" => settle = next().parse().unwrap_or_else(|_| usage()),
            "--size" => {
                let s = next();
                let (a, b) = s.split_once('x').unwrap_or_else(|| usage());
                w = a.parse().unwrap_or_else(|_| usage());
                h = b.parse().unwrap_or_else(|_| usage());
            }
            _ if out.is_none() => out = Some(a),
            _ => usage(),
        }
    }
    let out = out.unwrap_or_else(|| usage());
    if view2d {
        cam.pitch = 0.0;
    }

    if !scootie_map::available() {
        eprintln!("scootie-map-render: the maplibre-native backend is not built into this binary");
        std::process::exit(3);
    }

    let style = scootie_map::style::compose(dark, view2d, &mbtiles, route.as_deref());
    let (_path, url) =
        match scootie_map::style::write_temp_style(&style, if view2d { "2d" } else { "3d" }) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("scootie-map-render: write style: {e}");
                std::process::exit(1);
            }
        };

    let frame = match scootie_map::render(&url, cam, w, h, settle) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("scootie-map-render: {e}");
            std::process::exit(4);
        }
    };

    let mut ppm = Vec::with_capacity(frame.rgba.len() / 4 * 3 + 32);
    ppm.extend_from_slice(format!("P6\n{} {}\n255\n", frame.width, frame.height).as_bytes());
    for px in frame.rgba.as_chunks::<4>().0 {
        ppm.extend_from_slice(&px[..3]);
    }
    if let Err(e) = std::fs::write(&out, &ppm) {
        eprintln!("scootie-map-render: write {out}: {e}");
        std::process::exit(1);
    }
    println!(
        "scootie-map-render: wrote {out} ({}x{}, {} mode, zoom {}, pitch {}, bearing {})",
        frame.width,
        frame.height,
        if view2d { "2-D" } else { "3-D" },
        cam.zoom,
        cam.pitch,
        cam.bearing
    );
}
