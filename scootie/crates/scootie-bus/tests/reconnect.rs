//! Exercise real executable/socket failure seams, not a fake Client.
use scootie_bus::broker::Val;
use scootie_bus::client::{BusError, Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Rig {
    dir: PathBuf,
    child: Option<Child>,
}
impl Rig {
    fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bus-recover-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, child: None }
    }
    fn path(&self) -> PathBuf {
        self.dir.join("bus.sock")
    }
    fn start(&mut self) {
        let _ = std::fs::remove_file(self.path());
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
                .args([
                    "--socket",
                    self.path().to_str().unwrap(),
                    "--settings-file",
                    self.dir.join("settings.toml").to_str().unwrap(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            if Client::connect(&self.path()).is_ok() {
                break;
            }
            assert!(Instant::now() < limit, "broker did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn restart_restores_owned_state_sets_and_subscription_without_replaying_commands() {
    let mut rig = Rig::new();
    rig.start();
    let mut owner = Client::connect(&rig.path()).unwrap();
    let mut observer = Client::connect(&rig.path()).unwrap();
    owner
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("parked".into()))],
        )
        .unwrap();
    owner.set_add("power:inhibits", "battery-test").unwrap();
    observer
        .state_subscribe(StateKey::Vehicle, "state")
        .unwrap();
    owner.queue_send("scooter:horn", b"on").unwrap();
    rig.stop();
    assert!(owner.status().is_err());
    assert!(observer.status().is_err());
    // Repeated calls during outage cannot each block for a full timeout.
    let before = Instant::now();
    for _ in 0..50 {
        assert!(owner.status().is_err());
    }
    assert!(before.elapsed() < Duration::from_millis(100));
    rig.start();
    std::thread::sleep(Duration::from_millis(120));
    observer.status().unwrap(); // restores subscription
    owner.status().unwrap(); // restores state and inhibitor
    assert_eq!(owner.generation(), 2);
    assert_eq!(
        observer.state_get(StateKey::Vehicle).unwrap().get("state"),
        Some(&Val::Text("parked".into()))
    );
    assert!(observer.set_has("power:inhibits", "battery-test").unwrap());
    assert_eq!(observer.queue_receive("scooter:horn", 1).unwrap(), None);
    assert!(matches!(
        observer.next_notification().unwrap(),
        Notification::StateDelta {
            key: StateKey::Vehicle,
            ..
        }
    ));
}

#[test]
fn partial_reply_has_a_total_deadline_and_uncertain_queue_send_is_not_retried() {
    let mut rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = scootie_bus::wire::read(&mut socket).unwrap().unwrap();
        socket.write_all(&[0]).unwrap(); // incomplete Cap'n Proto frame
        std::thread::sleep(Duration::from_millis(500));
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_io_timeout(Duration::from_millis(30));
    let before = Instant::now();
    assert!(client.queue_send("scooter:horn", b"on").is_err());
    assert!(
        before.elapsed() < Duration::from_millis(300),
        "partial response exceeded deadline"
    );
    peer.join().unwrap();
    rig.start();
    client.status().unwrap();
    assert_eq!(client.queue_receive("scooter:horn", 1).unwrap(), None);
}

#[test]
fn expired_publications_are_not_resurrected_on_reconnect() {
    let mut rig = Rig::new();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    client
        .state_push(StateKey::Trip, &[("ready".into(), Val::Bool(true))])
        .unwrap();
    client.state_expire(StateKey::Trip, 10).unwrap();
    rig.stop();
    assert!(client.status().is_err());
    rig.start();
    std::thread::sleep(Duration::from_millis(120));
    assert!(client.state_get(StateKey::Trip).unwrap().is_empty());
}

#[test]
fn a_reconnected_battery_must_reconfirm_off_before_pm_can_sleep() {
    let mut rig = Rig::new();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    client
        .state_push(
            StateKey::Battery0,
            &[("power-confirmed-off".into(), Val::Bool(true))],
        )
        .unwrap();
    rig.stop();
    assert!(client.status().is_err());
    rig.start();
    std::thread::sleep(Duration::from_millis(120));
    let hash = client.state_get(StateKey::Battery0).unwrap();
    assert_eq!(hash.get("power-confirmed-off"), Some(&Val::Bool(false)));
    client
        .state_push(
            StateKey::Battery0,
            &[("power-confirmed-off".into(), Val::Bool(true))],
        )
        .unwrap();
    assert_eq!(
        client
            .state_get(StateKey::Battery0)
            .unwrap()
            .get("power-confirmed-off"),
        Some(&Val::Bool(true))
    );
}

#[test]
fn corrupt_or_missing_provisioned_settings_never_report_factory_health() {
    let mut rig = Rig::new();
    std::fs::write(rig.dir.join("settings.toml"), "[keycard\nmasters = broken").unwrap();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    assert_eq!(
        client
            .state_get(StateKey::System)
            .unwrap()
            .get("settings-store-health"),
        Some(&Val::Text("recovery-required".into()))
    );
    rig.stop();
    std::fs::remove_file(rig.dir.join("settings.toml.bad")).unwrap();
    std::fs::write(rig.dir.join("settings.toml.provisioned"), "").unwrap();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    assert_eq!(
        client
            .state_get(StateKey::System)
            .unwrap()
            .get("settings-store-health"),
        Some(&Val::Text("recovery-required".into()))
    );
    // A degraded boot may have saved defaults. They are not provisioning proof.
    rig.stop();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    assert_eq!(
        client
            .state_get(StateKey::System)
            .unwrap()
            .get("settings-store-health"),
        Some(&Val::Text("recovery-required".into()))
    );
}

#[test]
fn work_budget_skips_io_preserves_session_and_flushes_latest_owned_intent() {
    use scootie_bus::client::Op;
    let mut rig = Rig::new();
    rig.start();
    let mut owner = Client::connect(&rig.path()).unwrap();
    let mut observer = Client::connect(&rig.path()).unwrap();
    owner.set_work_deadline(Some(Instant::now()));
    let started = Instant::now();
    for n in 0..100 {
        assert!(owner
            .state_push(StateKey::Vehicle, &[("speed".into(), Val::Int(n))])
            .is_err());
    }
    assert!(owner.set_add("power:inhibits", "budget-owner").is_err());
    assert!(owner
        .transaction(&[
            Op::Push(
                StateKey::Alarm,
                vec![("status".into(), Val::Text("armed".into()))]
            ),
            Op::TopicPublish(
                "budget:nonidempotent".into(),
                b"must-not-replay".to_vec(),
                10
            )
        ])
        .is_err());
    assert!(owner.queue_send("scooter:horn", b"on").is_err());
    assert!(started.elapsed() < Duration::from_millis(100));
    assert!(!observer
        .state_get(StateKey::Vehicle)
        .unwrap()
        .contains_key("speed"));
    owner.set_work_deadline(None);
    owner.status().unwrap(); // flush pending owned values on the same session
    assert_eq!(
        owner.generation(),
        1,
        "a pre-send budget expiry must not disconnect"
    );
    assert_eq!(
        observer.state_get(StateKey::Vehicle).unwrap().get("speed"),
        Some(&Val::Int(99))
    );
    assert_eq!(
        observer.state_get(StateKey::Alarm).unwrap().get("status"),
        Some(&Val::Text("armed".into()))
    );
    assert!(observer.set_has("power:inhibits", "budget-owner").unwrap());
    assert_eq!(observer.queue_receive("scooter:horn", 1).unwrap(), None);
    assert_eq!(
        observer
            .topic_publish("budget:nonidempotent", b"probe", 10)
            .unwrap(),
        1
    );
}

#[test]
fn acknowledged_newer_value_supersedes_deferred_value_without_reconnect() {
    let mut rig = Rig::new();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now()));
    assert!(client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("parked".into()))]
        )
        .is_err());
    assert!(client.set_add("power:inhibits", "released-owner").is_err());
    client.set_work_deadline(None);
    client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("ready-to-drive".into()))],
        )
        .unwrap();
    client
        .set_remove("power:inhibits", "released-owner")
        .unwrap();
    client.status().unwrap();
    assert_eq!(
        client.state_get(StateKey::Vehicle).unwrap().get("state"),
        Some(&Val::Text("ready-to-drive".into()))
    );
    assert!(!client.set_has("power:inhibits", "released-owner").unwrap());
    assert_eq!(client.generation(), 1);
}

