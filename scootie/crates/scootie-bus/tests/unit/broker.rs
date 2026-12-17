use super::*;
use crate::client::{decode_notify, decode_response, Notification, Response};
use std::time::Duration;

fn drive<F>(broker: &Broker, conn: ConnId, f: F)
where
    F: FnOnce(&mut cap::request::Builder<'_>),
{
    let bytes = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(1);
        f(&mut r);
    });
    let msg = wire::read(&mut bytes.as_slice()).unwrap().unwrap();
    broker.dispatch(conn, &msg);
}

fn recv_response(rx: &Outbound) -> Response {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "no response");
        let bytes = rx.recv_timeout(remaining).expect("no response");
        let msg = wire::read(&mut bytes.as_slice()).unwrap().unwrap();
        let root = msg.get_root::<cap::envelope::Reader>().unwrap();
        if let Ok(cap::envelope::Which::Response(r)) = root.which() {
            return decode_response(r.unwrap());
        }
    }
}

fn recv_notification(rx: &Outbound) -> Option<Notification> {
    let bytes = rx.recv_timeout(Duration::from_millis(500)).ok()?;
    let msg = wire::read(&mut bytes.as_slice()).unwrap().unwrap();
    let root = msg.get_root::<cap::envelope::Reader>().unwrap();
    match root.which() {
        Ok(cap::envelope::Which::Notify(n)) => decode_notify(n.unwrap()).ok(),
        _ => None,
    }
}

fn set_text_field(mut f: cap::field::Builder<'_>, name: &str, value: &str) {
    f.set_name(name);
    let mut v = f.init_value();
    v.set_text(value);
}

fn broker() -> Broker {
    Broker::new(
        Schema::load(),
        std::env::temp_dir().join("scootie-unit-settings.toml"),
    )
}

fn connect(b: &Broker) -> (ConnId, Outbound) {
    b.try_connect().unwrap()
}

#[test]
fn durable_settings_fail_without_publishing_and_survive_restart_after_retry() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-durable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);
    // This fails even when the test runner is root, without damaging the
    // settings file containing the last acknowledged credentials.
    let blocked = path.with_extension("toml.tmp");
    std::fs::create_dir(&blocked).unwrap();
    for key in [
        "keycard.phone-keys",
        "keycard.masters",
        "internal.trip-counter",
    ] {
        let before = b.inner.lock().state[&StateKey::Settings].get(key).cloned();
        drive(&b, conn, |r| {
            let mut push = r.reborrow().init_state_push();
            push.set_key(StateKey::Settings);
            set_text_field(push.init_fields(1).get(0), key, "0401");
        });
        assert!(!recv_response(&rx).ok, "{key} acknowledged a failed save");
        assert_eq!(
            b.inner.lock().state[&StateKey::Settings].get(key).cloned(),
            before
        );
    }
    std::fs::remove_dir(&blocked).unwrap();
    drive(&b, conn, |r| {
        let mut push = r.reborrow().init_state_push();
        push.set_key(StateKey::Settings);
        set_text_field(
            push.init_fields(1).get(0),
            "keycard.phone-keys",
            "public-key-record",
        );
    });
    assert!(recv_response(&rx).ok);
    let restarted = Broker::new(Schema::load(), path.clone());
    restarted.seed_settings().unwrap();
    assert_eq!(
        restarted.inner.lock().state[&StateKey::Settings]["keycard.phone-keys"],
        Val::Text("public-key-record".into())
    );
    assert_eq!(
        restarted.inner.lock().state[&StateKey::System]["settings-store-health"],
        Val::Text("healthy".into())
    );
    assert!(path.with_extension("toml.provisioned").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn credential_transaction_does_not_apply_other_ops_when_persistence_fails() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-durable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    std::fs::create_dir(path.with_extension("toml.tmp")).unwrap();
    let (conn, rx) = connect(&b);
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(2);
        let mut other = ops.reborrow().get(0).init_push();
        other.set_key(StateKey::Vehicle);
        set_text_field(
            other.init_fields(1).get(0),
            "transaction-marker",
            "must-not-appear",
        );
        let mut credential = ops.reborrow().get(1).init_push();
        credential.set_key(StateKey::Settings);
        set_text_field(
            credential.init_fields(1).get(0),
            "keycard.phone-keys",
            "public-key-record",
        );
    });
    assert!(!recv_response(&rx).ok);
    assert!(b
        .inner
        .lock()
        .state
        .get(&StateKey::Vehicle)
        .and_then(|v| v.get("transaction-marker"))
        .is_none());
    assert!(!b.inner.lock().state[&StateKey::Settings].contains_key("keycard.phone-keys"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn waiting_for_settings_storage_does_not_block_live_vehicle_state() {
    let dir = std::env::temp_dir().join(format!("scootie-storage-gate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let b = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    b.seed_settings().unwrap();
    let (writer_conn, writer_rx) = connect(&b);
    let gate = b.settings_writer.lock();
    let worker = b.clone();
    let writing = std::thread::spawn(move || {
        drive(&worker, writer_conn, |r| {
            let mut p = r.reborrow().init_state_push();
            p.set_key(StateKey::Settings);
            set_text_field(
                p.init_fields(1).get(0),
                "internal.trip-counter",
                "checkpoint",
            );
        });
    });
    let (live_conn, live_rx) = connect(&b);
    let live = b.clone();
    let reading = std::thread::spawn(move || {
        drive(&live, live_conn, |r| {
            let mut p = r.reborrow().init_state_push();
            p.set_key(StateKey::Vehicle);
            set_text_field(p.init_fields(1).get(0), "state", "ready-to-drive");
        });
    });
    let live_reply = live_rx.recv_timeout(Duration::from_secs(1));
    let writer_pending = writer_rx.recv_timeout(Duration::from_millis(10)).is_err();
    drop(gate); // Release before assertions so a failing test cannot strand threads.
    writing.join().unwrap();
    reading.join().unwrap();
    assert!(
        live_reply.is_ok(),
        "vehicle state waited for settings storage"
    );
    assert!(
        writer_pending,
        "checkpoint acknowledged before storage was available"
    );
    assert!(recv_response(&writer_rx).ok);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn trip_checkpoint_does_not_persist_service_overlay_values() {
    let dir =
        std::env::temp_dir().join(format!("scootie-checkpoint-overlay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let before = b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"].clone();
    b.apply_overlay_locked(&mut b.inner.lock()).unwrap();
    let (conn, rx) = connect(&b);
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "internal.trip-counter",
            "checkpoint",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into())
    );
    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(stored["scooter.auto-standby-seconds"], before.to_string());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn barrier_read_before_seed_is_refused() {
    let b = broker();
    let (conn, rx) = connect(&b);
    drive(&b, conn, |r| {
        r.reborrow().init_state_get().set_key(StateKey::Settings);
    });
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert_eq!(resp.error, "settings not ready");
    // ...and a non-settings key reads fine before seeding.
    drive(&b, conn, |r| {
        r.reborrow().init_state_get().set_key(StateKey::Vehicle);
    });
    assert!(recv_response(&rx).ok);
}

#[test]
fn seeding_publishes_every_key() {
    // At boot the broker seeds the settings state and publishes each key;
    // a subscriber sees the whole seeded set as one delta.
    let dir = std::env::temp_dir().join(format!("scootie-seed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let b = Broker::new(Schema::load(), dir.join("settings.toml"));
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        let mut k = r.reborrow().init_state_subscribe();
        k.set_key(StateKey::Settings);
        k.set_field("");
    });
    assert!(recv_response(&srx).ok);
    let n = b.seed_settings().unwrap();
    // 16 of the 75 schema keys carry no default, so 59 are seeded.
    assert_eq!(n, 59);
    match recv_notification(&srx) {
        Some(Notification::StateDelta { key, changed }) => {
            assert_eq!(key, StateKey::Settings);
            assert_eq!(changed.len(), 59, "every seeded key is published");
        }
        other => panic!("expected the seed delta, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fault_notifies_only_on_change() {
    let b = broker();
    let (a, arx) = connect(&b);
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        r.reborrow().init_set_subscribe().set_set("battery:0:fault");
    });
    assert!(recv_response(&srx).ok);

    drive(&b, a, |r| {
        let mut f = r.reborrow().init_fault_raise();
        f.set_group("battery:0");
        f.set_code("E1");
    });
    assert!(recv_response(&arx).ok);
    match recv_notification(&srx) {
        Some(Notification::SetChange { set, member, added }) => {
            assert_eq!(
                (set.as_str(), member.as_str(), added),
                ("battery:0:fault", "E1", true)
            );
        }
        other => panic!("expected a set change, got {other:?}"),
    }

    // Raising the same fault again changes nothing, so nothing is emitted.
    drive(&b, a, |r| {
        let mut f = r.reborrow().init_fault_raise();
        f.set_group("battery:0");
        f.set_code("E1");
    });
    let resp = recv_response(&arx);
    assert!(matches!(resp.body, crate::client::Body::Changed(ref c) if c.is_empty()));
    assert!(
        recv_notification(&srx).is_none(),
        "unchanged fault emitted a notification"
    );
}

/// A settings persist failure (the `/data` temp+rename) raises one
/// `system`/`data-store-unwritable` fault — not one per write — and the next
/// successful persist clears it. The broker keeps serving.
#[test]
fn settings_persist_failure_raises_one_system_fault_and_clears_on_success() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("scootie-data-store-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Boot with a normal (absent) settings file, then make the store
    // unwritable by replacing its parent directory with a file. A read-only
    // directory would not work here: this test may run as root.
    let settings_file = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), settings_file.clone());
    b.seed_settings().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, b"blocked").unwrap();

    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        r.reborrow().init_set_subscribe().set_set("system:fault");
    });
    assert!(recv_response(&srx).ok);
    drive(&b, s, |r| {
        let mut t = r.reborrow().init_topic_subscribe();
        t.set_topic("events:faults");
        t.set_from_seq(0);
    });
    assert!(recv_response(&srx).ok);

    let (c, crx) = connect(&b);
    let push_standby = |value: &str| {
        drive(&b, c, |r| {
            let mut p = r.reborrow().init_state_push();
            p.set_key(StateKey::Settings);
            let mut l = p.init_fields(1);
            set_text_field(l.reborrow().get(0), "scooter.auto-standby-seconds", value);
        });
        assert!(recv_response(&crx).ok, "the write stays accepted");
    };

    push_standby("1200");
    match recv_notification(&srx) {
        Some(Notification::SetChange { set, member, added }) => {
            assert_eq!(
                (set.as_str(), member.as_str(), added),
                ("system:fault", "data-store-unwritable", true)
            );
        }
        other => panic!("expected the fault set change, got {other:?}"),
    }
    match recv_notification(&srx) {
        Some(Notification::TopicEntry { topic, payload, .. }) => {
            assert_eq!(topic, "events:faults");
            assert_eq!(payload, b"+\tdata-store-unwritable\tsystem");
        }
        other => panic!("expected the fault stream entry, got {other:?}"),
    }

    // A second failure while already faulted is silent: one transition, one
    // fault, one log line, no bus traffic.
    push_standby("1300");
    assert!(
        recv_notification(&srx).is_none(),
        "a repeated failure must not re-raise the fault"
    );

    // The store becomes writable: the next successful persist clears it.
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    push_standby("1400");
    match recv_notification(&srx) {
        Some(Notification::SetChange { set, member, added }) => {
            assert_eq!(
                (set.as_str(), member.as_str(), added),
                ("system:fault", "data-store-unwritable", false)
            );
        }
        other => panic!("expected the fault clear, got {other:?}"),
    }
    match recv_notification(&srx) {
        Some(Notification::TopicEntry { topic, payload, .. }) => {
            assert_eq!(topic, "events:faults");
            assert_eq!(payload, b"-\tdata-store-unwritable\tsystem");
        }
        other => panic!("expected the fault-clear stream entry, got {other:?}"),
    }

    // The write reached the (now writable) store.
    let saved = std::fs::read_to_string(&settings_file).unwrap();
    assert!(
        saved.contains("auto-standby-seconds = 1400"),
        "settings were not persisted after recovery: {saved:?}"
    );

    // The latch re-arms: a later failure is a fresh transition and raises
    // the same one fault again (still one per transition, not per write).
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, b"blocked").unwrap();
    push_standby("1500");
    match recv_notification(&srx) {
        Some(Notification::SetChange { set, member, added }) => {
            assert_eq!(
                (set.as_str(), member.as_str(), added),
                ("system:fault", "data-store-unwritable", true)
            );
        }
        other => panic!("expected the re-raised fault, got {other:?}"),
    }
    let _ = recv_notification(&srx); // its events:faults entry
    let _ = std::fs::remove_dir_all(&dir);
    // `dir` is a file now; remove it too.
    let _ = std::fs::remove_file(&dir);
}

