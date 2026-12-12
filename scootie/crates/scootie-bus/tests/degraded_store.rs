//! A board whose `/data` partition is absent (or read-only) must still get a
//! bus. The broker seeds schema defaults in memory, binds the socket, and
//! raises `system`/`data-store-unwritable` on the first settings write instead
//! of exiting.
//!
//! `/proc` is the host stand-in for the QEMU condition: a directory that does
//! not exist and cannot be created. Nothing here mocks the broker — the real
//! binary is spawned and a real client talks to it.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

static SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("scootie-degraded-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(socket) {
            Ok(c) => return c,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "connect {}: {e}",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn settle() {
    // The state-ready barrier is set before the socket is bound, so a connected
    // client already sees seeded settings; this only covers the accept race.
    std::thread::sleep(Duration::from_millis(50));
}

struct BrokerProc {
    child: Child,
    dir: PathBuf,
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_board_without_a_settings_store_still_gets_a_bus_and_a_fault() {
    let dir = unique_dir("boot");
    let socket = dir.join("bus.sock");
    let settings_file = PathBuf::from(format!(
        "/proc/scootie-degraded-{}-{}/data/settings.toml",
        std::process::id(),
        SEQ.load(Ordering::Relaxed)
    ));
    let child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let broker = BrokerProc {
        child,
        dir: dir.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {} (it aborted on the missing store)",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    settle();

    let mut client = connect(&socket);
    // Seeded in memory: the capability is ready with the schema defaults.
    let (ready, seeded) = client.status().expect("status");
    assert!(ready, "the settings barrier never opened");
    assert!(seeded > 0, "no settings were seeded");
    let settings = client
        .state_get(StateKey::Settings)
        .expect("settings readable");
    assert!(
        settings.contains_key("scooter.auto-standby-seconds"),
        "factory defaults are not on the bus: {:?}",
        settings.keys().collect::<Vec<_>>()
    );

    // The first accepted write cannot persist: it stays in memory and raises
    // exactly one `system`/`data-store-unwritable` fault.
    client
        .set_subscribe("system:fault")
        .expect("subscribe fault set");
    let changed = client
        .state_push(
            StateKey::Settings,
            &[(
                "scooter.auto-standby-seconds".to_string(),
                Val::Text("1200".to_string()),
            )],
        )
        .expect("the write is still accepted");
    assert_eq!(changed, vec!["scooter.auto-standby-seconds".to_string()]);
    match client.next_notification() {
        Ok(Notification::SetChange { set, member, added }) => {
            assert_eq!(
                (set.as_str(), member.as_str(), added),
                ("system:fault", "data-store-unwritable", true)
            );
        }
        other => panic!("expected the store fault notification, got {other:?}"),
    }
    assert!(
        client
            .set_has("system:fault", "data-store-unwritable")
            .expect("set_has"),
        "the fault is not readable from the set"
    );
    // The broker is still serving after the failure.
    assert!(client.status().expect("status after failure").0);
    drop(broker);
}

/// A store path that exists but cannot be read (here: it is a directory) also
/// degrades instead of aborting: defaults are seeded in memory, the socket is
/// bound, and the fault is already raised at boot.
#[test]
fn an_unreadable_settings_path_degrades_with_the_fault_at_boot() {
    let dir = unique_dir("unreadable");
    let socket = dir.join("bus.sock");
    // The settings path is an existing directory: reading it is EISDIR.
    let settings_dir = dir.join("settings-is-a-dir");
    std::fs::create_dir_all(&settings_dir).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let _broker = BrokerProc {
        child,
        dir: dir.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {} (it aborted on the unreadable store)",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    settle();

    let mut client = connect(&socket);
    let (ready, seeded) = client.status().expect("status");
    assert!(
        ready && seeded > 0,
        "unseeded settings after an unreadable store"
    );
    assert!(
        client
            .set_has("system:fault", "data-store-unwritable")
            .expect("set_has"),
        "an unreadable-but-present store must raise the fault at boot"
    );
    let settings = client
        .state_get(StateKey::Settings)
        .expect("settings readable from memory");
    assert!(settings.contains_key("scooter.auto-standby-seconds"));
}