#[test]
fn deferred_off_proof_is_valid_on_same_session_but_invalid_after_restart() {
    let mut rig = Rig::new();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now()));
    assert!(client
        .state_push(
            StateKey::Battery0,
            &[("power-confirmed-off".into(), Val::Bool(true))]
        )
        .is_err());
    client.set_work_deadline(None);
    assert_eq!(
        client
            .state_get(StateKey::Battery0)
            .unwrap()
            .get("power-confirmed-off"),
        Some(&Val::Bool(true))
    );
    rig.stop();
    assert!(client.status().is_err());
    rig.start();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        client
            .state_get(StateKey::Battery0)
            .unwrap()
            .get("power-confirmed-off"),
        Some(&Val::Bool(false))
    );
}

#[test]
fn a_work_deadline_is_shared_across_multiple_exchanges() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        for _ in 0..2 {
            let msg = scootie_bus::wire::read(&mut socket).unwrap().unwrap();
            let envelope = msg
                .get_root::<scootie_bus::bus_capnp::envelope::Reader<'_>>()
                .unwrap();
            let scootie_bus::bus_capnp::envelope::Which::Request(request) =
                envelope.which().unwrap()
            else {
                panic!("request")
            };
            let id = request.unwrap().get_id();
            std::thread::sleep(Duration::from_millis(40));
            let bytes = scootie_bus::wire::encode(|e| {
                let mut r = e.init_response();
                r.set_id(id);
                r.set_ok(true);
                let mut status = r.init_status();
                status.set_settings_ready(true);
            });
            let _ = socket.write_all(&bytes);
        }
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_io_timeout(Duration::from_secs(2));
    let start = Instant::now();
    client.set_work_deadline(Some(start + Duration::from_millis(65)));
    client.status().unwrap();
    assert!(client.status().is_err());
    assert!(client.status().is_err());
    assert!(start.elapsed() < Duration::from_millis(250));
    peer.join().unwrap();
}