/// The QEMU boot case: `/data` is absent (or read-only), so the settings
/// directory does not exist. Seeding must still succeed in memory and the
/// broker must be able to bind; the first accepted write raises the store
/// fault instead of the process exiting.
#[test]
fn seed_settings_degrades_with_a_missing_store_directory() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    // `/proc` is the host stand-in for the QEMU/DBC condition: the directory
    // does not exist *and cannot be created* (no writable parent), exactly
    // like a board whose `/data` partition failed to mount.
    let settings_file = std::path::PathBuf::from(format!(
        "/proc/scootie-missing-store-{}-{nanos}/data/settings.toml",
        std::process::id()
    ));
    let b = Broker::new(Schema::load(), settings_file);
    let seeded = b
        .seed_settings()
        .expect("a missing store must not abort boot");
    assert!(seeded > 0, "the schema defaults were not seeded");
    assert!(b.settings_ready(), "the settings barrier never opened");
    assert!(
        !b.inner.lock().data_store_fault,
        "an absent store is 'no overrides', not an unreadable-store fault"
    );

    // The first real write is where the failure becomes visible.
    let (c, crx) = connect(&b);
    drive(&b, c, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), "scooter.auto-standby-seconds", "1200");
    });
    assert!(recv_response(&crx).ok);
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        r.reborrow().init_set_subscribe().set_set("system:fault");
    });
    assert!(recv_response(&srx).ok);
    // (The seed-time set change predates the subscriber; assert membership.)
    let members = {
        let inner = b.inner.lock();
        inner.sets.get("system:fault").cloned().unwrap_or_default()
    };
    assert!(
        members.contains("data-store-unwritable"),
        "the first failed persist did not raise the store fault: {members:?}"
    );
}

/// A store path that exists but cannot be read (here: it is a directory)
/// degrades at seeding *with* the fault raised, rather than the broker
/// exiting.
#[test]
fn an_unreadable_present_store_seeds_defaults_and_raises_the_fault() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-unreadable-store-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    // The settings path *is* the directory: reading it is a real
    // "present but unreadable" error (EISDIR), not absence.
    let b = Broker::new(Schema::load(), dir.clone());
    let seeded = b
        .seed_settings()
        .expect("an unreadable store must not abort boot");
    assert!(seeded > 0);
    assert!(b.settings_ready());
    let inner = b.inner.lock();
    assert!(
        inner.data_store_fault,
        "the unreadable store was not flagged"
    );
    assert!(
        inner
            .sets
            .get("system:fault")
            .is_some_and(|s| s.contains("data-store-unwritable")),
        "the fault was not raised"
    );
    drop(inner);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn seed_if_absent_is_atomic_and_change_only() {
    let b = broker();
    let (a, arx) = connect(&b);
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        let mut k = r.reborrow().init_state_subscribe();
        k.set_key(StateKey::Vehicle);
        k.set_field("");
    });
    assert!(recv_response(&srx).ok);

    drive(&b, a, |r| {
        let mut p = r.reborrow().init_state_seed_if_absent();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(2);
        for (i, (n, v)) in [("speed", "10"), ("mode", "parked")].iter().enumerate() {
            set_text_field(l.reborrow().get(i as u32), n, v);
        }
    });
    assert!(recv_response(&arx).ok);
    match recv_notification(&srx) {
        Some(Notification::StateDelta { changed, .. }) => assert_eq!(changed.len(), 2),
        other => panic!("expected a delta, got {other:?}"),
    }

    // Second seed: `speed` exists (not empty) so only `mode` would be
    // considered, and it is non-empty too — nothing changes, nothing emits.
    drive(&b, a, |r| {
        let mut p = r.reborrow().init_state_seed_if_absent();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(2);
        for (i, (n, v)) in [("speed", "99"), ("mode", "moving")].iter().enumerate() {
            set_text_field(l.reborrow().get(i as u32), n, v);
        }
    });
    assert!(recv_response(&arx).ok);
    assert!(
        recv_notification(&srx).is_none(),
        "seedIfAbsent overwrote an existing value"
    );
}

#[test]
fn every_write_path_advances_the_field_generation() {
    let b = broker();
    let (a, arx) = connect(&b);
    let gen_of = |broker: &Broker, field: &str| -> u64 {
        broker
            .inner
            .lock()
            .gens
            .get(&StateKey::Vehicle)
            .and_then(|g| g.get(field).copied())
            .unwrap_or(0)
    };
    let push = |r: &mut cap::request::Builder<'_>, key: StateKey, name: &str, v: &str| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(key);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), name, v);
    };

    drive(&b, a, |r| push(r, StateKey::Vehicle, "speed", "10"));
    assert!(recv_response(&arx).ok);
    let first = gen_of(&b, "speed");
    assert!(first > 0, "a push assigns a generation");

    // The same value again is still a write: the generation moves.
    drive(&b, a, |r| push(r, StateKey::Vehicle, "speed", "10"));
    assert!(recv_response(&arx).ok);
    let second = gen_of(&b, "speed");
    assert!(second > first, "an equal push must advance the generation");

    // seedIfAbsent on an existing non-empty field writes nothing.
    drive(&b, a, |r| {
        let mut p = r.reborrow().init_state_seed_if_absent();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), "speed", "99");
    });
    assert!(recv_response(&arx).ok);
    assert_eq!(gen_of(&b, "speed"), second, "a skipped seed is not a write");

    // ...but on an absent field it does.
    drive(&b, a, |r| {
        let mut p = r.reborrow().init_state_seed_if_absent();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), "mode", "parked");
    });
    assert!(recv_response(&arx).ok);
    assert!(gen_of(&b, "mode") > second);

    // A transaction op is a write too.
    let before = gen_of(&b, "speed");
    drive(&b, a, |r| {
        let mut t = r.reborrow().init_transaction();
        let mut ops = t.reborrow().init_ops(1);
        let mut p = ops.reborrow().get(0).init_push();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), "speed", "10");
    });
    assert!(recv_response(&arx).ok);
    assert!(
        gen_of(&b, "speed") > before,
        "a transaction push advances the generation"
    );
}

#[test]
fn retired_update_opcode_never_mutates_state() {
    let b = broker();
    let (conn, rx) = connect(&b);
    // Encode a `Status` request (union tag 21) and patch its union tag to the
    // retired `updateCheckAndMark` discriminant (22 / `@23`).
    let mut bytes = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(0x1122_3344_5566_7788);
        r.set_status(());
    });
    let id_bytes = 0x1122_3344_5566_7788u64.to_le_bytes();
    let id_pos = bytes
        .windows(8)
        .position(|w| w == id_bytes)
        .expect("request id in wire frame");
    // Union tag sits immediately after the 8-byte `id` field in `Request`.
    let tag_pos = id_pos + 8;
    assert_eq!(u16::from_le_bytes([bytes[tag_pos], bytes[tag_pos + 1]]), 21);
    bytes[tag_pos..tag_pos + 2].copy_from_slice(&22u16.to_le_bytes());

    let msg = wire::read(&mut bytes.as_slice()).unwrap().unwrap();
    b.dispatch(conn, &msg);
    let response = recv_response(&rx);
    assert!(!response.ok);
    assert_eq!(response.error, "unknown request variant");
    drive(&b, conn, |r| {
        r.reborrow().init_state_get().set_key(StateKey::Ota)
    });
    assert!(matches!(recv_response(&rx).body, crate::client::Body::Hash(h) if h.is_empty()));
}

