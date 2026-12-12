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
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient, StateMirror, WakePipe};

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

#[test]
fn mirrored_client_disconnect_policies_fail_closed_fallback_and_serve_cached() {
    let dir = unique_dir("policies");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let mut peer = connect_retry(&socket);
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::AuxBattery,
        &[("voltage".into(), Val::Text("12500".into()))],
    )
    .unwrap();
    peer.set_add("pm:inhibitors", "modem").unwrap();
    peer.set_add("other:set", "x").unwrap();

    let make_spec = || {
        StateMirror::builder()
            .state_all(StateKey::Vehicle)
            .set("pm:inhibitors")
            .build()
    };

    let mut fail_closed = MirroredClient::builder(make_spec())
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .connect(&socket)
        .unwrap();
    let mut fallback = MirroredClient::builder(make_spec())
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .connect(&socket)
        .unwrap();
    let mut cached = MirroredClient::builder(make_spec())
        .disconnect_policy(DisconnectPolicy::ServeCached)
        .connect(&socket)
        .unwrap();

    // While connected, all three serve watched reads from the mirror.
    for mc in [&mut fail_closed, &mut fallback, &mut cached] {
        assert!(mc.is_mirror_connected());
        assert!(mc.mirror().watches_state(StateKey::Vehicle));
        assert!(!mc.mirror().watches_state(StateKey::AuxBattery));
        assert!(mc.mirror().watches_set("pm:inhibitors"));
        assert!(!mc.mirror().watches_set("other:set"));
        assert_eq!(
            mc.get_field(StateKey::Vehicle, "state").unwrap().as_deref(),
            Some("parked")
        );
        assert_eq!(
            mc.state_get(StateKey::Vehicle).unwrap().get("state"),
            Some(&Val::Text("parked".into()))
        );
        assert!(mc.set_has("pm:inhibitors", "modem").unwrap());
        assert_eq!(mc.set_all("pm:inhibitors").unwrap(), vec!["modem"]);
        // Unwatched keys and sets go straight to the underlying client.
        assert_eq!(
            mc.get_field(StateKey::AuxBattery, "voltage")
                .unwrap()
                .as_deref(),
            Some("12500")
        );
        assert!(mc.set_has("other:set", "x").unwrap());
    }

    // Disconnect all three mirrors while keeping their underlying Clients alive.
    fail_closed.stop();
    fallback.stop();
    cached.stop();
    assert!(!fail_closed.is_mirror_connected());
    assert!(!fallback.is_mirror_connected());
    assert!(!cached.is_mirror_connected());

    // Mutate broker state while the mirrors are disconnected.
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("driving".into()))],
    )
    .unwrap();
    peer.set_add("pm:inhibitors", "ota").unwrap();

    // 1. FailClosed rejects watched reads with BusError::Disconnected, while
    //    state_get_fresh and unwatched reads still succeed.
    assert!(matches!(
        fail_closed.state_get(StateKey::Vehicle),
        Err(BusError::Disconnected(_))
    ));
    assert!(matches!(
        fail_closed.get_field(StateKey::Vehicle, "state"),
        Err(BusError::Disconnected(_))
    ));
    assert!(matches!(
        fail_closed.set_all("pm:inhibitors"),
        Err(BusError::Disconnected(_))
    ));
    assert!(matches!(
        fail_closed.set_has("pm:inhibitors", "modem"),
        Err(BusError::Disconnected(_))
    ));
    assert_eq!(
        fail_closed
            .state_get_fresh(StateKey::Vehicle)
            .unwrap()
            .get("state"),
        Some(&Val::Text("driving".into()))
    );
    assert_eq!(
        fail_closed
            .get_field(StateKey::AuxBattery, "voltage")
            .unwrap()
            .as_deref(),
        Some("12500")
    );

    // 2. FallbackToClient falls back to direct broker RPCs and observes fresh state.
    assert_eq!(
        fallback.state_get(StateKey::Vehicle).unwrap().get("state"),
        Some(&Val::Text("driving".into()))
    );
    assert_eq!(
        fallback
            .get_field(StateKey::Vehicle, "state")
            .unwrap()
            .as_deref(),
        Some("driving")
    );
    assert!(fallback.set_has("pm:inhibitors", "ota").unwrap());
    let mut fallback_members = fallback.set_all("pm:inhibitors").unwrap();
    fallback_members.sort();
    assert_eq!(fallback_members, vec!["modem", "ota"]);

    // 3. ServeCached returns the pre-disconnect cached snapshot.
    assert_eq!(
        cached.state_get(StateKey::Vehicle).unwrap().get("state"),
        Some(&Val::Text("parked".into()))
    );
    assert_eq!(
        cached
            .get_field(StateKey::Vehicle, "state")
            .unwrap()
            .as_deref(),
        Some("parked")
    );
    assert!(cached.set_has("pm:inhibitors", "modem").unwrap());
    assert!(!cached.set_has("pm:inhibitors", "ota").unwrap());
    assert_eq!(cached.set_all("pm:inhibitors").unwrap(), vec!["modem"]);

    // Verify from_parts works cleanly too.
    let raw_client = connect_retry(&socket);
    let stop = Arc::new(AtomicBool::new(false));
    let shared_mirror = Arc::new(StateMirror::start(&socket, make_spec(), stop));
    assert!(shared_mirror.wait_connected(Duration::from_secs(2)));
    let mut assembled = MirroredClient::from_parts(
        raw_client,
        Arc::clone(&shared_mirror),
        DisconnectPolicy::FailClosed,
    );
    assert_eq!(
        assembled
            .get_field(StateKey::Vehicle, "state")
            .unwrap()
            .as_deref(),
        Some("driving")
    );
    assembled.stop();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirrored_client_sync_own_writes_and_wake_pipe() {
    let dir = unique_dir("sync-wake");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let wake_pipe = WakePipe::new().expect("create WakePipe");
    let poll_readable = |fd: i32, timeout_ms: i32| -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    };

    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .set("pm:inhibitors")
        .build();
    let mut mc = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .sync_own_writes(Duration::from_millis(500))
        .wake(wake_pipe.wake_callback())
        .connect(&socket)
        .unwrap();

    // Initial seed must have signaled the WakePipe.
    assert!(
        poll_readable(wake_pipe.raw_fd(), 100),
        "WakePipe was not signaled on initial seed"
    );
    wake_pipe.drain();
    assert!(
        !poll_readable(wake_pipe.raw_fd(), 0),
        "WakePipe remained readable after drain()"
    );

    // sync_own_writes guarantees our own state_push is immediately reflected in the mirror.
    let changed = mc
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("ready".into()))],
        )
        .unwrap();
    assert_eq!(changed, vec!["state"]);
    assert_eq!(
        mc.get_field(StateKey::Vehicle, "state").unwrap().as_deref(),
        Some("ready"),
        "sync_own_writes did not wait for mirror update"
    );
    assert!(
        poll_readable(wake_pipe.raw_fd(), 100),
        "WakePipe was not signaled on state_push delta"
    );
    wake_pipe.drain();
    assert!(!poll_readable(wake_pipe.raw_fd(), 0));

    // A peer update also signals WakePipe promptly.
    let mut peer = connect_retry(&socket);
    peer.set_add("pm:inhibitors", "charging").unwrap();
    assert!(
        poll_readable(wake_pipe.raw_fd(), 500),
        "WakePipe did not wake on peer set_add"
    );
    wake_pipe.drain();
    assert!(mc.set_has("pm:inhibitors", "charging").unwrap());

    // Drop MirroredClient before WakePipe so mirror thread exits while read_fd is open.
    drop(mc);
    drop(wake_pipe);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn state_mirror_stop_fd_exits_immediately_while_idle_or_backing_off() {
    let dir = unique_dir("instant-stop");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    // 1. Idle connected mirror: stop() must wake poll(2) immediately via stop_fd
    //    (nowhere near the old 100 ms IDLE_POLL_SLICE).
    let stop = Arc::new(AtomicBool::new(false));
    let mirror = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .start(&socket, stop);
    assert!(mirror.wait_connected(Duration::from_secs(2)));
    // Give the subscriber thread a moment to settle into wait_readable_or_stop.
    thread::sleep(Duration::from_millis(15));
    let started = Instant::now();
    mirror.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "idle StateMirror::stop() took {elapsed:?} (expected instant eventfd wakeup)"
    );

    // 2. Reconnect-backoff mirror (missing socket): stop() must wake cvar immediately.
    let missing = dir.join("does-not-exist.sock");
    let stop2 = Arc::new(AtomicBool::new(false));
    let mirror2 = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .start(&missing, stop2);
    // Let it fail connect once and enter reconnect backoff sleep.
    thread::sleep(Duration::from_millis(20));
    let started2 = Instant::now();
    mirror2.stop();
    let elapsed2 = started2.elapsed();
    assert!(
        elapsed2 < Duration::from_millis(50),
        "backoff StateMirror::stop() took {elapsed2:?} (expected instant cvar wakeup)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
