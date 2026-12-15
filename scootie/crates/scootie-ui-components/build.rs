//! Compile the dashboard `.slint` source into a separate Rust crate so the
//! generated component code stays byte-stable across ordinary `scootie-ui`
//! source changes. The UI crate keeps only the generated types it uses; see
//! `scootie-ui/build.rs` for the desktop simulator's separate `.slint`.
fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("../scootie-ui/ui/main.slint", config)
        .expect("compile ../scootie-ui/ui/main.slint");
}
