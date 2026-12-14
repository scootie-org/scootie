//! Acceptance tests for `scootie-cli ota install <url|path>`.
//!
//! The command validates the source it can see (a local path, a `file://` URL
//! or an `http(s)://` URL), rejects an unusable one with a non-zero exit and a
//! readable reason, and dispatches the exact bus command the update service
//! consumes. These are the CLI-level acceptance tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use scootie_bus::{
    broker::{self, Broker},
    client::Client,
    settings::Schema,
};

struct Rig {
    _broker: Arc<Broker>,
    client: Client,
    dir: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cli-ota-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&path).unwrap();
        let serving = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = broker::serve(serving, listener);
        });
        let client = Client::connect(&path).unwrap();
        Rig {
            _broker: broker,
            client,
            dir,
        }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
            .arg("--socket")
            .arg(self.dir.join("bus.sock"))
            .args(args)
            .output()
            .unwrap()
    }

    /// Everything queued on `queue`, drained in order.
    fn queued(&mut self, queue: &str) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Some(payload)) = self.client.queue_receive(queue, 1) {
            out.push(String::from_utf8_lossy(&payload).into_owned());
        }
        out
    }

    /// A valid `.zck`/`.swu` pair under `dir` (the CLI never parses the zchunk
    /// header — the service owns that — so the bytes only need to exist).
    fn pair(&self, stem: &str, board: &str) -> (PathBuf, PathBuf) {
        let zck = self.dir.join(format!("scootie-{board}-{stem}.img.zck"));
        let swu = self.dir.join(format!("scootie-{board}-{stem}.swu"));
        std::fs::write(&zck, b"\0ZCK1 fixture bytes").unwrap();
        std::fs::write(&swu, b"delta swu").unwrap();
        (zck, swu)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

// ------------------------------------------------------------------ accepted

/// A local `.zck` with its sibling `.swu` is accepted and dispatched as one
/// `ota-install:` command on this component's queue.
#[test]
fn local_zck_with_a_sibling_swu_dispatches_the_install_command() {
    let mut rig = Rig::new();
    let (zck, _swu) = rig.pair("v6", "mdb");

    let out = rig.cli(&["ota", "install", path_str(&zck)]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("OTA Install Accepted"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        rig.queued("scooter:update:mdb"),
        vec![format!("ota-install:{}", zck.display())]
    );
    assert!(rig.queued("scooter:update:dbc").is_empty());
}

/// `--component dbc` plus an explicit `--swu` selects the DBC queue and carries
/// the SWU path on the command's second line.
#[test]
fn component_and_explicit_swu_reach_the_right_queue() {
    let mut rig = Rig::new();
    let (zck, swu) = rig.pair("v6", "dbc");

    let out = rig.cli(&[
        "ota",
        "install",
        path_str(&zck),
        "--component",
        "dbc",
        "--swu",
        path_str(&swu),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        rig.queued("scooter:update:dbc"),
        vec![format!("ota-install:{}\n{}", zck.display(), swu.display())]
    );
}

/// A `file://` URL to the `.zck` is the same local source.
#[test]
fn file_url_is_accepted_as_a_local_path() {
    let mut rig = Rig::new();
    let (zck, _swu) = rig.pair("v6", "mdb");

    let out = rig.cli(&["ota", "install", &format!("file://{}", zck.display())]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        rig.queued("scooter:update:mdb"),
        vec![format!("ota-install:file://{}", zck.display())]
    );
}

/// An `http(s)://` `.swu` URL keeps the existing online path and infers the
/// component from the asset filename when `--component` is omitted.
#[test]
fn http_swu_url_is_accepted() {
    let mut rig = Rig::new();
    let out = rig.cli(&[
        "ota",
        "install",
        "https://cdn.example/scootie-mdb-v6.swu",
        "--component",
        "mdb",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        rig.queued("scooter:update:mdb"),
        vec!["ota-install:https://cdn.example/scootie-mdb-v6.swu".to_string()]
    );

    let out = rig.cli(&["ota", "install", "https://cdn.example/scootie-dbc-v6.swu"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("dbc"), "{}", stdout(&out));
    assert_eq!(
        rig.queued("scooter:update:dbc"),
        vec!["ota-install:https://cdn.example/scootie-dbc-v6.swu".to_string()]
    );
    assert!(rig.queued("scooter:update:mdb").is_empty());

    rejected(
        &mut rig,
        &[
            "ota",
            "install",
            "https://cdn.example/scootie-dbc-v6.swu",
            "--component",
            "mdb",
        ],
        "board mismatch",
    );
}

/// A local `.swu` (no `.zck` beside it) is accepted and installed as
/// published; the sibling `.zck` is picked up when it exists. The CLI does not
/// report a method — there is no user-selectable one.
#[test]
fn local_swu_is_accepted() {
    let mut rig = Rig::new();
    let (zck, swu) = rig.pair("v6", "mdb");

    let out = rig.cli(&["ota", "install", path_str(&swu)]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("OTA Install Accepted"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        rig.queued("scooter:update:mdb"),
        vec![format!("ota-install:{}", swu.display())]
    );

    std::fs::remove_file(&zck).unwrap();
    let out = rig.cli(&["ota", "install", path_str(&swu)]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("OTA Install Accepted"),
        "{}",
        stdout(&out)
    );
}

// ---------------------------------------------------------------- rejections

fn rejected(rig: &mut Rig, args: &[&str], reason: &str) {
    let out = rig.cli(args);
    assert!(
        !out.status.success(),
        "{args:?} was accepted: {}",
        stdout(&out)
    );
    assert_ne!(out.status.code(), Some(0));
    assert!(
        stderr(&out).to_lowercase().contains(&reason.to_lowercase()),
        "{args:?}: expected {reason:?} in {:?}",
        stderr(&out)
    );
    assert!(
        rig.queued("scooter:update:mdb").is_empty(),
        "nothing queued"
    );
    assert!(
        rig.queued("scooter:update:dbc").is_empty(),
        "nothing queued"
    );
}

/// Every statically unusable source is refused with a readable reason and a
/// non-zero exit, and nothing is dispatched.
#[test]
fn unusable_sources_are_rejected_with_a_reason() {
    let mut rig = Rig::new();

    let missing = rig.dir.join("gone.img.zck");
    rejected(
        &mut rig,
        &["ota", "install", path_str(&missing)],
        "cannot read",
    );

    let raw = rig.file("image.img", b"not an update");
    rejected(
        &mut rig,
        &["ota", "install", path_str(&raw)],
        "unsupported file type",
    );

    let (zck, swu) = rig.pair("v7", "mdb");
    std::fs::remove_file(&swu).unwrap();
    rejected(
        &mut rig,
        &["ota", "install", path_str(&zck)],
        "no staged .swu",
    );

    let (other, _) = rig.pair("v6", "dbc");
    rejected(
        &mut rig,
        &["ota", "install", path_str(&other), "--component", "mdb"],
        "board mismatch",
    );

    let (mdb_zck, _) = rig.pair("v6", "mdb");
    let foreign_swu = rig.file("scootie-mdb-v5.swu", b"other tag");
    rejected(
        &mut rig,
        &[
            "ota",
            "install",
            path_str(&mdb_zck),
            "--swu",
            path_str(&foreign_swu),
        ],
        "tag mismatch",
    );

    // A malformed digest is refused for shape; a well-formed but wrong one is
    // refused because the CLI hashes the local file before dispatching.
    rejected(
        &mut rig,
        &[
            "ota",
            "install",
            &format!("{}#sha256=not-a-digest", mdb_zck.display()),
        ],
        "invalid digest",
    );
    rejected(
        &mut rig,
        &[
            "ota",
            "install",
            &format!("{}#sha256={}", mdb_zck.display(), "00".repeat(32)),
        ],
        "digest mismatch",
    );
    // A source without a resolvable board/tag is refused here too (the service
    // could never verify it either), unless `--swu` names one.
    let anonymous = rig.file("anonymous.img.zck", b"\0ZCK1 fixture bytes");
    rig.file("anonymous.swu", b"delta swu");
    rejected(
        &mut rig,
        &["ota", "install", path_str(&anonymous)],
        "cannot resolve the board/tag",
    );

    rejected(
        &mut rig,
        &["ota", "install", path_str(&mdb_zck), "--component", "xyz"],
        "component",
    );
}

/// A local digest that matches is accepted (the happy half of the check), and
/// a differently named `.zck` takes its board/tag from `--swu`.
#[test]
fn a_matching_digest_and_a_swu_named_identity_are_accepted() {
    use sha2::{Digest, Sha256};

    let mut rig = Rig::new();
    let anonymous = rig.file("anonymous.img.zck", b"\0ZCK1 fixture bytes");
    let (_, swu) = rig.pair("v6", "mdb");
    let digest: String = Sha256::digest(std::fs::read(&anonymous).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let out = rig.cli(&[
        "ota",
        "install",
        &format!("{}#sha256={digest}", anonymous.display()),
        "--swu",
        path_str(&swu),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("OTA Install Accepted"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        rig.queued("scooter:update:mdb"),
        vec![format!(
            "ota-install:{}#sha256={digest}\n{}",
            anonymous.display(),
            swu.display()
        )]
    );
}

/// The flag surface is validated: a missing source and a valueless flag are
/// usage errors.
#[test]
fn usage_errors_do_not_dispatch() {
    let mut rig = Rig::new();
    rejected(&mut rig, &["ota", "install"], "usage");
    rejected(&mut rig, &["ota", "install", "--component"], "usage");
    rejected(&mut rig, &["ota", "check", "--component"], "usage");
    rejected(
        &mut rig,
        &["ota", "check", "--component", "xyz"],
        "mdb, dbc or all",
    );
    rejected(&mut rig, &["ota", "check", "extra"], "unexpected argument");
    rejected(&mut rig, &["ota"], "usage");
}

/// `ota check` (default and `--component all`) queues `check-now` to MDB only
/// because the MDB orchestrates the DBC check; `--component dbc` queues the
/// DBC directly.
#[test]
fn ota_check_dispatches_check_now_to_selected_components() {
    let mut rig = Rig::new();

    let out = rig.cli(&["ota", "check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("OTA Check Queued"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("orchestrated by mdb"),
        "{}",
        stdout(&out)
    );
    assert_eq!(rig.queued("scooter:update:mdb"), vec!["check-now"]);
    assert!(rig.queued("scooter:update:dbc").is_empty());

    let out = rig.cli(&["ota", "check", "--component", "mdb"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(rig.queued("scooter:update:mdb"), vec!["check-now"]);
    assert!(rig.queued("scooter:update:dbc").is_empty());

    let out = rig.cli(&["ota", "check", "--component", "dbc"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(rig.queued("scooter:update:mdb").is_empty());
    assert_eq!(rig.queued("scooter:update:dbc"), vec!["check-now"]);

    let out = rig.cli(&["ota", "check", "--component", "all"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(rig.queued("scooter:update:mdb"), vec!["check-now"]);
    assert!(rig.queued("scooter:update:dbc").is_empty());
}