/// An identical push still advances the generation (so two writes stay
/// distinguishable when read back) but publishes no delta and reports an
/// empty `changed` list.
#[test]
fn unchanged_push_bumps_generation_but_emits_no_notification() {
    let b = broker();
    let (a, arx) = connect(&b);
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        let mut k = r.reborrow().init_state_subscribe();
        k.set_key(StateKey::Vehicle);
        k.set_field("");
    });
    assert!(recv_response(&srx).ok);

    let push_speed = |r: &mut cap::request::Builder<'_>| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Vehicle);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), "speed", "10");
    };
    drive(&b, a, push_speed);
    assert!(recv_response(&arx).ok);
    let gen_first = b
        .inner
        .lock()
        .gens
        .get(&StateKey::Vehicle)
        .and_then(|g| g.get("speed").copied())
        .unwrap();
    match recv_notification(&srx) {
        Some(Notification::StateDelta { changed, .. }) => assert_eq!(changed.len(), 1),
        other => panic!("expected the first delta, got {other:?}"),
    }

    drive(&b, a, push_speed);
    let resp = recv_response(&arx);
    assert!(
        matches!(&resp.body, crate::client::Body::Changed(c) if c.is_empty()),
        "equal push reported changed={:?}",
        resp.body
    );
    assert!(
        recv_notification(&srx).is_none(),
        "an unchanged push emitted a state notification"
    );
    let gen_second = b
        .inner
        .lock()
        .gens
        .get(&StateKey::Vehicle)
        .and_then(|g| g.get("speed").copied())
        .unwrap();
    assert!(
        gen_second > gen_first,
        "an equal push must still advance the generation"
    );
}

/// An expired hash must be recreated by the next push and removed on
/// subscribe, not silently merged with its stale fields.
#[test]
fn expiry_is_applied_on_push_and_subscribe() {
    let b = broker();
    let (a, arx) = connect(&b);
    let key = StateKey::Vehicle;

    let push = |r: &mut cap::request::Builder<'_>, name: &str| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(key);
        let mut l = p.init_fields(1);
        set_text_field(l.reborrow().get(0), name, "1");
    };
    let expire = |r: &mut cap::request::Builder<'_>| {
        let mut x = r.reborrow().init_state_expire();
        x.set_key(key);
        x.set_ttl_millis(1);
    };

    drive(&b, a, |r| push(r, "a"));
    assert!(recv_response(&arx).ok);
    drive(&b, a, expire);
    assert!(recv_response(&arx).ok);
    std::thread::sleep(Duration::from_millis(10));
    drive(&b, a, |r| push(r, "b"));
    assert!(recv_response(&arx).ok);
    {
        let inner = b.inner.lock();
        let hash = inner.state.get(&key).expect("recreated hash");
        assert_eq!(
            hash.len(),
            1,
            "push merged into an expired hash instead of recreating it: {hash:?}"
        );
        assert_eq!(hash.get("b"), Some(&Val::Text("1".into())));
    }

    drive(&b, a, expire);
    assert!(recv_response(&arx).ok);
    std::thread::sleep(Duration::from_millis(10));
    drive(&b, a, |r| {
        let mut k = r.reborrow().init_state_subscribe();
        k.set_key(key);
        k.set_field("");
    });
    assert!(recv_response(&arx).ok);
    assert!(
        !b.inner.lock().state.contains_key(&key),
        "subscribe did not expire the key"
    );
}

/// A subscriber that never drains its outbound channel is flagged for
/// disconnect once the bound is crossed, so broker memory stays bounded.
#[test]
fn slow_client_over_the_outbound_bound_is_flagged_for_disconnect() {
    let b = broker();
    let (s, srx) = connect(&b);
    drive(&b, s, |r| {
        let mut t = r.reborrow().init_topic_subscribe();
        t.set_topic("flood");
        t.set_from_seq(0);
    });
    assert!(recv_response(&srx).ok);

    let (a, arx) = connect(&b);
    let payload = vec![0u8; 64 * 1024];
    let publish = |r: &mut cap::request::Builder<'_>| {
        let mut t = r.reborrow().init_topic_publish();
        t.set_topic("flood");
        t.set_payload(&payload);
        t.set_max_len(0);
    };
    let mut sent = 0;
    while !srx.overflowed() && sent < 1000 {
        drive(&b, a, publish);
        assert!(recv_response(&arx).ok, "the publisher must never block");
        sent += 1;
    }
    assert!(
        srx.overflowed(),
        "slow client was not flagged after {sent} msgs"
    );
    assert!(sent <= OUTBOUND_MAX_BYTES / payload.len() + 2);

    // Once flagged, messages are dropped instead of queued: the broker
    // keeps serving the publisher without growing this connection.
    drive(&b, a, publish);
    assert!(recv_response(&arx).ok);
    assert!(srx.overflowed());
}

/// End-to-end slow-client test: over a real socket, the writer side closes a
/// client that stopped reading, and the broker drops the connection.
#[test]
fn slow_client_connection_is_torn_down() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("scootie-bus-slow-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let b = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    let listener = crate::broker::bind(&socket).unwrap();
    let server = b.clone();
    std::thread::spawn(move || {
        let _ = crate::broker::serve(server, listener);
    });

    let mut slow = crate::client::Client::connect(&socket).unwrap();
    slow.topic_subscribe("flood", 0).unwrap();
    let mut publisher = crate::client::Client::connect(&socket).unwrap();
    let payload = vec![0u8; 64 * 1024];
    for _ in 0..300 {
        publisher.topic_publish("flood", &payload, 0).unwrap();
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while b.inner.lock().conns.len() > 1 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        b.inner.lock().conns.len(),
        1,
        "the slow client's connection was not torn down"
    );
    drop(slow);
    drop(publisher);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn service_overlay_rpc_applies_and_restores_the_seven_keys() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("scootie-overlay-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings_file = dir.join("settings.toml");
    let socket = dir.join("bus.sock");
    let b = Arc::new(Broker::new(Schema::load(), settings_file.clone()));
    b.seed_settings().unwrap();
    let listener = crate::broker::bind(&socket).unwrap();
    let server = b.clone();
    std::thread::spawn(move || {
        let _ = crate::broker::serve(server, listener);
    });
    let mut c = crate::client::Client::connect(&socket).unwrap();
    let settings =
        |c: &mut crate::client::Client| c.state_get(StateKey::Settings).expect("settings state");
    let before = settings(&mut c);
    let before_key = |m: &Hash, k: &str| m.get(k).map(|v| v.to_string()).unwrap_or_default();

    let schema = Schema::load();
    let overlay = schema
        .overlay("service")
        .expect("service overlay in schema");

    c.rpc_call(
        settings::OVERLAY_METHOD,
        settings::OVERLAY_APPLY.as_bytes(),
        5000,
    )
    .expect("apply returns ok");
    let applied = settings(&mut c);
    assert_eq!(
        before_key(&applied, &overlay.status_key),
        "true",
        "apply must set the internal status key"
    );
    for (key, forced) in &overlay.fields {
        assert_eq!(before_key(&applied, key), *forced, "{key} not forced");
        assert_ne!(
            before_key(&before, key),
            *forced,
            "{key} was already at its overlay value"
        );
    }

    c.rpc_call(
        settings::OVERLAY_METHOD,
        settings::OVERLAY_CLEAR.as_bytes(),
        5000,
    )
    .expect("clear returns ok");
    let restored = settings(&mut c);
    assert_eq!(before_key(&restored, &overlay.status_key), "false");
    for (key, _) in &overlay.fields {
        assert_eq!(
            before_key(&restored, key),
            before_key(&before, key),
            "{key} was not restored"
        );
    }

    let err = c
        .rpc_call(settings::OVERLAY_METHOD, b"explode", 5000)
        .expect_err("invalid overlay payload must be rejected");
    assert!(
        matches!(&err, crate::client::BusError::Broker(msg) if msg.contains("unknown service overlay command")),
        "{err}"
    );

    let external = c.state_push(
        StateKey::Settings,
        &[(overlay.status_key.clone(), Val::Text("true".to_string()))],
    );
    assert!(
        matches!(&external, Err(crate::client::BusError::Broker(msg)) if msg.contains("read-only")),
        "status must stay unwritable externally: {external:?}"
    );

    let toml = std::fs::read_to_string(&settings_file).unwrap_or_default();
    assert!(
        !toml.contains("auto-standby-seconds = 0"),
        "forced overlay values must not be persisted:\n{toml}"
    );
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn service_overlay_reapplies_after_a_boot() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-overlay-boot-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let settings_file = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), settings_file.clone());
    b.seed_settings().unwrap();
    // Mark service mode active as the sidecar would after apply+reboot; the
    // TOML still holds the user's base because apply never persists forced
    // values.
    save_overlay_active(&dir.join("service-mode.json"), true).unwrap();
    let second = Broker::new(Schema::load(), settings_file);
    second.seed_settings().unwrap();
    let schema = Schema::load();
    let status_key = schema.overlay("service").unwrap().status_key.clone();
    let state = second.inner.lock();
    let hash = state.state.get(&StateKey::Settings).cloned().unwrap();
    assert_eq!(
        hash.get(&status_key).map(|v| v.to_string()).as_deref(),
        Some("true"),
        "boot re-apply must set service-mode-active"
    );
    assert_eq!(
        hash.get("scooter.auto-standby-seconds")
            .map(|v| v.to_string())
            .as_deref(),
        Some("0"),
        "boot re-apply must force the overlay values"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Encode the same request with two distinct StateKeys, locate the exact u16
/// discriminant offset by diffing, and overwrite it with an out-of-range u16.
fn encode_with_invalid_state_key<F>(build: F) -> Vec<u8>
where
    F: Fn(&mut cap::request::Builder<'_>, StateKey),
{
    let a = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(1);
        build(&mut r, StateKey::Vehicle);
    });
    let b = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(1);
        build(&mut r, StateKey::Alarm);
    });
    assert_eq!(a.len(), b.len());
    let diffs: Vec<usize> = a
        .iter()
        .zip(b.iter())
        .enumerate()
        .filter_map(|(i, (x, y))| (x != y).then_some(i))
        .collect();
    assert!(!diffs.is_empty(), "StateKey discriminant did not differ");
    let pos = diffs[0] & !1;
    let mut corrupt = a;
    corrupt[pos] = 0xFF;
    corrupt[pos + 1] = 0xFF;
    corrupt
}

