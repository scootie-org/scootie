//! Integration tests for [`scootie_bus::StateMirror`] against a real
//! in-process [`Broker`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient, StateMirror, StopHandle, WakePipe};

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
    let stop = StopHandle::new().unwrap();
    let spec = StateMirror::builder()
        .state(StateKey::Vehicle, "state")
        .state(StateKey::Vehicle, "speed")
        .state_all(StateKey::AuxBattery)
        .set("pm:inhibitors")
        .wake(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })
        .build();

    let mirror = StateMirror::start(socket.to_str().unwrap().to_string(), spec, stop.clone());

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

    let stop = StopHandle::new().unwrap();
    let mirror = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .set("faults:active")
        .start(&socket, stop.clone());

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
    let stop = StopHandle::new().unwrap();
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

    // 1. Idle connected mirror: external StopHandle::stop() must wake poll(2)
    //    immediately via eventfd (no manual mirror.stop() required to unblock).
    let stop = StopHandle::new().unwrap();
    let mirror = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .start(&socket, stop.clone());
    assert!(mirror.wait_connected(Duration::from_secs(2)));
    // Give the subscriber thread a moment to settle into wait_readable_or_stop.
    thread::sleep(Duration::from_millis(15));
    let started = Instant::now();
    stop.stop();
    // Join via mirror.stop() after external stop already woke the poll.
    mirror.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "idle StateMirror external StopHandle::stop() took {elapsed:?} (expected instant eventfd wakeup)"
    );

    // 2. Reconnect-backoff mirror (missing socket): StopHandle::stop() wakes immediately.
    let missing = dir.join("does-not-exist.sock");
    let stop2 = StopHandle::new().unwrap();
    let mirror2 = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .start(&missing, stop2.clone());
    // Let it fail connect once and enter reconnect backoff sleep.
    thread::sleep(Duration::from_millis(20));
    let started2 = Instant::now();
    stop2.stop();
    mirror2.stop();
    let elapsed2 = started2.elapsed();
    assert!(
        elapsed2 < Duration::from_millis(50),
        "backoff StateMirror external StopHandle::stop() took {elapsed2:?} (expected instant cvar wakeup)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirror_preserves_typed_vals_and_subset_subscription_falls_through_on_state_get() {
    let dir = unique_dir("typed-subset");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let mut peer = connect_retry(&socket);
    peer.state_push(
        StateKey::Vehicle,
        &[
            ("speed".into(), Val::Int(42)),
            ("ready".into(), Val::Bool(true)),
            ("ratio".into(), Val::Float(1.5)),
            ("mode".into(), Val::Text("parked".into())),
        ],
    )
    .unwrap();
    peer.state_push(
        StateKey::AuxBattery,
        &[
            ("voltage".into(), Val::Int(12500)),
            ("temp".into(), Val::Int(25)),
        ],
    )
    .unwrap();

    // Watch Vehicle in full (`state_all`), and AuxBattery as a field subset (`voltage` only).
    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .state(StateKey::AuxBattery, "voltage")
        .build();
    let mut mc = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .connect(&socket)
        .unwrap();

    assert!(mc.mirror().watches_whole_state(StateKey::Vehicle));
    assert!(mc.mirror().watches_state(StateKey::AuxBattery));
    assert!(!mc.mirror().watches_whole_state(StateKey::AuxBattery));

    // Typed Val variants are preserved in get_hash / state_get / get_val!
    let veh = mc.state_get(StateKey::Vehicle).unwrap();
    assert_eq!(veh.get("speed"), Some(&Val::Int(42)));
    assert_eq!(veh.get("ready"), Some(&Val::Bool(true)));
    assert_eq!(veh.get("ratio"), Some(&Val::Float(1.5)));
    assert_eq!(veh.get("mode"), Some(&Val::Text("parked".into())));
    assert_eq!(
        mc.mirror().get_val(StateKey::Vehicle, "speed"),
        Some(Val::Int(42))
    );
    assert_eq!(
        mc.mirror().get_val(StateKey::Vehicle, "ready"),
        Some(Val::Bool(true))
    );

    // Field-subset subscription MUST fall through to client.state_get so
    // unsubscribed fields (`temp`) are NOT silently missing!
    let aux = mc.state_get(StateKey::AuxBattery).unwrap();
    assert_eq!(aux.get("voltage"), Some(&Val::Int(12500)));
    assert_eq!(aux.get("temp"), Some(&Val::Int(25)));
    // Meanwhile `get_field` on the watched field serves from the mirror.
    assert_eq!(
        mc.get_field(StateKey::AuxBattery, "voltage")
            .unwrap()
            .as_deref(),
        Some("12500")
    );

    mc.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn proactive_state_expiry_evicts_fields_from_mirror_without_client_reads() {
    let dir = unique_dir("proactive-expiry");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let mut peer = connect_retry(&socket);
    peer.state_push(
        StateKey::Trip,
        &[
            ("distance".into(), Val::Int(123)),
            ("active".into(), Val::Bool(true)),
        ],
    )
    .unwrap();

    let stop = StopHandle::new().unwrap();
    let mirror = StateMirror::builder()
        .state_all(StateKey::Trip)
        .start(&socket, stop);
    let gen1 = mirror.wait_change(0, Duration::from_secs(2));
    assert!(gen1 > 0);
    assert_eq!(
        mirror.get_val(StateKey::Trip, "distance"),
        Some(Val::Int(123))
    );

    // Expire the key in 40 ms and issue NO state_get reads at all.
    peer.state_expire(StateKey::Trip, 40).unwrap();

    // The epoll reactor must proactively expire the key and push Val::Absent deltas.
    let gen2 = mirror.wait_change(gen1, Duration::from_secs(2));
    assert!(gen2 > gen1, "mirror never received proactive expiry delta");
    assert!(
        mirror.get_hash(StateKey::Trip).is_empty(),
        "expired fields were not evicted from mirror: {:?}",
        mirror.get_hash(StateKey::Trip)
    );

    mirror.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn late_joiner_immediately_observes_preexisting_state_set_and_queues_on_tick_one() {
    let dir = unique_dir("late-joiner");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    // Populate state, set, and queue BEFORE starting any MirroredClient.
    let mut early = connect_retry(&socket);
    early
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("parked".into())),
                ("speed".into(), Val::Int(7)),
            ],
        )
        .unwrap();
    early.set_add("pm:inhibitors", "early-boot").unwrap();
    early.queue_send("scooter:state", b"unlock").unwrap();
    early.queue_send("scooter:state", b"lock").unwrap();

    // 1. Combined State + Set + Queue late-joiner MirroredClient.
    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .set("pm:inhibitors")
        .queue("scooter:state")
        .queue("scooter:empty")
        .build();
    let mut mc = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .connect(&socket)
        .unwrap();

    // With ZERO subsequent writes, tick 1 immediately observes everything.
    let veh = mc.state_get(StateKey::Vehicle).unwrap();
    assert_eq!(veh.get("state"), Some(&Val::Text("parked".into())));
    assert_eq!(veh.get("speed"), Some(&Val::Int(7)));
    assert_eq!(mc.set_all("pm:inhibitors").unwrap(), vec!["early-boot"]);

    let dirty_queues = mc.take_dirty_queues();
    assert!(
        dirty_queues.contains("scooter:state"),
        "late-joiner missed pre-existing queue: {dirty_queues:?}"
    );
    assert!(!dirty_queues.contains("scooter:empty"));
    assert_eq!(
        mc.queue_try_receive("scooter:state").unwrap(),
        Some(b"unlock".to_vec())
    );
    assert_eq!(
        mc.queue_try_receive("scooter:state").unwrap(),
        Some(b"lock".to_vec())
    );
    assert_eq!(mc.queue_try_receive("scooter:state").unwrap(), None);
    assert!(mc.take_dirty_queues().is_empty());

    // 2. Queue-only MirroredClient (zero state keys, zero sets) starting after queue_send.
    early.queue_send("scooter:ring", b"rgb:green").unwrap();
    let q_only_spec = StateMirror::builder().queue("scooter:ring").build();
    let mut q_mc = MirroredClient::builder(q_only_spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .connect(&socket)
        .unwrap();
    assert!(
        q_mc.take_dirty_queues().contains("scooter:ring"),
        "queue-only late-joiner missed pre-existing queue message"
    );
    assert_eq!(
        q_mc.queue_try_receive("scooter:ring").unwrap(),
        Some(b"rgb:green".to_vec())
    );

    // 3. ServeCached before initial seed completes (generation == 0) must fall
    //    back to live client instead of returning an empty map/set!
    let unseeded_stop = StopHandle::new().unwrap();
    unseeded_stop.stop(); // Prevent mirror thread from seeding at all (generation stays 0).
    let unseeded_mirror = Arc::new(StateMirror::start(
        &socket,
        StateMirror::builder()
            .state_all(StateKey::Vehicle)
            .set("pm:inhibitors")
            .build(),
        unseeded_stop,
    ));
    assert_eq!(unseeded_mirror.generation(), 0);
    let mut unseeded_mc = MirroredClient::from_parts(
        connect_retry(&socket),
        unseeded_mirror,
        DisconnectPolicy::ServeCached,
    );
    assert_eq!(
        unseeded_mc
            .state_get(StateKey::Vehicle)
            .unwrap()
            .get("speed"),
        Some(&Val::Int(7)),
        "ServeCached with generation == 0 returned empty map instead of falling back"
    );
    assert_eq!(
        unseeded_mc.set_all("pm:inhibitors").unwrap(),
        vec!["early-boot"],
        "ServeCached with generation == 0 returned empty set instead of falling back"
    );

    mc.stop();
    q_mc.stop();
    unseeded_mc.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sync_own_writes_waits_for_pushed_field_despite_unrelated_notification_noise() {
    let dir = unique_dir("sync-noise");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .state_all(StateKey::AuxBattery)
        .build();
    let mut mc = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .sync_own_writes(Duration::from_secs(2))
        .connect(&socket)
        .unwrap();

    // Spam unrelated AuxBattery notifications from another thread while pushing
    // Vehicle.state repeatedly; every state_push must observe its own value in
    // the mirror immediately upon return.
    let stop_spam = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spam_flag = Arc::clone(&stop_spam);
    let spam_sock = socket.clone();
    let spammer = thread::spawn(move || {
        let mut peer = connect_retry(&spam_sock);
        let mut n = 0i64;
        while !spam_flag.load(Ordering::Relaxed) {
            n += 1;
            let _ = peer.state_push(StateKey::AuxBattery, &[("voltage".into(), Val::Int(n))]);
        }
    });

    for step in 1..=25 {
        let val = format!("mode-{step}");
        mc.state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text(val.clone()))],
        )
        .unwrap();
        assert_eq!(
            mc.get_field(StateKey::Vehicle, "state").unwrap().as_deref(),
            Some(val.as_str()),
            "sync_own_writes returned before step {step} landed in mirror"
        );
    }

    stop_spam.store(true, Ordering::Relaxed);
    spammer.join().unwrap();
    mc.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mirror_exits_promptly_when_stop_fd_wakes_without_is_stopped() {
    let dir = unique_dir("stop-fd-break");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let stop = StopHandle::new().unwrap();
    let mirror = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .start(&socket, stop.clone());
    assert!(mirror.wait_connected(Duration::from_secs(2)));
    thread::sleep(Duration::from_millis(15));

    // Write directly to stop.raw_fd() WITHOUT calling stop.stop() to exercise
    // the `Ok(None) => break 'run` defense-in-depth exit path.
    let one: u64 = 1;
    // SAFETY: writing an 8-byte u64 counter increment to a valid eventfd.
    let rc = unsafe { libc::write(stop.raw_fd(), (&one as *const u64).cast(), 8) };
    assert_eq!(rc, 8);

    // The mirror thread must exit cleanly (marking connected = false) without
    // spinning into a reconnect loop.
    let deadline = Instant::now() + Duration::from_secs(1);
    while mirror.is_connected() {
        assert!(
            Instant::now() < deadline,
            "StateMirror did not exit after stop_fd wakeup"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!stop.is_stopped());

    mirror.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wake_waiters_unblocks_wait_change_without_advancing_generation() {
    let dir = unique_dir("wake-waiters");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let stop = StopHandle::new().unwrap();
    let mirror = Arc::new(
        StateMirror::builder()
            .state_all(StateKey::Vehicle)
            .start(&socket, stop),
    );
    assert!(mirror.wait_connected(Duration::from_secs(2)));
    let gen0 = mirror.generation();

    let waker = Arc::clone(&mirror);
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        waker.wake_waiters();
    });

    let started = Instant::now();
    let observed = mirror.wait_change(gen0, Duration::from_secs(5));
    let elapsed = started.elapsed();
    assert_eq!(observed, gen0, "wake_waiters must not mutate generation");
    assert!(
        elapsed < Duration::from_millis(500),
        "wait_change did not wake promptly on wake_waiters(): {elapsed:?}"
    );

    t.join().unwrap();
    mirror.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_all_fresh_reads_live_broker_when_mirror_is_cached() {
    use scootie_bus::SetBus;

    let dir = unique_dir("set-all-fresh");
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let _broker = spawn_broker(&socket, &settings);

    let mut peer = connect_retry(&socket);
    peer.set_add("pm:inhibitors", "initial").unwrap();

    let spec = StateMirror::builder().set("pm:inhibitors").build();
    let mut mc = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::ServeCached)
        .connect(&socket)
        .unwrap();
    assert_eq!(mc.set_all("pm:inhibitors").unwrap(), vec!["initial"]);

    // Stop the mirror so cached set_all serves the stale snapshot, then mutate
    // the broker set directly and verify SetBus::set_all_fresh reads live state.
    mc.stop();
    peer.set_add("pm:inhibitors", "fresh-member").unwrap();

    assert_eq!(mc.set_all("pm:inhibitors").unwrap(), vec!["initial"]);
    assert_eq!(
        SetBus::set_all_fresh(&mut mc, "pm:inhibitors").unwrap(),
        vec!["fresh-member", "initial"]
    );

    let _ = std::fs::remove_dir_all(&dir);
}
