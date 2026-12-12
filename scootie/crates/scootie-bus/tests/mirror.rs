//! Integration tests for [`scootie_bus::StateMirror`] against a real
//! in-process [`Broker`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StateMirror;

static SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-mirror-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_broker(socket: &Path, settings_file: &Path) -> Arc<Broker> {
    let broker = Arc::new(Broker::new(Schema::load(), settings_file.to_path_buf()));
    broker.seed_settings().unwrap();
    let listener = broker::bind(socket).unwrap();
    let b = Arc::clone(&broker);
    thread::spawn(move || {
        let _ = broker::serve(b, listener);
    });
    broker
}

fn connect_retry(socket: &Path) -> Client {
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
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

#[test]
fn mirror_seeds_initial_state_and_tracks_state_and_set_push_updates() {
    let dir = unique_dir("push");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    // Seed values BEFORE starting the mirror to test initial snapshot seeding.
    let mut writer = connect_retry(&socket);
    writer
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("parked".into())),
                ("speed".into(), Val::Int(0)),
                ("ignored".into(), Val::Text("x".into())),
            ],
        )
        .unwrap();
    writer
        .state_push(StateKey::AuxBattery, &[("voltage".into(), Val::Int(12400))])
        .unwrap();
    writer.set_add("pm:inhibitors", "modem").unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let stop = Arc::new(AtomicBool::new(false));
    let spec = StateMirror::builder()
        .state(StateKey::Vehicle, "state")
        .state(StateKey::Vehicle, "speed")
        .state_all(StateKey::AuxBattery)
        .set("pm:inhibitors")
        .wake(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })
        .build();

    let mirror = StateMirror::start(
        socket.to_str().unwrap().to_string(),
        spec,
        Arc::clone(&stop),
    );

    // Wait for initial seed.
    let gen1 = mirror.wait_change(0, Duration::from_secs(3));
    assert!(gen1 > 0, "mirror never completed initial seed");
    assert!(mirror.is_connected());
    assert!(wakes.load(Ordering::SeqCst) >= 1);

    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "state").as_deref(),
        Some("parked")
    );
    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "speed").as_deref(),
        Some("0")
    );
    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "ignored"),
        None,
        "unsubscribed field must not appear in filtered state mirror"
    );
    assert_eq!(
        mirror.get_state(StateKey::AuxBattery),
        BTreeMap::from([("voltage".into(), "12400".into())])
    );
    assert!(mirror.has_set_member("pm:inhibitors", "modem"));
    assert_eq!(
        mirror.get_set("pm:inhibitors"),
        BTreeSet::from(["modem".into()])
    );

    let (dirty_states, dirty_sets) = mirror.take_dirty();
    assert!(dirty_states.contains(&StateKey::Vehicle));
    assert!(dirty_states.contains(&StateKey::AuxBattery));
    assert!(dirty_sets.contains("pm:inhibitors"));
    assert_eq!(mirror.take_dirty(), (BTreeSet::new(), BTreeSet::new()));

    // Push a state update and verify wait_change wakes promptly.
    writer
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("ready".into()))],
        )
        .unwrap();
    let gen2 = mirror.wait_change(gen1, Duration::from_secs(3));
    assert!(gen2 > gen1);
    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "state").as_deref(),
        Some("ready")
    );
    let (dirty_states, dirty_sets) = mirror.take_dirty();
    assert_eq!(dirty_states, BTreeSet::from([StateKey::Vehicle]));
    assert!(dirty_sets.is_empty());

    // Delete a field via Val::Absent (`state_del`) and verify it disappears.
    writer
        .state_push(StateKey::AuxBattery, &[("voltage".into(), Val::Absent)])
        .unwrap();
    let gen3 = mirror.wait_change(gen2, Duration::from_secs(3));
    assert!(gen3 > gen2);
    assert_eq!(mirror.get_field(StateKey::AuxBattery, "voltage"), None);
    assert!(mirror.get_state(StateKey::AuxBattery).is_empty());

    // Push set_add and set_remove updates.
    writer.set_add("pm:inhibitors", "ota").unwrap();
    let gen4 = mirror.wait_change(gen3, Duration::from_secs(3));
    assert!(gen4 > gen3);
    assert!(mirror.has_set_member("pm:inhibitors", "ota"));
    assert_eq!(
        mirror.get_set("pm:inhibitors"),
        BTreeSet::from(["modem".into(), "ota".into()])
    );

    writer.set_remove("pm:inhibitors", "modem").unwrap();
    let gen5 = mirror.wait_change(gen4, Duration::from_secs(3));
    assert!(gen5 > gen4);
    assert!(!mirror.has_set_member("pm:inhibitors", "modem"));
    assert!(mirror.has_set_member("pm:inhibitors", "ota"));
    let (_, dirty_sets) = mirror.take_dirty();
    assert_eq!(dirty_sets, BTreeSet::from(["pm:inhibitors".into()]));

    // Unsubscribed field change must not advance generation.
    writer
        .state_push(
            StateKey::Vehicle,
            &[("ignored".into(), Val::Text("y".into()))],
        )
        .unwrap();
    let gen_after_ignored = mirror.wait_change(gen5, Duration::from_millis(120));
    assert_eq!(gen_after_ignored, gen5);

    mirror.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirror_reseeds_cleanly_after_broker_restart() {
    use std::process::{Command, Stdio};

    let dir = unique_dir("reconnect");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();

    let spawn_proc = || {
        let child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
            .arg("--socket")
            .arg(&socket)
            .arg("--settings-file")
            .arg(&settings)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scootie-broker");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            assert!(Instant::now() < deadline, "broker never bound socket");
            thread::sleep(Duration::from_millis(15));
        }
        child
    };

    let mut broker1 = spawn_proc();
    let mut writer1 = connect_retry(&socket);
    writer1
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("old-state".into())),
                ("ephemeral".into(), Val::Text("gone-after-restart".into())),
            ],
        )
        .unwrap();
    writer1.set_add("faults:active", "old-fault").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let mirror = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .set("faults:active")
        .start(&socket, Arc::clone(&stop));

    let gen1 = mirror.wait_change(0, Duration::from_secs(3));
    assert!(gen1 > 0);
    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "state").as_deref(),
        Some("old-state")
    );
    assert_eq!(
        mirror.get_field(StateKey::Vehicle, "ephemeral").as_deref(),
        Some("gone-after-restart")
    );
    assert!(mirror.has_set_member("faults:active", "old-fault"));

    // Kill broker1 and bring up broker2 with fresh state on the same socket.
    drop(writer1);
    let _ = broker1.kill();
    let _ = broker1.wait();
    let _ = std::fs::remove_file(&socket);

    let mut broker2 = spawn_proc();
    let mut writer2 = connect_retry(&socket);
    writer2
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("new-state".into()))],
        )
        .unwrap();
    writer2.set_add("faults:active", "new-fault").unwrap();

    // Wait until the mirror reconnects and observes the re-seeded state.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if mirror.get_field(StateKey::Vehicle, "state").as_deref() == Some("new-state")
            && mirror.has_set_member("faults:active", "new-fault")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mirror did not re-seed after broker restart: state={:?}, set={:?}",
            mirror.get_state(StateKey::Vehicle),
            mirror.get_set("faults:active"),
        );
        let cur = mirror.generation();
        mirror.wait_change(cur, Duration::from_millis(100));
    }

    // Stale fields and set members from before restart must be cleared on re-seed.
    assert_eq!(mirror.get_field(StateKey::Vehicle, "ephemeral"), None);
    assert!(!mirror.has_set_member("faults:active", "old-fault"));

    mirror.stop();
    let _ = broker2.kill();
    let _ = broker2.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
