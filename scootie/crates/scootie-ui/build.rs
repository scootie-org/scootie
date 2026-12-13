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
//! The same embedding is used by the host/software builds, so host captures
//! exercise the same decoding path the device uses.
fn main() {
    // The fonts and icons are embedded as **files** (`EmbedFiles`), so the whole
    // face is registered with femtovg at startup and every glyph the face
    // carries is drawable — including bus-supplied text (street names,
    // manoeuvres) that appears in no `.slint` literal
    // (`tests/unit.rs::embedded_fonts_cover_the_runtime_repertoire` verifies
    // coverage directly against the embedded font cmaps).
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
}
