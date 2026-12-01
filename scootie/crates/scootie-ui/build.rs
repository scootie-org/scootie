//! Compile the Slint UI. Slint compiles `.slint` to Rust at build time, so a
//! syntax or type error in the scene is a **build** failure.
//!
//! `EmbedFiles` embeds the referenced fonts and images as files. It replaced
//! `EmbedForSoftwareRenderer`, which bakes resources into formats only the
//! software renderer can use: the device renders with **femtovg**, whose
//! `register_bitmap_font` logs
//! `"the current renderer cannot load fonts build with the EmbedForSoftwareRenderer option"`
//! once per font (eight times per boot, measured) and the UI then fell back to
//! fontconfig. With `EmbedFiles`, fonts are registered as font files and the
//! SVG/PNG icons are decoded at run time — which is why `i-slint-core` carries
//! `image-decoders`, `image-default-formats` and `svg` in `Cargo.toml`.
//! The same embedding is used by the host/software builds, so the parity
//! capture exercises the same decoding path the device uses.
fn main() {
    // The fonts and icons are embedded as **files** (`EmbedFiles`), so the whole
    // face is registered with femtovg at startup and every glyph the face
    // carries is drawable — including bus-supplied text (street names,
    // manoeuvres) that appears in no `.slint` literal. The old
    // `EmbedForSoftwareRenderer` bitmap-font path needed a bundled
    // character-coverage catalog to pre-rasterise such glyphs; `EmbedFiles`
    // makes that workaround dead, and it was deleted with this change
    // (`tests/unit.rs::embedded_fonts_cover_the_runtime_repertoire` now reads
    // the embedded faces' cmaps instead).
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);

    if std::env::var_os("CARGO_FEATURE_DESKTOP").is_some() {
        let config = slint_build::CompilerConfiguration::new()
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles)
            .with_style("fluent".into());
        slint_build::compile_with_config("ui/simulator.slint", config)
            .expect("compile ui/simulator.slint");
    }

    // Keep main last: include_modules! uses its generated path; only the
    // simulator binary explicitly includes simulator.rs.
    slint_build::compile_with_config("ui/main.slint", config).expect("compile ui/main.slint");

    // The map FFI (`scootie-map`) links Slint's C++ shared library and cpr;
    // record their runtime search paths so the host binaries find them next to
    // the `maplibre-native-slint` build the shim was linked against. Same
    // defaults as `crates/scootie-map/build.rs` and
    // `scripts/build-map-backend.sh`.
    //
    // **Host-only on purpose.** These are paths in the local build tree, so on a
    // cross build they would be baked into the shipped device binary as a
    // RUNPATH into the host cache. The device takes its libraries from the
    // sysroot, where the loader finds them without any rpath; an rpath into a
    // standard directory is what `insane.bbclass` rejects as `useless-rpaths`
    // anyway, and this one escapes that check only because the path lies
    // outside `${TMPDIR}`.
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_CACHE");
    println!("cargo:rerun-if-env-changed=XDG_CACHE_HOME");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_ROOT");
    println!("cargo:rerun-if-env-changed=SCOOTIE_MAP_MLN_BUILD");
    let cross_compiling = std::env::var("HOST").ok() != std::env::var("TARGET").ok();
    if std::env::var_os("CARGO_FEATURE_MAP").is_some() && !cross_compiling {
        let cache = std::env::var("SCOOTIE_MAP_CACHE")
            .ok()
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let base = std::env::var("XDG_CACHE_HOME")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        std::env::var("HOME")
                            .ok()
                            .filter(|v| !v.is_empty())
                            .map(|h| std::path::PathBuf::from(h).join(".cache"))
                    })
                    .unwrap_or_else(|| std::path::PathBuf::from(".cache"));
                base.join("scootie-map")
            });
        let build = std::env::var("SCOOTIE_MAP_MLN_BUILD")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::var("SCOOTIE_MAP_MLN_ROOT")
                    .map(|r| std::path::PathBuf::from(r).join("build"))
                    .unwrap_or_else(|_| cache.join("build"))
            });
        for p in [
            build.join("_deps/slint-build"),
            build.join("vendor/cpr/cpr"),
        ] {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", p.display());
        }
    }
}