#[test]
fn concurrent_invocations_survive_registration_and_reply_acknowledgements() {
    use scootie_bus::{bus_capnp as cap, client::Inbound, wire};
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        // Deliberately deliver each invocation before its unrelated response;
        // this ordering is valid when multiple callers share one provider.
        for call_id in [101, 102] {
            let msg = wire::read(&mut socket).unwrap().unwrap();
            let envelope = msg.get_root::<cap::envelope::Reader<'_>>().unwrap();
            let cap::envelope::Which::Request(request) = envelope.which().unwrap() else {
                panic!("request")
            };
            let request = request.unwrap();
            if call_id == 101 {
                assert!(matches!(
                    request.which().unwrap(),
                    cap::request::Which::RpcRegister(_)
                ));
            } else {
                let cap::request::Which::RpcReply(reply) = request.which().unwrap() else {
                    panic!("reply")
                };
                assert_eq!(reply.unwrap().get_call_id(), 101);
            }
            socket
                .write_all(&wire::encode(|e| {
                    let mut invoke = e.init_request().init_rpc_invoke();
                    invoke.set_call_id(call_id);
                    invoke.set_method("concurrency.test");
                    invoke.set_payload(b"request");
                }))
                .unwrap();
            socket
                .write_all(&wire::encode(|e| {
                    let mut response = e.init_response();
                    response.set_id(request.get_id());
                    response.set_ok(true);
                }))
                .unwrap();
        }
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.rpc_register("concurrency.test").unwrap();
    let Inbound::Invoke(first) = client.read().unwrap() else {
        panic!("first invocation")
    };
    assert_eq!(first.call_id, 101);
    client.rpc_reply(first.call_id, b"complete", "").unwrap();
    let Inbound::Invoke(second) = client.read().unwrap() else {
        panic!("second invocation")
    };
    assert_eq!(second.call_id, 102);
    assert_eq!(second.payload, b"request");
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn new_publication_drops_expired_deferred_fields_and_their_old_expiry() {
    use scootie_bus::client::Op;
    let mut rig = Rig::new();
    rig.start();
    let mut owner = Client::connect(&rig.path()).unwrap();
    owner.set_work_deadline(Some(Instant::now()));
    assert!(owner
        .transaction(&[
            Op::Push(StateKey::Trip, vec![("obsolete".into(), Val::Bool(true))]),
            Op::Expire(StateKey::Trip, 10),
        ])
        .is_err());
    std::thread::sleep(Duration::from_millis(20));
    owner.set_work_deadline(None);
    owner
        .state_push(StateKey::Trip, &[("fresh".into(), Val::Bool(true))])
        .unwrap();
    let hash = owner.state_get(StateKey::Trip).unwrap(); // flushes pending work
    assert!(
        !hash.contains_key("obsolete"),
        "expired deferred fields were resurrected"
    );
    assert_eq!(hash.get("fresh"), Some(&Val::Bool(true)));
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(
        owner.state_get(StateKey::Trip).unwrap().get("fresh"),
        Some(&Val::Bool(true)),
        "the old deferred expiry deleted the fresh publication"
    );
    assert_eq!(owner.generation(), 1);
}

fn request_kind(socket: &mut std::os::unix::net::UnixStream) -> (u64, String) {
    use scootie_bus::{bus_capnp as cap, wire};
    let msg = wire::read(socket).unwrap().unwrap();
    let envelope = msg.get_root::<cap::envelope::Reader>().unwrap();
    let cap::envelope::Which::Request(request) = envelope.which().unwrap() else {
        panic!("request")
    };
    let request = request.unwrap();
    let kind = match request.which().unwrap() {
        cap::request::Which::QueueReceive(q) => format!(
            "queue:{}",
            q.unwrap().get_queue().unwrap().to_str().unwrap()
        ),
        cap::request::Which::QueueSend(q) => {
            format!("send:{}", q.unwrap().get_queue().unwrap().to_str().unwrap())
        }
        cap::request::Which::StateGet(q) => format!("get:{:?}", q.unwrap().get_key().unwrap()),
        cap::request::Which::Status(_) => "status".into(),
        cap::request::Which::StatePush(push) => {
            let push = push.unwrap();
            let field = push.get_fields().unwrap().get(0);
            let cap::value::Which::Integer(value) = field.get_value().unwrap().which().unwrap()
            else {
                panic!("integer")
            };
            format!("push:{value}")
        }
        cap::request::Which::TopicSubscribe(_) => "subscribe".into(),
        _ => "other".into(),
    };
    (request.get_id(), kind)
}

fn status_reply(id: u64) -> Vec<u8> {
    scootie_bus::wire::encode(|e| {
        let mut response = e.init_response();
        response.set_id(id);
        response.set_ok(true);
        response.init_status().set_settings_ready(true);
    })
}

#[test]
fn delayed_destructive_receive_survives_partial_frame_and_other_operations() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "queue:first");
        let reply = scootie_bus::wire::encode(|e| {
            let mut response = e.init_response();
            response.set_id(id);
            response.set_ok(true);
            response.set_payload(b"one command");
        });
        socket.write_all(&reply[..3]).unwrap(); // partial segment-table header
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.write_all(&reply[3..]).unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "queue:second");
        socket
            .write_all(&scootie_bus::wire::encode(|e| {
                let mut response = e.init_response();
                response.set_id(id);
                response.set_ok(true);
                response.set_payload(b"other command");
            }))
            .unwrap();
        // The retained first payload is consumed locally exactly once; only
        // the following receive may ask the broker for another command.
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "queue:first");
        socket
            .write_all(&scootie_bus::wire::encode(|e| {
                let mut response = e.init_response();
                response.set_id(id);
                response.set_ok(false);
            }))
            .unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    let error = client.queue_receive("first", 1).unwrap_err();
    assert_eq!(error, BusError::WorkBudgetExhausted);
    assert!(client.work_pending());
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(
        client.queue_receive("second", 1).unwrap(),
        Some(b"other command".to_vec())
    );
    assert_eq!(
        client.queue_receive("first", 1).unwrap(),
        Some(b"one command".to_vec())
    );
    assert_eq!(client.queue_receive("first", 1).unwrap(), None);
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn delayed_read_and_split_notification_resume_without_another_query() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "get:Vehicle");
        let notification = scootie_bus::wire::encode(|e| {
            let mut topic = e.init_notify().init_topic_entry();
            topic.set_topic("test");
            topic.set_seq(7);
            topic.set_payload(b"notification");
        });
        socket.write_all(&notification[..5]).unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        let reply = scootie_bus::wire::encode(|e| {
            let mut response = e.init_response();
            response.set_id(id);
            response.set_ok(true);
            let mut field = response.init_hash().init_fields(1).get(0);
            field.set_name("speed");
            field.set_generation(42);
            field.init_value().set_integer(17);
        });
        socket.write_all(&notification[5..]).unwrap();
        socket.write_all(&reply).unwrap();
        // Resuming state_get consumes its completed reply; no fresh get.
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(
        client.state_get(StateKey::Vehicle).unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    let (hash, generations) = client.state_get_gen(StateKey::Vehicle).unwrap();
    assert_eq!(hash.get("speed"), Some(&Val::Int(17)));
    assert_eq!(generations.get("speed"), Some(&42));
    assert!(matches!(
        client.next_notification().unwrap(),
        Notification::TopicEntry { seq: 7, .. }
    ));
    client.status().unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn later_write_invalidates_an_old_completed_ack_for_the_same_field() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        for value in [1, 2, 1] {
            let (id, kind) = request_kind(&mut socket);
            assert_eq!(kind, format!("push:{value}"));
            if id == 1 {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            socket
                .write_all(&scootie_bus::wire::encode(|e| {
                    let mut response = e.init_response();
                    response.set_id(id);
                    response.set_ok(true);
                    response.init_changed(0);
                }))
                .unwrap();
        }
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(
        client
            .state_push(StateKey::Trip, &[("count".into(), Val::Int(1))])
            .unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client
        .state_push(StateKey::Trip, &[("count".into(), Val::Int(2))])
        .unwrap();
    client
        .state_push(StateKey::Trip, &[("count".into(), Val::Int(1))])
        .unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn time_between_scheduling_slices_counts_toward_the_absolute_io_deadline() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        assert_eq!(request_kind(&mut socket).1, "send:command");
        socket.write_all(&[0]).unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_io_timeout(Duration::from_millis(60));
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(
        client.queue_send("command", b"once").unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    std::thread::sleep(Duration::from_millis(70));
    client.set_work_deadline(None);
    let before = Instant::now();
    assert_eq!(client.status().unwrap_err(), BusError::Timeout);
    assert!(before.elapsed() < Duration::from_millis(30));
    assert!(!client.work_pending());
    assert!(matches!(
        client.status().unwrap_err(),
        BusError::Disconnected(ref msg) if msg.contains("reconnect pending")
    ));
    release.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn partial_transmit_resumes_initial_bytes_once_before_next_request() {
    use scootie_bus::{bus_capnp as cap, wire};
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        let message = wire::read(&mut socket).unwrap().unwrap();
        let envelope = message.get_root::<cap::envelope::Reader>().unwrap();
        let cap::envelope::Which::Request(request) = envelope.which().unwrap() else {
            panic!("request")
        };
        let request = request.unwrap();
        let cap::request::Which::QueueSend(send) = request.which().unwrap() else {
            panic!("queue send")
        };
        let send = send.unwrap();
        let payload = send.get_payload().unwrap();
        assert_eq!(payload.len(), 4 * 1024 * 1024);
        assert!(payload.iter().all(|byte| *byte == 0x5a));
        socket
            .write_all(&wire::encode(|e| {
                let mut response = e.init_response();
                response.set_id(request.get_id());
                response.set_ok(true);
            }))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    // Large serialization itself may consume time on a loaded host; the
    // socket remains unread until after the scheduling slice has yielded.
    client.set_io_timeout(Duration::from_secs(2));
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(50)));
    let error = client
        .queue_send("large-once", &vec![0x5a; 4 * 1024 * 1024])
        .unwrap_err();
    assert_eq!(error, BusError::WorkBudgetExhausted);
    assert!(
        client.work_pending(),
        "must retain an actually transmitted prefix"
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn delayed_restore_ack_advances_subscription_without_replaying_it() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        let (id, kind) = request_kind(&mut first);
        assert_eq!(kind, "subscribe");
        first.write_all(&status_reply(id)).unwrap();
        drop(first);
        let (mut restored, _) = listener.accept().unwrap();
        restored
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut restored);
        assert_eq!(kind, "subscribe");
        let reply = status_reply(id);
        restored.write_all(&reply[..3]).unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        restored.write_all(&reply[3..]).unwrap();
        // A successful delayed restore must advance its index. Reissuing a
        // topic subscription would replay retained stream entries from seq0.
        let (id, kind) = request_kind(&mut restored);
        assert_eq!(kind, "status");
        restored.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.topic_subscribe("test", 0).unwrap();
    assert!(client.status().is_err());
    std::thread::sleep(Duration::from_millis(120));
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(client.status().unwrap_err(), BusError::WorkBudgetExhausted);
    assert!(client.work_pending());
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(client.generation(), 2);
    peer.join().unwrap();
}

#[test]
fn delayed_expiry_flush_ack_clears_initial_intent_not_rewritten_ttl() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "other"); // flush transaction
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.write_all(&status_reply(id)).unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status", "expiry flush repeated");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now()));
    assert!(client.state_expire(StateKey::Trip, 5_000).is_err());
    std::thread::sleep(Duration::from_millis(20)); // remaining TTL differs from initial intent
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(client.status().unwrap_err(), BusError::WorkBudgetExhausted);
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn late_definite_rejection_never_replays_tentative_owned_state_after_reconnect() {
    use scootie_bus::client::Op;
    let mut rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "other");
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        socket
            .write_all(&scootie_bus::wire::encode(|e| {
                let mut response = e.init_response();
                response.set_id(id);
                response.set_ok(false);
                response.set_error("transaction rejected");
            }))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    let ops = [
        Op::Push(
            StateKey::Trip,
            vec![("never-accepted".into(), Val::Bool(true))],
        ),
        Op::TopicPublish("rejected".into(), b"side effect".to_vec(), 10),
    ];
    assert_eq!(
        client.transaction(&ops).unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    peer.join().unwrap();
    assert!(client.status().is_err());
    rig.start();
    std::thread::sleep(Duration::from_millis(120));
    assert!(!client
        .state_get(StateKey::Trip)
        .unwrap()
        .contains_key("never-accepted"));
}

#[test]
fn delayed_expiry_flush_ack_preserves_a_newer_identical_ttl_refresh() {
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "other");
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.write_all(&status_reply(id)).unwrap();
        // The newer identical TTL is a new lifetime, requiring its own flush.
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "other", "new TTL refresh was erased by old ACK");
        socket.write_all(&status_reply(id)).unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_work_deadline(Some(Instant::now()));
    assert!(client.state_expire(StateKey::Trip, 5_000).is_err());
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(client.status().unwrap_err(), BusError::WorkBudgetExhausted);
    // The first flush is still in flight; the expired slice queues a later
    // refresh with the exact same public API arguments.
    assert_eq!(
        client.state_expire(StateKey::Trip, 5_000).unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}