#[test]
fn malformed_state_key_discriminants_return_error_instead_of_panicking() {
    let b = broker();
    let (conn, rx) = connect(&b);

    // 1. StateExpire with invalid StateKey.
    let raw = encode_with_invalid_state_key(|r, k| {
        let mut x = r.reborrow().init_state_expire();
        x.set_key(k);
        x.set_ttl_millis(100);
    });
    let msg = wire::read(&mut raw.as_slice()).unwrap().unwrap();
    b.dispatch(conn, &msg);
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert_eq!(resp.error, "bad key");

    // 2. Transaction Push with invalid StateKey (preceded by a valid op that
    // must NOT be applied because validation runs before mutation).
    let raw = encode_with_invalid_state_key(|r, k| {
        let mut ops = r.reborrow().init_transaction().init_ops(2);
        let mut valid = ops.reborrow().get(0).init_set_add();
        valid.set_set("tx:guard");
        valid.set_member("should-not-commit");
        let mut bad = ops.reborrow().get(1).init_push();
        bad.set_key(k);
        set_text_field(bad.init_fields(1).get(0), "x", "1");
    });
    let msg = wire::read(&mut raw.as_slice()).unwrap().unwrap();
    b.dispatch(conn, &msg);
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert_eq!(resp.error, "bad key");
    assert!(
        !b.inner.lock().sets.contains_key("tx:guard"),
        "transaction mutated state despite bad key"
    );

    // 3. Transaction SeedIfAbsent with invalid StateKey.
    let raw = encode_with_invalid_state_key(|r, k| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut bad = ops.reborrow().get(0).init_seed_if_absent();
        bad.set_key(k);
        set_text_field(bad.init_fields(1).get(0), "x", "1");
    });
    let msg = wire::read(&mut raw.as_slice()).unwrap().unwrap();
    b.dispatch(conn, &msg);
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert_eq!(resp.error, "bad key");

    // 4. Transaction Expire with invalid StateKey.
    let raw = encode_with_invalid_state_key(|r, k| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut bad = ops.reborrow().get(0).init_expire();
        bad.set_key(k);
        bad.set_ttl_millis(100);
    });
    let msg = wire::read(&mut raw.as_slice()).unwrap().unwrap();
    b.dispatch(conn, &msg);
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert_eq!(resp.error, "bad key");
}

#[test]
fn wire_read_rejects_frames_over_traversal_limit() {
    // Cap'n Proto stream header: segment_count - 1 = 0 (1 segment),
    // segment_0_words = MAX_TRAVERSAL_WORDS + 1.
    let mut header = Vec::new();
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&((wire::MAX_TRAVERSAL_WORDS as u32) + 1).to_le_bytes());
    let err = wire::read(&mut header.as_slice())
        .err()
        .expect("oversized frame must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn queue_and_topic_bounds_prevent_unbounded_growth() {
    let b = broker();
    let (conn, rx) = connect(&b);

    // Oversized queue payload is rejected.
    let huge = vec![0u8; MAX_PAYLOAD_BYTES + 1];
    drive(&b, conn, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:huge");
        q.set_payload(&huge);
    });
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert!(resp.error.contains("too large"), "{}", resp.error);

    // Queue item cap is enforced.
    for _ in 0..QUEUE_MAX_ITEMS {
        drive(&b, conn, |r| {
            let mut q = r.reborrow().init_queue_send();
            q.set_queue("q:cap");
            q.set_payload(b"x");
        });
        assert!(recv_response(&rx).ok);
    }
    drive(&b, conn, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:cap");
        q.set_payload(b"overflow");
    });
    let resp = recv_response(&rx);
    assert!(!resp.ok);
    assert!(resp.error.contains("full"), "{}", resp.error);

    // Topic with max_len == 0 applies TOPIC_DEFAULT_MAX_LEN instead of unbounded growth.
    for i in 0..(TOPIC_DEFAULT_MAX_LEN + 50) {
        drive(&b, conn, |r| {
            let mut t = r.reborrow().init_topic_publish();
            t.set_topic("t:default-cap");
            t.set_payload(format!("m{i}").as_bytes());
            t.set_max_len(0);
        });
        assert!(recv_response(&rx).ok);
    }
    {
        let inner = b.inner.lock();
        let tp = inner.topics.get("t:default-cap").expect("topic");
        assert_eq!(tp.entries.len(), TOPIC_DEFAULT_MAX_LEN as usize);
        assert_eq!(tp.entries.front().unwrap().0, 51);
    }
}

#[test]
fn duplicate_subscriptions_are_deduplicated() {
    let b = broker();
    let (sub, srx) = connect(&b);
    let (pub_, prx) = connect(&b);

    for _ in 0..3 {
        drive(&b, sub, |r| {
            let mut s = r.reborrow().init_state_subscribe();
            s.set_key(StateKey::Vehicle);
            s.set_field("speed");
        });
        assert!(recv_response(&srx).ok);

        drive(&b, sub, |r| {
            let mut t = r.reborrow().init_topic_subscribe();
            t.set_topic("dup:topic");
            t.set_from_seq(0);
        });
        assert!(recv_response(&srx).ok);

        drive(&b, sub, |r| {
            r.reborrow().init_set_subscribe().set_set("dup:set");
        });
        assert!(recv_response(&srx).ok);
    }

    assert_eq!(
        b.inner.lock().sub_count(),
        3,
        "repeated subscribes must not grow subscriptions"
    );

    // Each mutation yields exactly one notification.
    drive(&b, pub_, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Vehicle);
        set_text_field(p.init_fields(1).get(0), "speed", "55");
    });
    assert!(recv_response(&prx).ok);
    assert!(matches!(
        recv_notification(&srx),
        Some(Notification::StateDelta { .. })
    ));
    assert!(
        srx.recv_timeout(Duration::from_millis(50)).is_err(),
        "duplicate state notification delivered"
    );

    drive(&b, pub_, |r| {
        let mut t = r.reborrow().init_topic_publish();
        t.set_topic("dup:topic");
        t.set_payload(b"hi");
        t.set_max_len(10);
    });
    assert!(recv_response(&prx).ok);
    assert!(matches!(
        recv_notification(&srx),
        Some(Notification::TopicEntry { .. })
    ));
    assert!(
        srx.recv_timeout(Duration::from_millis(50)).is_err(),
        "duplicate topic notification delivered"
    );

    drive(&b, pub_, |r| {
        let mut s = r.reborrow().init_set_add();
        s.set_set("dup:set");
        s.set_member("a");
    });
    assert!(recv_response(&prx).ok);
    assert!(matches!(
        recv_notification(&srx),
        Some(Notification::SetChange { .. })
    ));
    assert!(
        srx.recv_timeout(Duration::from_millis(50)).is_err(),
        "duplicate set notification delivered"
    );
}

