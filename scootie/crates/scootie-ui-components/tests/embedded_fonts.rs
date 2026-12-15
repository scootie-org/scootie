//! Generated Slint module and embedded-font checks. The generator lives in
//! this crate, so the test reads the build script's generated module here.

// ----------------------------------------------------------- runtime glyphs

/// Runtime text (street names, manoeuvres, notifications) arrives from the bus
/// as a `String` and is not a `.slint` literal. Since `build.rs` embeds the
/// fonts as **files** (`EmbedFiles`), every glyph in a bundled face is
/// available with no per-character subsetting. What must hold is (a) the
/// generated module registers the font files from memory, and (b) the embedded
/// faces really cover the repertoire the dashboard draws.
#[test]
fn embedded_fonts_cover_the_runtime_repertoire() {
    let generated =
        std::fs::read_to_string(env!("SLINT_INCLUDE_GENERATED")).expect("generated Slint module");
    assert!(
        generated.matches("register_font_from_memory").count() >= 5,
        "the generated module must embed the font files (EmbedFiles), not bitmap-font glyphs"
    );
    let fonts: [&[u8]; 6] = [
        include_bytes!("../../scootie-ui/assets/fonts/Roboto-Regular.ttf"),
        include_bytes!("../../scootie-ui/assets/fonts/Roboto-Light.ttf"),
        include_bytes!("../../scootie-ui/assets/fonts/Roboto-Thin.ttf"),
        include_bytes!("../../scootie-ui/assets/fonts/Roboto-Medium.ttf"),
        include_bytes!("../../scootie-ui/assets/fonts/Roboto-Bold.ttf"),
        include_bytes!("../../scootie-ui/assets/fonts/MaterialSymbolsOutlined-Filled.ttf"),
    ];
    let faces: Vec<ttf_parser::Face<'_>> = fonts
        .iter()
        .map(|f| ttf_parser::Face::parse(f, 0).expect("embedded font parses"))
        .collect();
    for ch in "+üßéäöÄÖÜ°—Ø±àçñŁž–…‘’“”·×".chars() {
        assert!(
            faces.iter().any(|f| f.glyph_index(ch).is_some()),
            "U+{:04X} {ch:?} is in no embedded font",
            ch as u32
        );
    }
}
