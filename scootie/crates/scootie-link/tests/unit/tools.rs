use super::*;
#[test]
fn missing_explicit_tool_never_falls_back_to_host_path() {
    let missing = std::env::temp_dir().join(format!("missing-tools-{}", std::process::id()));
    assert!(!missing.exists());
    assert!(Tools::new(None).call("true", &[]));
    assert!(!Tools::new(Some(missing)).call("true", &[]));
}