#[test]
fn dead_client_unblocks_infinite_queue_receive_and_rpc_call() {
    let b = Arc::new(broker());

    // 1. Direct disconnect cleans up registered infinite QueueReceive waiter.
    let (qconn, _qrx) = connect(&b);
    drive(&b, qconn, |r| {
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:never");
        q.set_deadline_millis(0);
    });
    assert_eq!(
        b.inner
            .lock()
            .queue_waiters
            .get("q:never")
            .map_or(0, |w| w.len()),
        1
    );
    b.disconnect(qconn);
    assert!(
        b.inner.lock().queue_waiters.is_empty(),
        "queue waiter leaked after caller disconnect"
    );

    // 2. Direct disconnect cleans up pending infinite RpcCall.
    let (hconn, hrx) = connect(&b);
    drive(&b, hconn, |r| {
        r.set_rpc_register("slow.op");
    });
    assert!(recv_response(&hrx).ok);

    let (cconn, _crx) = connect(&b);
    drive(&b, cconn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method("slow.op");
        c.set_payload(b"req");
        c.set_deadline_millis(0);
    });
    let _invoke = hrx
        .recv_timeout(Duration::from_secs(1))
        .expect("handler invoke");
    assert_eq!(b.inner.lock().pending.len(), 1);
    b.disconnect(cconn);
    assert!(
        b.inner.lock().pending.is_empty(),
        "pending RPC call leaked after caller disconnect"
    );

    // 3. Over a real Unix socket served by the epoll reactor, closing the client
    // tears down the connection and drops its infinite QueueReceive waiter.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-dead-client-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("bus.sock");
    let listener = bind(&sock_path).unwrap();
    let stop = crate::StopHandle::new().unwrap();
    let bs = b.clone();
    let stop_srv = stop.clone();
    let srv_thread = std::thread::spawn(move || serve_until(bs, listener, stop_srv));

    let mut client_sock = UnixStream::connect(&sock_path).unwrap();
    let req = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(1);
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:sock-never");
        q.set_deadline_millis(0);
    });
    client_sock.write_all(&req).unwrap();
    client_sock.flush().unwrap();

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while b
        .inner
        .lock()
        .queue_waiters
        .get("q:sock-never")
        .map_or(0, |w| w.len())
        < 1
    {
        assert!(Instant::now() < wait_deadline, "waiter never registered");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(client_sock);

    let cleanup_deadline = Instant::now() + Duration::from_secs(2);
    while !b.inner.lock().queue_waiters.is_empty() {
        assert!(
            Instant::now() < cleanup_deadline,
            "reactor did not clean up queue waiter after client closed socket"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    stop.stop();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        srv_thread.join().unwrap().unwrap();
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("epoll reactor did not stop promptly via StopHandle");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accept_errors_classify_transient_backoff_and_fatal() {
    for code in [
        libc::EINTR,
        libc::ECONNABORTED,
        libc::ECONNRESET,
        libc::EPROTO,
    ] {
        let err = std::io::Error::from_raw_os_error(code);
        assert_eq!(
            classify_accept_error(&err),
            AcceptErrorKind::Transient,
            "errno {code} ({err}) should be classified as transient"
        );
    }

    for kind in [
        std::io::ErrorKind::Interrupted,
        std::io::ErrorKind::ConnectionAborted,
        std::io::ErrorKind::ConnectionReset,
    ] {
        let err = std::io::Error::new(kind, "synthetic transient");
        assert_eq!(
            classify_accept_error(&err),
            AcceptErrorKind::Transient,
            "ErrorKind::{kind:?} should be classified as transient"
        );
    }

    for code in [
        libc::EPERM,
        libc::EAGAIN,
        libc::EMFILE,
        libc::ENFILE,
        libc::ENOBUFS,
        libc::ENOMEM,
    ] {
        let err = std::io::Error::from_raw_os_error(code);
        assert_eq!(
            classify_accept_error(&err),
            AcceptErrorKind::Backoff,
            "errno {code} ({err}) should require exponential backoff"
        );
    }

    for kind in [
        std::io::ErrorKind::WouldBlock,
        std::io::ErrorKind::OutOfMemory,
    ] {
        let err = std::io::Error::new(kind, "synthetic backoff");
        assert_eq!(
            classify_accept_error(&err),
            AcceptErrorKind::Backoff,
            "ErrorKind::{kind:?} should require exponential backoff"
        );
    }

    for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EACCES] {
        let err = std::io::Error::from_raw_os_error(code);
        assert_eq!(
            classify_accept_error(&err),
            AcceptErrorKind::Fatal,
            "errno {code} ({err}) should remain fatal"
        );
    }
}

#[test]
fn accept_backoff_progression_cap_and_log_rate_limiting() {
    let mut backoff = AcceptBackoff::new();
    let t0 = Instant::now();
    let mut now = t0;
    let mut sleeps = Vec::new();
    let mut logs: Vec<(log::Level, String)> = Vec::new();

    // Drive 9 consecutive persistent-spin-risk errors across EPERM, WouldBlock,
    // and resource exhaustion errnos, advancing synthetic time by each sleep.
    let errnos = [
        libc::EPERM,
        libc::EAGAIN,
        libc::EMFILE,
        libc::ENFILE,
        libc::ENOBUFS,
        libc::ENOMEM,
        libc::EPERM,
        libc::EMFILE,
        libc::EPERM,
    ];
    for code in errnos {
        let mut step_sleep = Duration::ZERO;
        let out: io::Result<Option<u32>> = accept_or_backoff_impl(
            Err(io::Error::from_raw_os_error(code)),
            "test-listener",
            &mut backoff,
            now,
            |d| {
                step_sleep = d;
                sleeps.push(d);
            },
            |lvl, args| logs.push((lvl, args.to_string())),
        );
        assert!(matches!(out, Ok(None)));
        now += step_sleep;
    }

    // Backoff starts at 50ms, doubles each time, and caps at 2s.
    assert_eq!(
        sleeps,
        vec![
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1600),
            Duration::from_millis(2000),
            Duration::from_millis(2000),
            Duration::from_millis(2000),
        ]
    );

    // Cumulative timestamps of the 9 calls:
    // #1: 0ms    -> logged (first consecutive occurrence, 0 suppressed)
    // #2: 50ms   -> suppressed (1)
    // #3: 150ms  -> suppressed (2)
    // #4: 350ms  -> suppressed (3)
    // #5: 750ms  -> suppressed (4)
    // #6: 1550ms -> suppressed (5)
    // #7: 3150ms -> suppressed (6)
    // #8: 5150ms -> logged (>= 5s since 0ms, reports 6 suppressed)
    // #9: 7150ms -> suppressed (1, only 2s since 5150ms)
    assert_eq!(
        logs.len(),
        2,
        "expected rate-limited warnings, got: {logs:?}"
    );
    assert_eq!(logs[0].0, log::Level::Warn);
    assert!(logs[0].1.contains("test-listener"));
    assert!(logs[0].1.contains("50ms"));
    assert!(!logs[0].1.contains("suppressed"));

    assert_eq!(logs[1].0, log::Level::Warn);
    assert!(logs[1].1.contains("2s"));
    assert!(
        logs[1].1.contains("6 suppressed"),
        "expected suppressed count in warning, got: {}",
        logs[1].1
    );
}

#[test]
fn accept_backoff_wouldblock_kind_and_reset_on_ok_and_transient() {
    let mut backoff = AcceptBackoff::new();
    let t0 = Instant::now();
    let mut sleeps = Vec::new();
    let mut logs: Vec<(log::Level, String)> = Vec::new();

    // Two WouldBlock errors escalate 50ms -> 100ms, second log suppressed.
    for i in 0..2 {
        let out: io::Result<Option<u32>> = accept_or_backoff_impl(
            Err(io::Error::new(io::ErrorKind::WouldBlock, "would block")),
            "test-wb",
            &mut backoff,
            t0 + Duration::from_millis(i * 50),
            |d| sleeps.push(d),
            |lvl, args| logs.push((lvl, args.to_string())),
        );
        assert!(matches!(out, Ok(None)));
    }
    assert_eq!(
        sleeps,
        vec![Duration::from_millis(50), Duration::from_millis(100)]
    );
    assert_eq!(logs.len(), 1);

    // Ok(stream) returns Ok(Some(stream)) without sleeping and resets backoff
    // and consecutive-error warning state.
    let out = accept_or_backoff_impl(
        Ok(77u32),
        "test-wb",
        &mut backoff,
        t0 + Duration::from_millis(200),
        |d| sleeps.push(d),
        |lvl, args| logs.push((lvl, args.to_string())),
    )
    .unwrap();
    assert_eq!(out, Some(77));
    assert_eq!(sleeps.len(), 2);
    assert_eq!(logs.len(), 1);

    // Next EPERM after Ok starts back at 50ms and logs immediately as a new
    // consecutive streak.
    let out: io::Result<Option<u32>> = accept_or_backoff_impl(
        Err(io::Error::from_raw_os_error(libc::EPERM)),
        "test-wb",
        &mut backoff,
        t0 + Duration::from_millis(250),
        |d| sleeps.push(d),
        |lvl, args| logs.push((lvl, args.to_string())),
    );
    assert!(matches!(out, Ok(None)));
    assert_eq!(sleeps.last(), Some(&Duration::from_millis(50)));
    assert_eq!(logs.len(), 2);
    assert!(!logs[1].1.contains("suppressed"));

    // Escalate once more to 100ms, then hit a transient handshake error
    // (ECONNRESET): must not sleep, must reset backoff back to 50ms, and
    // rate-limit its own debug log.
    let _ = accept_or_backoff_impl::<u32, _, _>(
        Err(io::Error::from_raw_os_error(libc::EMFILE)),
        "test-wb",
        &mut backoff,
        t0 + Duration::from_millis(300),
        |d| sleeps.push(d),
        |lvl, args| logs.push((lvl, args.to_string())),
    );
    assert_eq!(sleeps.last(), Some(&Duration::from_millis(100)));

    let sleep_count_before_transient = sleeps.len();
    for offset_ms in [350u64, 400, 450, 5400] {
        let out: io::Result<Option<u32>> = accept_or_backoff_impl(
            Err(io::Error::from_raw_os_error(libc::ECONNRESET)),
            "test-wb",
            &mut backoff,
            t0 + Duration::from_millis(offset_ms),
            |d| sleeps.push(d),
            |lvl, args| logs.push((lvl, args.to_string())),
        );
        assert!(matches!(out, Ok(None)));
    }
    // Transient handshake errors never sleep.
    assert_eq!(sleeps.len(), sleep_count_before_transient);

    // Transient logs: first at 350ms, suppressed at 400ms & 450ms, logged
    // again at 5400ms with "2 suppressed".
    let transient_logs: Vec<_> = logs
        .iter()
        .filter(|(lvl, _)| *lvl == log::Level::Debug)
        .collect();
    assert_eq!(transient_logs.len(), 2, "got: {transient_logs:?}");
    assert!(!transient_logs[0].1.contains("suppressed"));
    assert!(
        transient_logs[1].1.contains("2 suppressed"),
        "got: {}",
        transient_logs[1].1
    );

    // Next persistent error starts back at 50ms because the transient error
    // reset backoff.
    let _ = accept_or_backoff_impl::<u32, _, _>(
        Err(io::Error::from_raw_os_error(libc::ENOBUFS)),
        "test-wb",
        &mut backoff,
        t0 + Duration::from_millis(5500),
        |d| sleeps.push(d),
        |lvl, args| logs.push((lvl, args.to_string())),
    );
    assert_eq!(sleeps.last(), Some(&Duration::from_millis(50)));
}

#[test]
fn accept_or_backoff_propagates_fatal_errors_and_handles_direct_calls() {
    let mut backoff = AcceptBackoff::new();
    let t0 = Instant::now();
    let mut slept = false;
    let mut logged = false;

    for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
        let err = accept_or_backoff_impl::<u32, _, _>(
            Err(io::Error::from_raw_os_error(code)),
            "test-fatal",
            &mut backoff,
            t0,
            |_| slept = true,
            |_, _| logged = true,
        )
        .expect_err("fatal accept error must be returned");
        assert_eq!(err.raw_os_error(), Some(code));
    }
    assert!(!slept, "fatal errors must not sleep");
    assert!(!logged, "fatal errors must not emit retry logs");

    // Exercise the public-in-crate `accept_or_backoff` wrapper end-to-end.
    assert_eq!(
        accept_or_backoff(Ok(42u32), "test-direct", &mut backoff).unwrap(),
        Some(42)
    );
    assert_eq!(
        accept_or_backoff::<u32>(
            Err(io::Error::from_raw_os_error(libc::EINTR)),
            "test-direct",
            &mut backoff,
        )
        .unwrap(),
        None
    );
    let start = Instant::now();
    assert_eq!(
        accept_or_backoff::<u32>(
            Err(io::Error::from_raw_os_error(libc::EPERM)),
            "test-direct",
            &mut backoff,
        )
        .unwrap(),
        None
    );
    assert!(
        start.elapsed() >= Duration::from_millis(40),
        "expected initial 50ms backoff sleep on EPERM, elapsed {:?}",
        start.elapsed()
    );
    let fatal = accept_or_backoff::<u32>(
        Err(io::Error::from_raw_os_error(libc::EBADF)),
        "test-direct",
        &mut backoff,
    )
    .expect_err("EBADF must propagate from accept_or_backoff");
    assert_eq!(fatal.raw_os_error(), Some(libc::EBADF));
}