#[test]
fn delayed_rejected_transaction_preserves_newer_identical_fault_raise() {
    use scootie_bus::client::Op;
    let rig = Rig::new();
    let listener = UnixListener::bind(rig.path()).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "other");
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
        socket
            .write_all(&scootie_bus::wire::encode(|e| {
                let mut response = e.init_response();
                response.set_id(id);
                response.set_ok(false);
                response.set_error("transaction rejected");
            }))
            .unwrap();
        let message = scootie_bus::wire::read(&mut socket).unwrap().unwrap();
        use scootie_bus::bus_capnp as cap;
        let envelope = message.get_root::<cap::envelope::Reader>().unwrap();
        let cap::envelope::Which::Request(request) = envelope.which().unwrap() else {
            panic!("request")
        };
        let request = request.unwrap();
        let cap::request::Which::Transaction(transaction) = request.which().unwrap() else {
            panic!("new fault intent was erased")
        };
        let operations = transaction.unwrap().get_ops().unwrap();
        assert_eq!(operations.len(), 1);
        let cap::op::Which::FaultRaise(fault) = operations.get(0).which().unwrap() else {
            panic!("fault raise")
        };
        assert_eq!(
            fault.unwrap().get_code().unwrap().to_str().unwrap(),
            "newer"
        );
        socket.write_all(&status_reply(request.get_id())).unwrap();
        let (id, kind) = request_kind(&mut socket);
        assert_eq!(kind, "status");
        socket.write_all(&status_reply(id)).unwrap();
    });
    let mut client = Client::connect(&rig.path()).unwrap();
    let ops = [
        Op::FaultRaise {
            group: "test".into(),
            code: "newer".into(),
        },
        Op::TopicPublish("rejected".into(), b"side effect".to_vec(), 10),
    ];
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(10)));
    assert_eq!(
        client.transaction(&ops).unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    assert_eq!(
        client
            .fault_raise("test", "newer", "new intent")
            .unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    client.set_work_deadline(None);
    release.send(()).unwrap();
    client.status().unwrap();
    assert_eq!(client.generation(), 1);
    peer.join().unwrap();
}
