use std::path::{Path, PathBuf};

use super::*;

fn scratch() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cli-firmware-unit-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, b"fixture").expect("write fixture");
    path
}

#[test]
fn force_install_queues_the_absolute_path_without_version_logic() {
    let dir = scratch();
    let zip = file(&dir, "my-image.zip");
    // `sub/../my-image.zip` resolves through canonicalisation to the zip.
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let indirect = dir.join("sub").join("..").join("my-image.zip");

    let request = force_request(&indirect.display().to_string(), Style::plain()).expect("accepted");
    let absolute = zip.canonicalize().unwrap();
    assert_eq!(request.queue, "scooter:bluetooth");
    assert_eq!(
        request.command,
        format!("firmware-update-file:{}", absolute.display()),
        "the payload carries the resolved absolute path and nothing else"
    );
    assert!(absolute.is_absolute());
    assert!(request.summary.contains("Firmware Force-Install Accepted"));
    assert!(request.summary.contains("no version comparison"));
    assert!(request.summary.contains(&absolute.display().to_string()));
}

#[test]
fn a_named_half_reports_the_pair_the_service_will_flash() {
    let dir = scratch();
    let bl = file(&dir, "nrf-fw-bl-v2.1.0.zip");
    let app = file(&dir, "nrf-fw-app-v2.1.0.zip");

    let request = force_request(&bl.display().to_string(), Style::plain()).expect("accepted");
    assert_eq!(
        request.command,
        format!(
            "firmware-update-file:{}",
            bl.canonicalize().unwrap().display()
        ),
        "the user's file stays the payload; the service pairs it"
    );
    assert!(request.summary.contains("pair"));
    assert!(request
        .summary
        .contains(&app.canonicalize().unwrap().display().to_string()));
}

#[test]
fn a_lone_half_is_flashed_as_a_single_zip() {
    let dir = scratch();
    let bl = file(&dir, "nrf-fw-bl-v2.1.0.zip");

    let request = force_request(&bl.display().to_string(), Style::plain()).expect("accepted");
    assert!(request.summary.contains("single zip"));
    assert!(request.summary.contains("no version comparison"));
}

#[test]
fn unusable_paths_are_refused_with_a_reason() {
    let dir = scratch();

    let missing = dir.join("absent.zip");
    let err = force_request(&missing.display().to_string(), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(err.contains("no such file"), "{err}");
    assert!(err.contains("absent.zip"), "{err}");

    // A directory is not a file even when it is named `.zip`.
    let as_dir = dir.join("folder.zip");
    std::fs::create_dir_all(&as_dir).unwrap();
    let err = force_request(&as_dir.display().to_string(), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a regular file"), "{err}");

    let wrong = file(&dir, "image.img");
    let err = force_request(&wrong.display().to_string(), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(err.contains("expected .zip"), "{err}");

    let empty = force_request("", Style::plain()).unwrap_err().to_string();
    assert!(empty.contains("must not be empty"), "{empty}");

    let blank = force_request("   ", Style::plain())
        .unwrap_err()
        .to_string();
    assert!(blank.contains("must not be empty"), "{blank}");
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let zip = file(&dir, "secret.zip");
    std::fs::set_permissions(&zip, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = force_request(&zip.display().to_string(), Style::plain());
    // Restore before asserting so a failure leaves a clean fixture.
    std::fs::set_permissions(&zip, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = result.unwrap_err().to_string();
    assert!(err.contains("cannot read"), "{err}");
}

#[test]
fn force_install_takes_exactly_one_path() {
    let dir = scratch();
    let zip = file(&dir, "one.zip");
    let owned = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        only_path(&owned(&[&zip.display().to_string()])).unwrap(),
        zip.display().to_string().as_str()
    );
    let err = only_path(&[]).unwrap_err().to_string();
    assert!(err.contains("exactly one <path>"), "{err}");
    let err = only_path(&owned(&["a.zip", "b.zip"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("exactly one <path>"), "{err}");
}

#[test]
fn update_queues_the_force_command() {
    let request = update_request(Style::plain());
    assert_eq!(request.queue, "scooter:bluetooth");
    assert_eq!(request.command, "firmware-update");
    assert!(request.summary.contains("Firmware Update Queued"));
    assert!(request.summary.contains("no version comparison"));
    assert!(request.summary.contains("firmware-update"));
}

#[test]
fn pair_naming_matches_the_service() {
    assert_eq!(
        split_pair_name("nrf-fw-bl-v2.1.0.zip"),
        Some(("nrf-fw".to_string(), "v2.1.0".to_string()))
    );
    assert_eq!(
        split_pair_name("a-b-app-v10.zip"),
        Some(("a-b".to_string(), "v10".to_string()))
    );
    assert_eq!(split_pair_name("plain.zip"), None);
    assert_eq!(split_pair_name("nrf-fw-bl-main.zip"), None);
    assert_eq!(pair_beside(Path::new("/nowhere/x.zip")), None);
}
