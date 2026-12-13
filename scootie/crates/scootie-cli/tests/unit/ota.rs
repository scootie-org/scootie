use super::*;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn scratch() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cli-ota-unit-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn file(dir: &std::path::Path, name: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, b"fixture").expect("write fixture");
    path.display().to_string()
}

#[test]
fn source_suffixes_split_into_path_and_digest() {
    assert_eq!(
        split_digest("/data/x.zck#sha256=abc"),
        ("/data/x.zck".to_string(), Some("sha256:abc".to_string()))
    );
    assert_eq!(
        split_digest("https://h/x.swu:sha256:def"),
        (
            "https://h/x.swu".to_string(),
            Some("sha256:def".to_string())
        )
    );
    assert_eq!(
        split_digest("https://h/x.swu"),
        ("https://h/x.swu".to_string(), None)
    );
}

#[test]
fn file_urls_are_local_paths() {
    assert_eq!(local_path("file:///data/x.zck"), "/data/x.zck");
    assert_eq!(local_path("file://localhost/data/x.zck"), "/data/x.zck");
    assert_eq!(local_path("/data/x.zck"), "/data/x.zck");
    assert_eq!(
        local_path("https://h/x.swu"),
        "https://h/x.swu",
        "a remote url is never rewritten"
    );
}

#[test]
fn asset_naming_carries_board_and_tag() {
    assert_eq!(
        asset_identity("/d/scootie-mdb-v6.img.zck"),
        Some(("mdb".to_string(), "v6".to_string()))
    );
    assert_eq!(
        asset_identity("scootie-dbc-nightly-20260101-a.full.swu"),
        Some(("dbc".to_string(), "nightly-20260101-a".to_string()))
    );
    assert_eq!(asset_identity("/d/image.img"), None);
    assert_eq!(
        sibling_swu("/d/scootie-mdb-v6.img.zck").as_deref(),
        Some("/d/scootie-mdb-v6.swu")
    );
}

#[test]
fn a_local_zck_with_its_sibling_swu_is_accepted() {
    let dir = scratch();
    let zck = file(&dir, "scootie-mdb-v6.img.zck");
    file(&dir, "scootie-mdb-v6.swu");
    let request = parse(&argv(&[&zck]), Style::plain()).expect("accepted");
    assert_eq!(request.queue, "scooter:update:mdb");
    assert_eq!(request.command, format!("ota-install:{zck}"));
    assert!(request.summary.contains("OTA Install Accepted"));
    assert!(request.summary.contains("mdb"));
}

#[test]
fn an_explicit_swu_rides_on_the_second_line() {
    let dir = scratch();
    let zck = file(&dir, "scootie-dbc-v6.img.zck");
    let swu = file(&dir, "scootie-dbc-v6.swu");
    let request = parse(
        &argv(&[&zck, "--component", "dbc", "--swu", &swu]),
        Style::plain(),
    )
    .expect("accepted");
    assert_eq!(request.queue, "scooter:update:dbc");
    assert_eq!(request.command, format!("ota-install:{zck}\n{swu}"));

    // Inline `=` syntax works too via scootie_bus::args::Parser.
    let request = parse(
        &argv(&[&zck, "--component=dbc", &format!("--swu={swu}")]),
        Style::plain(),
    )
    .expect("accepted");
    assert_eq!(request.queue, "scooter:update:dbc");
    assert_eq!(request.command, format!("ota-install:{zck}\n{swu}"));
}

#[test]
fn a_local_swu_is_accepted_as_published() {
    let dir = scratch();
    let swu = file(&dir, "scootie-mdb-v6.swu");
    let request = parse(&argv(&[&swu]), Style::plain()).expect("accepted");
    assert_eq!(request.command, format!("ota-install:{swu}"));
}