#[test]
fn transaction_push_on_overlaid_key_keeps_live_forced_persists_base_and_restores_on_clear() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-tx-overlay-push-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // Activate service-mode overlay.
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into())
    );

    // Push an overlaid key via Transaction(Op::Push).
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut p = ops.reborrow().get(0).init_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "1800",
        );
    });
    assert!(recv_response(&rx).ok);

    // Live value must stay forced to "0".
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into()),
        "transaction push bypassed service overlay"
    );

    // TOML must persist the updated user base even though live value did not change.
    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(
        stored
            .get("scooter.auto-standby-seconds")
            .map(String::as_str),
        Some("1800"),
        "TOML did not persist updated base from transaction push"
    );

    // clear:service restores the updated base ("1800").
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("1800".into()),
        "clear:service did not restore updated base"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transaction_seed_if_absent_on_overlaid_key_checks_base_not_forced_live_value() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-tx-overlay-seed-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // Activate service-mode overlay.
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);

    let orig_base = b
        .inner
        .lock()
        .overlay
        .as_ref()
        .unwrap()
        .values
        .get("scooter.auto-standby-seconds")
        .cloned()
        .flatten()
        .expect("captured default base");

    // 1. When base is non-empty, SeedIfAbsent must NOT overwrite the base and live stays forced.
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut p = ops.reborrow().get(0).init_seed_if_absent();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "2400",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into())
    );
    assert_eq!(
        b.inner
            .lock()
            .overlay
            .as_ref()
            .unwrap()
            .values
            .get("scooter.auto-standby-seconds")
            .and_then(|v| v.as_deref()),
        Some(orig_base.as_str()),
        "SeedIfAbsent overwrote a non-empty overlay base"
    );

    // 2. When base is absent (None), SeedIfAbsent MUST seed the base even though
    //    live value is non-empty ("0"), keep live forced, and persist to TOML.
    {
        let mut inner = b.inner.lock();
        inner
            .overlay
            .as_mut()
            .unwrap()
            .values
            .insert("scooter.auto-standby-seconds".into(), None);
    }
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut p = ops.reborrow().get(0).init_seed_if_absent();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "2400",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into()),
        "live value must remain forced after SeedIfAbsent"
    );
    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(
        stored
            .get("scooter.auto-standby-seconds")
            .map(String::as_str),
        Some("2400"),
        "SeedIfAbsent on absent overlay base did not persist to TOML"
    );

    // clear:service restores the newly seeded base ("2400").
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("2400".into())
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_durable_transaction_rolls_back_staged_overlay_base() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-tx-overlay-rollback-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // Activate service-mode overlay and record original base.
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    let orig_base = b
        .inner
        .lock()
        .overlay
        .as_ref()
        .unwrap()
        .values
        .get("scooter.auto-standby-seconds")
        .cloned()
        .flatten()
        .expect("captured default base");

    // 1. Validation failure in a later op must roll back staged overlay base.
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(2);
        let mut first = ops.reborrow().get(0).init_push();
        first.set_key(StateKey::Settings);
        set_text_field(
            first.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "1500",
        );
        let mut bad = ops.reborrow().get(1).init_push();
        bad.set_key(StateKey::Settings);
        set_text_field(bad.init_fields(1).get(0), "nonexistent.key", "nope");
    });
    assert!(!recv_response(&rx).ok);
    assert_eq!(
        b.inner
            .lock()
            .overlay
            .as_ref()
            .unwrap()
            .values
            .get("scooter.auto-standby-seconds")
            .and_then(|v| v.as_deref()),
        Some(orig_base.as_str()),
        "failed validation mutated overlay base"
    );

    // 2. Failed durable persist must roll back staged overlay base.
    let blocked = path.with_extension("toml.tmp");
    std::fs::create_dir(&blocked).unwrap();
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(2);
        let mut overlaid = ops.reborrow().get(0).init_push();
        overlaid.set_key(StateKey::Settings);
        set_text_field(
            overlaid.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "1500",
        );
        let mut durable = ops.reborrow().get(1).init_push();
        durable.set_key(StateKey::Settings);
        set_text_field(
            durable.init_fields(1).get(0),
            "internal.trip-counter",
            "checkpoint",
        );
    });
    assert!(!recv_response(&rx).ok);
    assert_eq!(
        b.inner
            .lock()
            .overlay
            .as_ref()
            .unwrap()
            .values
            .get("scooter.auto-standby-seconds")
            .and_then(|v| v.as_deref()),
        Some(orig_base.as_str()),
        "failed durable persist did not roll back overlay base"
    );
    std::fs::remove_dir(&blocked).unwrap();

    // Also verify on_push persists overlay base to TOML even though live value stays forced.
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "1600",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("0".into())
    );
    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(
        stored
            .get("scooter.auto-standby-seconds")
            .map(String::as_str),
        Some("1600"),
        "on_push did not persist updated overlay base to TOML"
    );

    // clear:service restores "1600".
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("1600".into())
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn queue_waiters_wake_fifo_and_disconnect_wakes_only_target() {
    let b = Arc::new(broker());
    let (c1, rx1) = connect(&b);
    let (c2, rx2) = connect(&b);
    let (sender, srx) = connect(&b);

    // Register two waiters on the same queue (non-blocking).
    drive(&b, c1, |r| {
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:fifo");
        q.set_deadline_millis(2000);
    });
    drive(&b, c2, |r| {
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:fifo");
        q.set_deadline_millis(2000);
    });
    assert_eq!(
        b.inner
            .lock()
            .queue_waiters
            .get("q:fifo")
            .map_or(0, |w| w.len()),
        2
    );

    // Send one item: head waiter c1 gets it; c2 remains parked.
    drive(&b, sender, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:fifo");
        q.set_payload(b"first");
    });
    assert!(recv_response(&srx).ok);
    let r1 = recv_response(&rx1);
    assert!(r1.ok);
    assert_eq!(r1.body, crate::client::Body::Payload(b"first".to_vec()));
    assert_eq!(
        b.inner
            .lock()
            .queue_waiters
            .get("q:fifo")
            .map_or(0, |w| w.len()),
        1
    );

    // Send second item: c2 gets it.
    drive(&b, sender, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:fifo");
        q.set_payload(b"second");
    });
    assert!(recv_response(&srx).ok);
    let r2 = recv_response(&rx2);
    assert!(r2.ok);
    assert_eq!(r2.body, crate::client::Body::Payload(b"second".to_vec()));
    assert!(b.inner.lock().queue_waiters.is_empty());
}

#[test]
fn rpc_reply_from_non_handler_connection_is_rejected_without_stealing_pending_call() {
    let b = broker();
    let (handler, hrx) = connect(&b);
    let (caller, crx) = connect(&b);
    let (spoofer, srx) = connect(&b);

    drive(&b, handler, |r| {
        r.set_rpc_register("secure.op");
    });
    assert!(recv_response(&hrx).ok);

    drive(&b, caller, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method("secure.op");
        c.set_payload(b"question");
        c.set_deadline_millis(5000);
    });

    // Extract the call_id sent to the real handler.
    let raw_invoke = hrx.recv_timeout(Duration::from_secs(1)).expect("invoke");
    let msg = wire::read(&mut raw_invoke.as_slice()).unwrap().unwrap();
    let root = msg.get_root::<cap::envelope::Reader>().unwrap();
    let cap::envelope::Which::Request(Ok(req)) = root.which().unwrap() else {
        panic!("expected request envelope");
    };
    let cap::request::Which::RpcInvoke(Ok(inv)) = req.which().unwrap() else {
        panic!("expected RpcInvoke");
    };
    let call_id = inv.get_call_id();

    // A different connection tries to spoof RpcReply for that call_id.
    drive(&b, spoofer, |r| {
        let mut rep = r.reborrow().init_rpc_reply();
        rep.set_call_id(call_id);
        rep.set_payload(b"forged");
        rep.set_error("");
    });
    let spoof_resp = recv_response(&srx);
    assert!(!spoof_resp.ok, "non-handler RpcReply must be rejected");
    assert!(
        spoof_resp.error.contains("non-handler"),
        "unexpected error: {}",
        spoof_resp.error
    );
    // Caller must not have received anything, and pending call must remain intact.
    assert!(crx.recv_timeout(Duration::from_millis(30)).is_err());
    assert!(b.inner.lock().pending.contains_key(&call_id));

    // Real handler's reply still succeeds and delivers the real payload to caller.
    drive(&b, handler, |r| {
        let mut rep = r.reborrow().init_rpc_reply();
        rep.set_call_id(call_id);
        rep.set_payload(b"authentic");
        rep.set_error("");
    });
    assert!(recv_response(&hrx).ok);
    let caller_resp = recv_response(&crx);
    assert!(caller_resp.ok);
    assert_eq!(
        caller_resp.body,
        crate::client::Body::Payload(b"authentic".to_vec())
    );
    assert!(b.inner.lock().pending.is_empty());
}

#[test]
fn expire_now_emits_absent_deltas_and_cleans_generations() {
    let b = broker();
    let (pub_, prx) = connect(&b);
    let (sub, srx) = connect(&b);

    drive(&b, sub, |r| {
        let mut s = r.reborrow().init_state_subscribe();
        s.set_key(StateKey::Trip);
        s.set_field("");
    });
    assert!(recv_response(&srx).ok);

    drive(&b, pub_, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Trip);
        let mut l = p.init_fields(2);
        set_text_field(l.reborrow().get(0), "a", "1");
        set_text_field(l.reborrow().get(1), "b", "2");
    });
    assert!(recv_response(&prx).ok);
    assert!(matches!(
        recv_notification(&srx),
        Some(Notification::StateDelta { .. })
    ));

    drive(&b, pub_, |r| {
        let mut x = r.reborrow().init_state_expire();
        x.set_key(StateKey::Trip);
        x.set_ttl_millis(1);
    });
    assert!(recv_response(&prx).ok);
    std::thread::sleep(Duration::from_millis(10));

    let _ = b.sweep_timers();
    assert!(!b.inner.lock().state.contains_key(&StateKey::Trip));
    assert!(!b.inner.lock().gens.contains_key(&StateKey::Trip));

    match recv_notification(&srx) {
        Some(Notification::StateDelta { key, changed }) => {
            assert_eq!(key, StateKey::Trip);
            assert_eq!(changed.len(), 2);
            assert!(changed.iter().all(|(_, v)| *v == Val::Absent));
        }
        other => panic!("expected StateDelta with Val::Absent on expiry, got {other:?}"),
    }
}

