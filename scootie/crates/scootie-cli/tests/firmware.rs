//! `scootie-cli firmware ...` — the force-install acceptance tests.
//!
//! A named `.zip` is validated locally, resolved to an absolute path and
//! queued verbatim as `firmware-update-file:<path>` on `scooter:bluetooth`.
//! An unusable path is refused with a non-zero exit and a readable reason, and
//! nothing is queued.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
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
            "cli-firmware-{}-{}",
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

    fn queued(&mut self, queue: &str) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Some(payload)) = self.client.queue_receive(queue, 1) {
            out.push(String::from_utf8_lossy(&payload).into_owned());
        }
        out
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

// ------------------------------------------------------------------ accepted

/// The named zip is queued as its absolute path, with no version logic.
#[test]
fn force_install_queues_the_absolute_zip_path() {
    let mut rig = Rig::new();
    let zip = rig.file("nrf-fw-app-v2.zip", b"zip fixture");

    let out = rig.cli(&["firmware", "force-install", path_str(&zip)]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Firmware Force-Install Accepted"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("no version comparison"),
        "{}",
        stdout(&out)
    );
    let absolute = zip.canonicalize().unwrap();
    assert_eq!(
        rig.queued("scooter:bluetooth"),
        vec![format!("firmware-update-file:{}", absolute.display())]
    );
}

/// A relative path resolves to an absolute payload.
#[test]
fn a_relative_path_is_queued_absolute() {
    use std::process::Command as StdCommand;
    let mut rig = Rig::new();
    let zip = rig.file("picked.zip", b"zip fixture");

    let out = StdCommand::new(env!("CARGO_BIN_EXE_scootie-cli"))
        .arg("--socket")
        .arg(rig.dir.join("bus.sock"))
        .args(["firmware", "force-install", "picked.zip"])
        .current_dir(&rig.dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        rig.queued("scooter:bluetooth"),
        vec![format!(
            "firmware-update-file:{}",
            zip.canonicalize().unwrap().display()
        )]
    );
}

#[test]
fn update_queues_the_force_command() {
    let mut rig = Rig::new();
    let out = rig.cli(&["firmware", "update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("no version comparison"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        rig.queued("scooter:bluetooth"),
        vec!["firmware-update".to_string()]
    );
}

#[test]
fn status_prints_the_published_update_state() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Ble,
            &[(
                "firmware-update-status".into(),
                Val::Text("failed:file".into()),
            )],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::System,
            &[("nrf-fw-version".into(), Val::Text("v2.1.0".into()))],
        )
        .unwrap();

    let out = rig.cli(&["firmware", "status"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("failed:file"), "{text}");
    assert!(text.contains("v2.1.0"), "{text}");

    let json_out = rig.cli(&["firmware", "status", "--json"]);
    assert!(json_out.status.success(), "{}", stderr(&json_out));
    let parsed: serde_json::Value = serde_json::from_str(&stdout(&json_out)).unwrap();
    assert_eq!(parsed["nrf_version"], "v2.1.0");
    assert_eq!(parsed["update_status"], "failed:file");
}

// ------------------------------------------------------------------ refused

#[test]
fn unusable_paths_exit_non_zero_and_queue_nothing() {
    let mut rig = Rig::new();
    let missing = rig.dir.join("absent.zip");
    let wrong = rig.file("image.img", b"bytes");
    let dir = rig.dir.join("folder.zip");
    std::fs::create_dir_all(&dir).unwrap();

    for (args, reason) in [
        (
            vec!["firmware", "force-install", path_str(&missing)],
            "no such file",
        ),
        (
            vec!["firmware", "force-install", path_str(&wrong)],
            "expected .zip",
        ),
        (
            vec!["firmware", "force-install", path_str(&dir)],
            "not a regular file",
        ),
        (vec!["firmware", "force-install", ""], "must not be empty"),
        (vec!["firmware", "force-install"], "exactly one <path>"),
    ] {
        let out = rig.cli(&args);
        assert!(!out.status.success(), "accepted {args:?}");
        assert!(
            stderr(&out).contains(reason),
            "{:?}: {}",
            args,
            stderr(&out)
        );
    }
    assert!(rig.queued("scooter:bluetooth").is_empty());
}