#[test]
fn a_remote_swu_keeps_the_online_path() {
    let request =
        parse(&argv(&["https://cdn/x/scootie-mdb-v6.swu"]), Style::plain()).expect("accepted");
    assert_eq!(
        request.command,
        "ota-install:https://cdn/x/scootie-mdb-v6.swu"
    );
    let error = parse(
        &argv(&["https://cdn/x/scootie-mdb-v6.img.zck"]),
        Style::plain(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("unsupported file type"), "{error}");
}

#[test]
fn unusable_sources_are_refused_with_a_reason() {
    let dir = scratch();
    let raw = file(&dir, "image.img");
    let error = parse(&argv(&[&raw]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("unsupported file type"), "{error}");

    let missing = dir.join("gone.img.zck").display().to_string();
    let error = parse(&argv(&[&missing]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("cannot read"), "{error}");

    let zck = file(&dir, "scootie-mdb-v7.img.zck");
    let error = parse(&argv(&[&zck]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("no staged .swu"), "{error}");

    let other_board = file(&dir, "scootie-dbc-v6.img.zck");
    file(&dir, "scootie-dbc-v6.swu");
    let error = parse(&argv(&[&other_board, "--component", "mdb"]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("board mismatch"), "{error}");

    let zck = file(&dir, "scootie-mdb-v6.img.zck");
    let foreign = file(&dir, "scootie-mdb-v5.swu");
    let error = parse(&argv(&[&zck, "--swu", &foreign]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("tag mismatch"), "{error}");

    let malformed = format!("{zck}#sha256=nothex");
    let error = parse(&argv(&[&malformed]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid digest"), "{error}");
}

#[test]
fn flags_are_validated() {
    assert!(parse(&argv(&[]), Style::plain())
        .unwrap_err()
        .to_string()
        .contains("usage"));
    assert!(parse(&argv(&["--component"]), Style::plain())
        .unwrap_err()
        .to_string()
        .contains("usage"));
    assert!(
        parse(&argv(&["/x.swu", "--component", "xyz"]), Style::plain())
            .unwrap_err()
            .to_string()
            .contains("component")
    );
    assert!(parse(&argv(&["/a.swu", "/b.swu"]), Style::plain())
        .unwrap_err()
        .to_string()
        .contains("exactly one"));
    assert!(parse(&argv(&["/x.swu", "--bogus"]), Style::plain())
        .unwrap_err()
        .to_string()
        .contains("unknown option"));
}

/// A local source's digest is compared before dispatch; only a remote one is
/// left to the service.
#[test]
fn a_local_digest_is_compared_and_a_remote_one_is_only_shape_checked() {
    use sha2::{Digest, Sha256};

    let dir = scratch();
    let zck = file(&dir, "scootie-mdb-v6.img.zck");
    file(&dir, "scootie-mdb-v6.swu");
    let digest: String = Sha256::digest(std::fs::read(&zck).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let accepted = parse(&argv(&[&format!("{zck}#sha256={digest}")]), Style::plain())
        .expect("matching digest");
    assert!(accepted.command.contains(&digest));
    // Uppercase hex is the same digest.
    parse(
        &argv(&[&format!("{zck}#sha256={}", digest.to_uppercase())]),
        Style::plain(),
    )
    .expect("hex is case-insensitive");

    let error = parse(
        &argv(&[&format!("{zck}#sha256={}", "00".repeat(32))]),
        Style::plain(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("digest mismatch"), "{error}");

    // A remote digest cannot be hashed before fetching: shape only.
    parse(
        &argv(&[&format!(
            "https://cdn/scootie-mdb-v6.swu#sha256={}",
            "ab".repeat(32)
        )]),
        Style::plain(),
    )
    .expect("a remote digest is passed through");
    let error = parse(&argv(&["https://cdn/x.swu#sha256=abc"]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid digest"), "{error}");
}

/// Board and tag must be resolvable before dispatch: from the `.zck`'s name or
/// from the `.swu` it pairs with. Neither means the service would refuse it
/// later, so the CLI refuses it now.
#[test]
fn the_board_and_tag_must_be_resolvable() {
    let dir = scratch();
    let anonymous = file(&dir, "anonymous.img.zck");
    file(&dir, "anonymous.swu");
    let error = parse(&argv(&[&anonymous]), Style::plain())
        .unwrap_err()
        .to_string();
    assert!(error.contains("cannot resolve the board/tag"), "{error}");

    let swu = file(&dir, "scootie-mdb-v6.swu");
    let request =
        parse(&argv(&[&anonymous, "--swu", &swu]), Style::plain()).expect("identity from --swu");
    assert!(request.summary.contains("anonymous"), "{}", request.summary);
    assert!(request.command.ends_with(&swu), "{}", request.command);

    // The `.swu`'s board is checked against --component too.
    let error = parse(
        &argv(&[&anonymous, "--swu", &swu, "--component", "dbc"]),
        Style::plain(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("board mismatch"), "{error}");
}