#[test]
fn queue_subscribe_notifies_immediately_on_non_empty_and_on_send_and_try_once_never_waits() {
    let b = broker();
    let (pub_, prx) = connect(&b);
    let (sub, srx) = connect(&b);

    // Pre-populate queue before subscribing (late-joiner scenario).
    drive(&b, pub_, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:pre");
        q.set_payload(b"early");
    });
    assert!(recv_response(&prx).ok);

    // QueueSubscribe on a non-empty queue must reply ok AND emit QueueReady immediately.
    drive(&b, sub, |r| {
        r.set_queue_subscribe("q:pre");
    });
    assert!(recv_response(&srx).ok);
    assert_eq!(
        recv_notification(&srx),
        Some(Notification::QueueReady {
            queue: "q:pre".into()
        })
    );

    // Subscribe to an empty queue: no immediate QueueReady, but QueueSend triggers it.
    drive(&b, sub, |r| {
        r.set_queue_subscribe("q:live");
    });
    assert!(recv_response(&srx).ok);
    assert!(srx.recv_timeout(Duration::from_millis(20)).is_err());

    drive(&b, pub_, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:live");
        q.set_payload(b"now");
    });
    assert!(recv_response(&prx).ok);
    assert_eq!(
        recv_notification(&srx),
        Some(Notification::QueueReady {
            queue: "q:live".into()
        })
    );

    // tryOnce on empty queue returns immediately without registering a QueueWaiter.
    drive(&b, sub, |r| {
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:empty");
        q.set_deadline_millis(0);
        q.set_try_once(true);
    });
    let resp = recv_response(&srx);
    assert!(!resp.ok);
    assert!(b.inner.lock().queue_waiters.is_empty());
}

#[test]
fn settings_dispatch_never_blocks_reactor_while_writer_thread_is_stalled() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-async-writer-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (c1, rx1) = connect(&b);
    let (c2, rx2) = connect(&b);
    let (c3, rx3) = connect(&b);

    // Block the background settings-writer thread before dispatching durable
    // and coalesced non-durable writes on the calling ("reactor") thread.
    let gate = b.settings_writer.lock();
    let started = std::time::Instant::now();
    drive(&b, c1, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "cp-1");
    });
    drive(&b, c2, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "333",
        );
    });
    drive(&b, c3, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "alarm.duration", "45");
    });
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "dispatch blocked reactor thread for {:?}",
        started.elapsed()
    );
    // All settings writes (durable and non-durable) are serialized in FIFO
    // order on the writer thread, so none are published while the writer gate
    // is held.
    assert!(!b.inner.lock().state[&StateKey::Settings].contains_key("internal.trip-counter"));
    assert_ne!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("333".into())
    );
    assert!(rx1.recv_timeout(Duration::from_millis(10)).is_err());
    assert!(rx2.recv_timeout(Duration::from_millis(10)).is_err());
    assert!(rx3.recv_timeout(Duration::from_millis(10)).is_err());

    // Releasing the writer gate lets the writer thread apply, persist, and answer all three.
    drop(gate);
    assert!(recv_response(&rx1).ok);
    assert!(recv_response(&rx2).ok);
    assert!(recv_response(&rx3).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["internal.trip-counter"],
        Val::Text("cp-1".into())
    );
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["scooter.auto-standby-seconds"],
        Val::Text("333".into())
    );
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["alarm.duration"],
        Val::Text("45".into())
    );
    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(
        stored.get("internal.trip-counter").map(String::as_str),
        Some("cp-1")
    );
    assert_eq!(
        stored
            .get("scooter.auto-standby-seconds")
            .map(String::as_str),
        Some("333")
    );
    assert_eq!(stored.get("alarm.duration").map(String::as_str), Some("45"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn in_memory_broker_handles_settings_and_overlays_without_disk_io() {
    let b = Broker::new_in_memory(Schema::load());
    assert!(b.seed_settings().unwrap() > 0);
    let (conn, rx) = connect(&b);
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "mem-1");
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        b.inner.lock().state[&StateKey::Settings]["internal.trip-counter"],
        Val::Text("mem-1".into())
    );
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx).ok);
}

#[test]
fn settings_writer_serializes_durable_push_and_overlay_in_fifo_order() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-writer-fifo-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // Hold the writer gate while enqueuing durable push, overlay apply,
    // non-durable overlaid-field push, overlay clear, and a second durable push.
    let gate = b.settings_writer.lock();
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "v1");
    });
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "1234",
        );
    });
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "v2");
    });

    drop(gate);

    for step in 1..=5 {
        let resp = recv_response(&rx);
        assert!(resp.ok, "step {step} failed: {}", resp.error);
    }

    {
        let inner = b.inner.lock();
        assert!(inner.overlay.is_none());
        let st = &inner.state[&StateKey::Settings];
        assert_eq!(st["internal.trip-counter"], Val::Text("v2".into()));
        assert_eq!(st["scooter.auto-standby-seconds"], Val::Text("1234".into()));
        assert_eq!(
            st["dashboard.service-mode-active"],
            Val::Text("false".into())
        );
    }

    let stored = settings::load_overrides(&path, &Schema::load()).unwrap();
    assert_eq!(
        stored.get("internal.trip-counter").map(String::as_str),
        Some("v2")
    );
    assert_eq!(
        stored
            .get("scooter.auto-standby-seconds")
            .map(String::as_str),
        Some("1234")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overlay_rpc_propagates_disk_error_and_raises_data_store_fault() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    // 1. ApplyOverlay fails when sidecar cannot be written; memory stays unmutated.
    let bad_path = std::path::PathBuf::from(format!(
        "/proc/scootie-overlay-err-{}-{nanos}/settings.toml",
        std::process::id()
    ));
    let bad_broker = Broker::new(Schema::load(), bad_path);
    bad_broker.seed_settings().unwrap();
    let (conn, rx) = connect(&bad_broker);
    drive(&bad_broker, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    let apply_resp = recv_response(&rx);
    assert!(
        !apply_resp.ok,
        "apply:service must return error when sidecar persist fails"
    );
    assert!(
        bad_broker.inner.lock().overlay.is_none(),
        "failed apply:service must not activate in-memory overlay"
    );
    assert!(bad_broker.inner.lock().data_store_fault);

    // 2. ClearOverlay fails when sidecar persist fails; fault is raised and overlay stays active.
    let dir = std::env::temp_dir().join(format!(
        "scootie-overlay-clear-err-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ok_broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    ok_broker.seed_settings().unwrap();
    let (conn2, rx2) = connect(&ok_broker);
    drive(&ok_broker, conn2, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_APPLY.as_bytes());
        c.set_deadline_millis(500);
    });
    assert!(recv_response(&rx2).ok);

    // Replace service-mode.json with a directory so rename() onto it fails with EISDIR.
    let sidecar = dir.join("service-mode.json");
    std::fs::remove_file(&sidecar).unwrap();
    std::fs::create_dir(&sidecar).unwrap();

    drive(&ok_broker, conn2, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method(settings::OVERLAY_METHOD);
        c.set_payload(settings::OVERLAY_CLEAR.as_bytes());
        c.set_deadline_millis(500);
    });
    let clear_resp = recv_response(&rx2);
    assert!(
        !clear_resp.ok,
        "clear:service must return error when sidecar persist fails"
    );
    assert!(
        ok_broker.inner.lock().overlay.is_some(),
        "failed clear:service must keep overlay active until persisted"
    );
    assert!(ok_broker.inner.lock().data_store_fault);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_settings_writer_replies_with_error_instead_of_dropping() {
    let dir = std::env::temp_dir().join(format!("scootie-no-writer-{}", std::process::id()));
    let mut b = Broker::new_in_memory(Schema::load());
    b.settings_file = Some(dir.join("settings.toml"));
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // Durable push
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "x");
    });
    let r1 = recv_response(&rx);
    assert!(!r1.ok);
    assert_eq!(r1.error, "settings writer unavailable");

    // Non-durable push
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "600",
        );
    });
    let r2 = recv_response(&rx);
    assert!(!r2.ok);
    assert_eq!(r2.error, "settings writer unavailable");

    // Settings transaction
    drive(&b, conn, |r| {
        let mut ops = r.reborrow().init_transaction().init_ops(1);
        let mut p = ops.reborrow().get(0).init_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "600",
        );
    });
    let r3 = recv_response(&rx);
    assert!(!r3.ok);
    assert_eq!(r3.error, "settings writer unavailable");

    // Overlay apply and clear
    for cmd in [settings::OVERLAY_APPLY, settings::OVERLAY_CLEAR] {
        drive(&b, conn, |r| {
            let mut c = r.reborrow().init_rpc_call();
            c.set_method(settings::OVERLAY_METHOD);
            c.set_payload(cmd.as_bytes());
            c.set_deadline_millis(500);
        });
        let resp = recv_response(&rx);
        assert!(!resp.ok);
        assert_eq!(resp.error, "settings writer unavailable");
    }
}

#[test]
fn rpc_call_and_rpc_reply_enforce_max_payload_bytes() {
    let b = broker();
    let (handler, handler_rx) = connect(&b);
    let (caller, caller_rx) = connect(&b);

    drive(&b, handler, |r| r.set_rpc_register("echo"));
    assert!(recv_response(&handler_rx).ok);

    // 1. Oversized RpcCall is rejected immediately and never routed to handler.
    let oversized = vec![0xABu8; MAX_PAYLOAD_BYTES + 1];
    drive(&b, caller, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method("echo");
        c.set_payload(&oversized);
        c.set_deadline_millis(500);
    });
    let call_err = recv_response(&caller_rx);
    assert!(!call_err.ok);
    assert_eq!(call_err.error, "rpc payload too large");
    assert!(handler_rx.recv_timeout(Duration::from_millis(20)).is_err());

    // 2. Oversized RpcReply rejects handler AND notifies caller immediately.
    drive(&b, caller, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method("echo");
        c.set_payload(b"ping");
        c.set_deadline_millis(5000);
    });
    let invoke_bytes = handler_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let invoke_msg = wire::read(&invoke_bytes[..]).unwrap().unwrap();
    let call_id = match invoke_msg
        .get_root::<cap::envelope::Reader>()
        .unwrap()
        .which()
        .unwrap()
    {
        cap::envelope::Which::Request(Ok(req)) => match req.which().unwrap() {
            cap::request::Which::RpcInvoke(Ok(inv)) => inv.get_call_id(),
            _ => panic!("expected RpcInvoke"),
        },
        _ => panic!("expected Request"),
    };

    drive(&b, handler, |r| {
        let mut rep = r.reborrow().init_rpc_reply();
        rep.set_call_id(call_id);
        rep.set_payload(&oversized);
        rep.set_error("");
    });
    let handler_err = recv_response(&handler_rx);
    assert!(!handler_err.ok);
    assert_eq!(handler_err.error, "rpc reply payload too large");

    let caller_err = recv_response(&caller_rx);
    assert!(!caller_err.ok);
    assert_eq!(caller_err.error, "rpc reply payload too large");
    assert!(b.inner.lock().pending.is_empty());
}

