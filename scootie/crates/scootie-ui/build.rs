//! Compile the desktop simulator `.slint` panel. The dashboard scene itself
//! lives in `scootie-ui-components`, so ordinary UI logic changes do not
//! recompile the generated Slint component graph.
//!
//! `EmbedFiles` embeds the referenced fonts and images as files. It replaced
//! `EmbedForSoftwareRenderer`, which bakes resources into formats only the
//! software renderer can use: the device renders with **femtovg**, whose
//! `register_bitmap_font` logs
//! `"the current renderer cannot load fonts build with the EmbedForSoftwareRenderer option"`
//! once per font (eight times per boot, measured) and the UI then fell back to
//! fontconfig. With `EmbedFiles`, fonts are registered as font files, the
//! SVG/PNG icons are decoded at run time — which is why `i-slint-core` carries
//! `image-decoders`, `image-default-formats` and `svg` in `Cargo.toml`.
fn main() {
    if std::env::var_os("CARGO_FEATURE_DESKTOP").is_some() {
        let config = slint_build::CompilerConfiguration::new()
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles)
            .with_style("fluent".into());
        slint_build::compile_with_config("ui/simulator.slint", config)
            .expect("compile ui/simulator.slint");
    }
}
