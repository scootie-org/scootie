use super::*;
#[test]
fn replaces_complete_record_and_cleans_failed_rename() {
    let dir = std::env::temp_dir().join(format!("ota-atomic-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join(format!(".ota-{}-0.tmp", std::process::id()));
    fs::write(&stale, b"interrupted record").unwrap();
    let path = dir.join("state");
    write(&path, b"first").unwrap();
    write(&path, b"second").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"second");
    let target_dir = dir.join("directory");
    fs::create_dir_all(&target_dir).unwrap();
    assert!(write(&target_dir, b"cannot replace directory").is_err());
    assert_eq!(fs::read(&stale).unwrap(), b"interrupted record");
    assert_eq!(
        fs::read_dir(&dir).unwrap().count(),
        3,
        "failed rename leaked a temporary file"
    );
    fs::remove_dir_all(dir).unwrap();
}