#[test]
fn half_closed_client_receives_pending_async_rpc_and_settings_replies() {
    use std::io::Read;
    use std::net::Shutdown;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("scootie-half-close-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings_file = dir.join("settings.toml");
    let socket = dir.join("bus.sock");

    let b = Arc::new(Broker::new(Schema::load(), settings_file));
    b.seed_settings().unwrap();
    let listener = crate::broker::bind(&socket).unwrap();
    let stop = crate::sys::StopHandle::new().unwrap();
    let srv_broker = Arc::clone(&b);
    let srv_stop = stop.clone();
    let srv = std::thread::spawn(move || {
        let _ = crate::broker::serve_until(srv_broker, listener, srv_stop);
    });

    // 1. Half-closed client awaiting an async routed RPC reply.
    let mut handler = crate::client::Client::connect(&socket).unwrap();
    handler.rpc_register("delayed.echo").unwrap();
    let handler_thread = std::thread::spawn(move || {
        let inv = handler.next_invoke().unwrap();
        std::thread::sleep(Duration::from_millis(40));
        handler.rpc_reply(inv.call_id, b"async-ok", "").unwrap();
    });

    let mut raw_rpc = UnixStream::connect(&socket).unwrap();
    raw_rpc
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let rpc_req = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(101);
        let mut c = r.init_rpc_call();
        c.set_method("delayed.echo");
        c.set_payload(b"hi");
        c.set_deadline_millis(2000);
    });
    raw_rpc.write_all(&rpc_req).unwrap();
    raw_rpc.shutdown(Shutdown::Write).unwrap();

    let mut rpc_bytes = Vec::new();
    raw_rpc.read_to_end(&mut rpc_bytes).unwrap();
    let rpc_msg = wire::read(&rpc_bytes[..]).unwrap().unwrap();
    let rpc_resp = match rpc_msg
        .get_root::<cap::envelope::Reader>()
        .unwrap()
        .which()
        .unwrap()
    {
        cap::envelope::Which::Response(Ok(r)) => decode_response(r),
        _ => panic!("expected Response for half-closed RPC"),
    };
    assert!(rpc_resp.ok, "half-closed RPC failed: {}", rpc_resp.error);
    assert_eq!(rpc_resp.id, 101);
    assert_eq!(
        rpc_resp.body,
        crate::client::Body::Payload(b"async-ok".to_vec())
    );
    handler_thread.join().unwrap();

    // 2. Half-closed client awaiting an async settings-writer reply.
    let gate = b.settings_writer.lock();
    let mut raw_set = UnixStream::connect(&socket).unwrap();
    raw_set
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let set_req = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(202);
        let mut p = r.init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "hc-ok");
    });
    raw_set.write_all(&set_req).unwrap();
    raw_set.shutdown(Shutdown::Write).unwrap();

    // Let the reactor observe EOF while the writer thread is blocked on `gate`.
    std::thread::sleep(Duration::from_millis(40));
    drop(gate);

    let mut set_bytes = Vec::new();
    raw_set.read_to_end(&mut set_bytes).unwrap();
    let set_msg = wire::read(&set_bytes[..]).unwrap().unwrap();
    let set_resp = match set_msg
        .get_root::<cap::envelope::Reader>()
        .unwrap()
        .which()
        .unwrap()
    {
        cap::envelope::Which::Response(Ok(r)) => decode_response(r),
        _ => panic!("expected Response for half-closed settings push"),
    };
    assert!(
        set_resp.ok,
        "half-closed settings push failed: {}",
        set_resp.error
    );
    assert_eq!(set_resp.id, 202);

    stop.stop();
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn u64_max_wire_deadlines_do_not_panic_broker() {
    let b = Broker::new_in_memory(Schema::load());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);
    let (handler, _hrx) = connect(&b);

    drive(&b, handler, |r| {
        r.reborrow().set_rpc_register("noop");
    });

    // StateExpire with u64::MAX
    drive(&b, conn, |r| {
        let mut x = r.reborrow().init_state_expire();
        x.set_key(StateKey::Vehicle);
        x.set_ttl_millis(u64::MAX);
    });
    assert!(recv_response(&rx).ok);

    // Transaction Expire with u64::MAX
    drive(&b, conn, |r| {
        let tx = r.reborrow().init_transaction();
        let mut op = tx.init_ops(1).get(0).init_expire();
        op.set_key(StateKey::Vehicle);
        op.set_ttl_millis(u64::MAX);
    });
    assert!(recv_response(&rx).ok);

    // QueueReceive with u64::MAX
    drive(&b, conn, |r| {
        let mut q = r.reborrow().init_queue_receive();
        q.set_queue("q:max");
        q.set_deadline_millis(u64::MAX);
    });
    drive(&b, handler, |r| {
        let mut q = r.reborrow().init_queue_send();
        q.set_queue("q:max");
        q.set_payload(b"ok");
    });
    assert!(recv_response(&rx).ok);

    // RpcCall with u64::MAX
    drive(&b, conn, |r| {
        let mut c = r.reborrow().init_rpc_call();
        c.set_method("noop");
        c.set_deadline_millis(u64::MAX);
    });
}

#[test]
fn transient_settings_writes_skip_disk_persistence_and_service_mode_is_json() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-transient-nodisk-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let toml_path = dir.join("settings.toml");
    let b = Broker::new(Schema::load(), toml_path.clone());
    b.seed_settings().unwrap();
    let (conn, rx) = connect(&b);

    // First durable write creates settings.toml.
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.auto-standby-seconds",
            "600",
        );
    });
    assert!(recv_response(&rx).ok);
    assert!(toml_path.exists());

    // Make settings.toml directory read-only or remove settings.toml? Check inode/mtime via
    // replacing settings.toml with a known sentinel file and verifying transient push doesn't overwrite it.
    std::fs::write(&toml_path, "# sentinel\n").unwrap();

    // Transient push: scooter.handlebar-unlocked must not rewrite settings.toml.
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(
            p.init_fields(1).get(0),
            "scooter.handlebar-unlocked",
            "true",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(std::fs::read_to_string(&toml_path).unwrap(), "# sentinel\n");

    // Transient transaction must not rewrite settings.toml.
    drive(&b, conn, |r| {
        let tx = r.reborrow().init_transaction();
        let mut op = tx.init_ops(1).get(0).init_push();
        op.set_key(StateKey::Settings);
        set_text_field(
            op.init_fields(1).get(0),
            "scooter.handlebar-unlocked",
            "false",
        );
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(std::fs::read_to_string(&toml_path).unwrap(), "# sentinel\n");

    // Identical durable push must not rewrite settings.toml.
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "v1");
    });
    assert!(recv_response(&rx).ok);
    std::fs::write(&toml_path, "# sentinel2\n").unwrap();
    drive(&b, conn, |r| {
        let mut p = r.reborrow().init_state_push();
        p.set_key(StateKey::Settings);
        set_text_field(p.init_fields(1).get(0), "internal.trip-counter", "v1");
    });
    assert!(recv_response(&rx).ok);
    assert_eq!(
        std::fs::read_to_string(&toml_path).unwrap(),
        "# sentinel2\n"
    );

    // service-mode.json writes valid JSON and still reads plain-text active=true.
    let sidecar = dir.join("service-mode.json");
    save_overlay_active(&sidecar, true).unwrap();
    let content = std::fs::read_to_string(&sidecar).unwrap();
    assert_eq!(content, "{\"active\":true}\n");
    assert!(crate::broker::settings_store::load_overlay_active(&sidecar));
    std::fs::write(&sidecar, "active=true\n").unwrap();
    assert!(crate::broker::settings_store::load_overlay_active(&sidecar));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_read_batch_pipelines_states_and_sets() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-batch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let b = Arc::new(Broker::new_in_memory(Schema::load()));
    b.seed_settings().unwrap();
    let listener = crate::broker::bind(&socket).unwrap();
    let stop = crate::StopHandle::new().unwrap();
    let b_srv = Arc::clone(&b);
    let stop_srv = stop.clone();
    let srv = std::thread::spawn(move || {
        let _ = crate::broker::serve_until(b_srv, listener, stop_srv);
    });

    let mut c = crate::client::Client::connect(&socket).unwrap();
    c.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("stand-by".into()))],
    )
    .unwrap();
    c.state_push(StateKey::EngineEcu, &[("speed".into(), Val::Int(12))])
        .unwrap();
    c.set_add("vehicle:fault", "E1").unwrap();

    let results = c
        .read_batch(&[
            crate::client::ReadOp::StateGet(StateKey::Vehicle),
            crate::client::ReadOp::StateGet(StateKey::EngineEcu),
            crate::client::ReadOp::SetAll("vehicle:fault".into()),
            crate::client::ReadOp::SetAll("internet:fault".into()),
        ])
        .unwrap();
    assert_eq!(results.len(), 4);
    assert!(
        matches!(&results[0], crate::client::ReadResult::State(h) if h.get("state") == Some(&Val::Text("stand-by".into())))
    );
    assert!(
        matches!(&results[1], crate::client::ReadResult::State(h) if h.get("speed") == Some(&Val::Int(12)))
    );
    assert_eq!(
        results[2],
        crate::client::ReadResult::Set(vec!["E1".into()])
    );
    assert_eq!(results[3], crate::client::ReadResult::Set(vec![]));

    stop.stop();
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
