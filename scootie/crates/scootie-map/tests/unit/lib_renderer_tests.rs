use super::*;

#[test]
fn rejects_empty_or_overflowing_buffers_before_native_allocation() {
    for (w, h) in [(0, 300), (300, 0), (u32::MAX, 300), (32768, 32768)] {
        assert!(matches!(Renderer::new(w, h), Err(MapError::BadArgs(-1))));
    }
}

#[cfg(not(scootie_map_unavailable))]
#[test]
fn theme_switch_returns_final_colors_before_the_worker_goes_idle() {
    // Requires a working native EGL backend. On the headless build host:
    // EGL_PLATFORM=surfaceless LIBGL_ALWAYS_SOFTWARE=1 cargo test -p scootie-map
    // No tile/network fixture is needed: the bug is a paint transition on
    // a loaded style, independent of tile readiness. With native defaults,
    // isFullyLoaded() can return true while pixels still have the old color.
    let directory = std::env::temp_dir().join(format!(
        "scootie-map-theme-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut urls = Vec::new();
    for (name, color) in [("dark", "#101418"), ("light", "#edf0f2")] {
        let path = directory.join(format!("{name}.json"));
        std::fs::write(&path, format!(
                r##"{{"version":8,"sources":{{}},"transition":{{"duration":300,"delay":0}},"layers":[{{"id":"background","type":"background","paint":{{"background-color":"{color}"}}}}]}}"##
            )).unwrap();
        urls.push(format!("file://{}", path.display()));
    }
    let mut renderer = Renderer::new(32, 32).unwrap();
    let camera = Camera {
        pitch: 0.0,
        offset_y: 0.0,
        ..Camera::default()
    };
    for (index, color) in [
        (0, [16, 20, 24, 255]),
        (1, [237, 240, 242, 255]),
        (0, [16, 20, 24, 255]),
    ] {
        let frame = renderer.render(&urls[index], camera, 1).unwrap();
        assert!(
            frame.rgba.chunks_exact(4).all(|pixel| pixel == color),
            "theme {index} returned transitional or stale pixels: {:?}",
            &frame.rgba[..4]
        );
    }
    let mut wrong_len = vec![0u8; 32 * 32 * 4 - 4];
    assert!(matches!(
        renderer.render_into(&urls[0], camera, 0, &mut wrong_len),
        Err(MapError::BadArgs(-1))
    ));
    let mut direct = vec![0u8; 32 * 32 * 4];
    renderer
        .render_into(&urls[1], camera, 1, &mut direct)
        .unwrap();
    assert!(direct
        .chunks_exact(4)
        .all(|pixel| pixel == [237, 240, 242, 255]));
    drop(renderer);
    std::fs::remove_dir_all(directory).unwrap();
}
