//! Acceptance: multiple real clients round-trip every bus pattern through a
//! real `scootie-broker` child process.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{BusError, Client, Inbound, Notification, Op};
use scootie_bus::state_keys_capnp::StateKey;

static SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-it-{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct BrokerProc {
    child: Child,
    socket: PathBuf,
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker(dir: &Path, settings: &str) -> BrokerProc {
    let socket = dir.join("bus.sock");
    let settings_file = dir.join("settings.toml");
    std::fs::write(&settings_file, settings).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    BrokerProc { child, socket }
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

fn fields(pairs: &[(&str, Val)]) -> Vec<(String, Val)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

/// The full pattern round trip: every operation is exercised across multiple
/// clients talking to one real `scootie-broker` subprocess.
#[test]
fn bus_end_to_end_across_clients() {
    let dir = unique_dir("e2e");
    // The broker seeds from the file, so the value that lands in the state is
    // the file's override, not the 900 default.
    let broker = start_broker(&dir, "[scooter]\nauto-standby-seconds = 300\n");
    let mut c = connect(&broker.socket);

    // ---- settings state-ready barrier ------------------------------------------
    // The socket only exists after seeding, so a client that can connect can
    // never observe an unseeded settings state.
    let (ready, seeded) = c.status().expect("status");
    assert!(ready, "broker reported not-ready on a bound socket");
    assert!(seeded > 0, "no settings fields seeded");
    let settings = c.state_get(StateKey::Settings).expect("settings get");
    assert_eq!(
        settings.get("scooter.auto-standby-seconds"),
        Some(&Val::Text("300".to_string())),
        "seeded settings must carry the TOML value"
    );

    // ---- state: typed push, change detection, subscribe --------------------
    assert!(c.state_get(StateKey::Vehicle).unwrap().is_empty());
    let changed = c
        .state_push(
            StateKey::Vehicle,
            &fields(&[
                ("speed", Val::Int(42)),
                ("mode", Val::Text("parked".into())),
            ]),
        )
        .unwrap();
    assert_eq!(
        changed.len(),
        2,
        "first push changes both fields: {changed:?}"
    );
    let changed = c
        .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(42))]))
        .unwrap();
    assert!(
        changed.is_empty(),
        "an unchanged push must return an empty changed list: {changed:?}"
    );

    // Identical back-to-back writes still advance the generation (schema
    // `Field.generation`) but must not notify and must keep the reply's
    // `changed` list empty.
    c.state_subscribe(StateKey::Vehicle, "speed").unwrap();
    let (_, gens) = c.state_get_gen(StateKey::Vehicle).unwrap();
    let mut last = *gens.get("speed").expect("speed generation");
    for _ in 0..2 {
        let changed = c
            .state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(42))]))
            .unwrap();
        assert!(
            changed.is_empty(),
            "an equal write reported changed: {changed:?}"
        );
        let (_, gens) = c.state_get_gen(StateKey::Vehicle).unwrap();
        let gen = *gens.get("speed").expect("speed generation");
        assert!(
            gen > last,
            "generation must advance on an equal write: {gen} <= {last}"
        );
        last = gen;
    }
    // Only a real value change reaches the subscriber. Restore 42 so the
    // second client below observes `speed == 42`.
    for value in [43, 42] {
        c.state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(value))]))
            .unwrap();
        match c.next_notification().unwrap() {
            Notification::StateDelta { key, changed } => {
                assert_eq!(key, StateKey::Vehicle);
                assert_eq!(changed, fields(&[("speed", Val::Int(value))]));
            }
            other => panic!("expected the changed-value delta, got {other:?}"),
        }
    }

    c.state_subscribe(StateKey::Vehicle, "").unwrap();
    c.state_push(StateKey::Vehicle, &fields(&[("odo", Val::Int(7))]))
        .unwrap();
    match c.next_notification().unwrap() {
        Notification::StateDelta { key, changed } => {
            assert_eq!(key, StateKey::Vehicle);
            assert_eq!(changed, fields(&[("odo", Val::Int(7))]));
        }
        other => panic!("expected a state delta, got {other:?}"),
    }

    // ---- queue: send / blocking receive / deadline -------------------------
    c.queue_send("scooter:power", b"on").unwrap();
    assert_eq!(
        c.queue_receive("scooter:power", 2000).unwrap(),
        Some(b"on".to_vec())
    );
    // deadline on an empty queue
    let t0 = Instant::now();
    assert_eq!(c.queue_receive("scooter:empty", 200).unwrap(), None);
    assert!(
        t0.elapsed() >= Duration::from_millis(150),
        "receive returned early"
    );
    // leave one item for the second client to pick up
    c.queue_send("scooter:power", b"go").unwrap();

    // ---- topic -------------------------------------------------------------
    assert_eq!(c.topic_publish("ota:errors", b"boom", 200).unwrap(), 1);

    // ---- set + fault -------------------------------------------------------
    assert!(c.set_add("battery:0:fault", "E1").unwrap());
    assert!(
        !c.set_add("battery:0:fault", "E1").unwrap(),
        "add is idempotent"
    );
    assert!(c.set_has("battery:0:fault", "E1").unwrap());
    // fault raise/clear must be change-detecting: raising E1 again (already in
    // the set from the raw set_add above) emits nothing.
    assert!(!c.fault_raise("battery:0", "E1").unwrap());
    assert!(c.fault_clear("battery:0", "E1").unwrap());
    assert!(
        !c.fault_clear("battery:0", "E1").unwrap(),
        "clear is idempotent"
    );
    assert!(!c.set_has("battery:0:fault", "E1").unwrap());
    assert!(c.set_add("battery:0:fault", "E1").unwrap());

    // ---- seedIfAbsent: atomic, change-only ---------------------------------
    let seeded = c
        .seed_if_absent(
            StateKey::Vehicle,
            &fields(&[
                ("speed", Val::Int(999)),
                ("seeded-by-rust", Val::Text("yes".into())),
            ]),
        )
        .unwrap();
    assert_eq!(
        seeded,
        fields(&[("seeded-by-rust", Val::Text("yes".into()))])
    );
    assert_eq!(
        c.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(42)),
        "seedIfAbsent must never overwrite an existing value"
    );

    // ---- transaction: one atomic batch -------------------------------------
    c.transaction(&[
        scootie_bus::client::Op::Push(StateKey::Vehicle, fields(&[("batched", Val::Bool(true))])),
        scootie_bus::client::Op::SetAdd("tx:set".into(), "m1".into()),
        scootie_bus::client::Op::TopicPublish("tx:topic".into(), b"t1".to_vec(), 10),
    ])
    .unwrap();
    assert_eq!(
        c.state_get(StateKey::Vehicle).unwrap().get("batched"),
        Some(&Val::Bool(true))
    );
    assert!(c.set_has("tx:set", "m1").unwrap());

    // ---- settings write-on-change persistence ------------------------------
    let changed = c
        .state_push(
            StateKey::Settings,
            &fields(&[("scooter.auto-standby-seconds", Val::Text("450".into()))]),
        )
        .unwrap();
    assert_eq!(changed, vec!["scooter.auto-standby-seconds".to_string()]);
    let toml = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
    assert!(
        toml.contains("auto-standby-seconds = 450"),
        "settings write must be persisted to /data/settings.toml, got:\n{toml}"
    );

    // ---- schema rejects unknown keys and bad types at the boundary ---------
    let err = c
        .state_push(
            StateKey::Settings,
            &fields(&[("scooter.not-a-real-key", Val::Text("1".into()))]),
        )
        .unwrap_err();
    assert!(
        matches!(&err, BusError::Broker(msg) if msg.contains("unknown settings key")),
        "got {err:?}"
    );
    let err = c
        .state_push(
            StateKey::Settings,
            &fields(&[(
                "scooter.auto-standby-seconds",
                Val::Text("not-a-number".into()),
            )]),
        )
        .unwrap_err();
    assert!(
        matches!(&err, BusError::Broker(msg) if msg.contains("not an integer")),
        "got {err:?}"
    );

    // ---- keycard credentials live in the settings schema -------------------
    // A write to a keycard key must be ACCEPTED (not an unknown-key rejection)
    // and persisted like any other setting.
    let changed = c
        .state_push(
            StateKey::Settings,
            &fields(&[("keycard.authorized", Val::Text("04A1B2C3,9F".into()))]),
        )
        .unwrap();
    assert_eq!(changed, vec!["keycard.authorized".to_string()]);
    let toml = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
    assert!(
        toml.contains("authorized = \"04A1B2C3,9F\""),
        "keycard write must be accepted and persisted, got:\n{toml}"
    );

    // ---- `cellular.apn` is a settings key and publishes --------------------
    let changed = c
        .state_push(
            StateKey::Settings,
            &fields(&[("cellular.apn", Val::Text("internet.example".into()))]),
        )
        .unwrap();
    assert_eq!(changed, vec!["cellular.apn".to_string()]);
    assert!(
        scootie_bus::state_key_from_wire("wwan.nmconnection").is_none(),
        "no NetworkManager state key may exist"
    );
    let settings = c.state_get(StateKey::Settings).unwrap();
    assert_eq!(
        settings.get("cellular.apn"),
        Some(&Val::Text("internet.example".into()))
    );

    // ---- a second client reads client 1's writes and writes back -----------
    let mut peer = connect(&broker.socket);
    assert_eq!(
        peer.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(42))
    );
    assert_eq!(
        peer.queue_receive("scooter:power", 2000).unwrap(),
        Some(b"go".to_vec())
    );
    peer.state_push(
        StateKey::Dashboard,
        &fields(&[("ready", Val::Text("true".into()))]),
    )
    .unwrap();
    peer.set_add("battery:0:fault", "E2").unwrap();
    peer.transaction(&[
        Op::Push(
            StateKey::Dashboard,
            fields(&[("tx", Val::Text("1".into()))]),
        ),
        Op::SetAdd("peer:tx".into(), "a".into()),
    ])
    .unwrap();
    peer.queue_send("scooter:update", b"peer-cmd").unwrap();

    // ---- client 1 reads what the peer wrote --------------------------------
    assert_eq!(
        c.state_get(StateKey::Dashboard).unwrap().get("ready"),
        Some(&Val::Text("true".into()))
    );
    let all = c.set_all("battery:0:fault").unwrap();
    assert!(
        all.contains(&"E1".to_string()) && all.contains(&"E2".to_string()),
        "{all:?}"
    );
    assert_eq!(
        c.state_get(StateKey::Dashboard).unwrap().get("tx"),
        Some(&Val::Text("1".into()))
    );
    assert!(c.set_has("peer:tx", "a").unwrap());
    assert_eq!(
        c.queue_receive("scooter:update", 2000).unwrap(),
        Some(b"peer-cmd".to_vec())
    );

    // ---- RPC across clients, with deadlines --------------------------------
    let sock = broker.socket.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let rpc_server = std::thread::spawn(move || {
        let mut srv = connect(&sock);
        srv.rpc_register("motion.getCalibration").unwrap();
        let _ = ready_tx.send(());
        for _ in 0..2 {
            let invoke = match srv.read().unwrap() {
                Inbound::Invoke(inv) => inv,
                other => panic!("expected RpcInvoke, got {other:?}"),
            };
            if invoke.payload == b"slow" {
                std::thread::sleep(Duration::from_millis(600));
            }
            let _ = srv.rpc_reply(invoke.call_id, b"cal:42", "");
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("rpc server ready");
    let cal = c
        .rpc_call("motion.getCalibration", b"fast", 3000)
        .expect("rpc under deadline");
    assert_eq!(cal, b"cal:42");
    let slow = c.rpc_call("motion.getCalibration", b"slow", 300);
    assert_eq!(
        slow.unwrap_err(),
        BusError::Broker("rpc deadline exceeded".into())
    );
    rpc_server.join().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

/// An empty settings file acts as a factory reset — defaults only.
#[test]
fn settings_factory_reset_seeds_defaults() {
    let dir = unique_dir("factory-reset");
    let broker = start_broker(&dir, "[scooter]\n");
    let mut c = connect(&broker.socket);
    let settings = c.state_get(StateKey::Settings).unwrap();
    assert_eq!(
        settings.get("scooter.auto-standby-seconds"),
        Some(&Val::Text("900".to_string())),
        "empty section must fall back to the schema default"
    );
    // 16 of the 75 schema keys carry no default, so 59 are seeded.
    assert_eq!(settings.len(), 59, "every defaulted schema key is seeded");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An upgrade path: a device still carrying the removed
/// `updates.<c>.method` key in `/data/settings.toml` must boot healthy and
/// lose only that key — the plan decides delta/full, the store is not a fault.
#[test]
fn a_removed_settings_key_is_dropped_not_a_store_fault() {
    let dir = unique_dir("set-removed-key");
    let broker = start_broker(&dir, "[updates.mdb]\nmethod = \"full\"\n");
    let mut c = connect(&broker.socket);
    let settings = c.state_get(StateKey::Settings).unwrap();
    assert!(
        !settings.contains_key("updates.mdb.method"),
        "the removed key must not be seeded: {settings:?}"
    );
    assert_eq!(
        settings.get("updates.mdb.dry-run"),
        Some(&Val::Text("false".to_string())),
        "the rest of the section still seeds its defaults"
    );
    let system = c.state_get(StateKey::System).unwrap();
    assert_eq!(
        system.get("settings-store-health"),
        Some(&Val::Text("healthy".to_string())),
        "an unknown-in-schema key is ignored, not an unreadable store"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn composable_bus_traits_work_for_both_client_and_mirrored_client() {
    use scootie_bus::{
        DisconnectPolicy, FaultBus, MirrorMeta, MirroredClient, QueueBus, RpcBus, SetBus, StateBus,
        StateMirror, StatusBus, TopicBus, TransactionBus,
    };

    fn exercise<B>(bus: &mut B, expect_mirror: bool)
    where
        B: StateBus
            + QueueBus
            + SetBus
            + TopicBus
            + FaultBus
            + RpcBus
            + TransactionBus
            + StatusBus
            + MirrorMeta,
    {
        let (ready, seeded) = bus.status().unwrap();
        assert!(ready && seeded > 0);
        bus.state_push(StateKey::Vehicle, &fields(&[("speed", Val::Int(12))]))
            .unwrap();
        assert_eq!(
            bus.state_get_fresh(StateKey::Vehicle).unwrap().get("speed"),
            Some(&Val::Int(12))
        );
        assert!(bus.set_add("trait:set", "m1").unwrap());
        assert!(bus.set_has("trait:set", "m1").unwrap());
        assert!(bus
            .set_all("trait:set")
            .unwrap()
            .contains(&"m1".to_string()));
        assert!(bus.set_remove("trait:set", "m1").unwrap());
        bus.queue_send("trait:q", b"hi").unwrap();
        assert_eq!(
            bus.queue_try_receive("trait:q").unwrap(),
            Some(b"hi".to_vec())
        );
        assert_eq!(bus.queue_try_receive("trait:q").unwrap(), None);
        assert!(bus.topic_publish("trait:t", b"e1", 10).unwrap() >= 1);
        assert!(bus.fault_raise("trait", "F1").unwrap());
        assert!(bus.fault_clear("trait", "F1").unwrap());
        bus.transaction(&[Op::Push(StateKey::Trip, fields(&[("tx", Val::Bool(true))]))])
            .unwrap();
        assert!(bus.try_next_invoke().unwrap().is_none());
        if expect_mirror {
            assert!(bus.mirror_generation() > 0);
            assert!(bus.take_dirty_states().is_some());
            assert!(bus.take_dirty_sets().is_some());
            assert!(bus.take_dirty_queues().is_some());
        } else {
            assert_eq!(bus.mirror_generation(), 0);
            assert!(bus.take_dirty_states().is_none());
            assert!(bus.take_dirty_sets().is_none());
            assert!(bus.take_dirty_queues().is_none());
        }
    }

    let dir = unique_dir("traits");
    let broker = start_broker(&dir, "[scooter]\n");

    let mut raw = connect(&broker.socket);
    exercise(&mut raw, false);

    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .set("trait:set")
        .queue("trait:q")
        .build();
    let mut mirrored = MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .sync_own_writes(Duration::from_millis(500))
        .connect(&broker.socket)
        .unwrap();
    exercise(&mut mirrored, true);

    drop(mirrored);
    drop(raw);
    let _ = std::fs::remove_dir_all(&dir);
}
