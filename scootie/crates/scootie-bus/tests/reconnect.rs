//! Exercise real executable/socket failure seams, not a fake Client.
use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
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
    assert_eq!(observer.queue_try_receive("scooter:horn").unwrap(), None);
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
    assert_eq!(client.queue_try_receive("scooter:horn").unwrap(), None);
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
fn reconnect_override_replays_conservative_value_after_broker_restart() {
    let mut rig = Rig::new();
    rig.start();
    let mut client = Client::connect(&rig.path()).unwrap();
    client.set_reconnect_override(StateKey::Battery0, "power-confirmed-off", Val::Bool(false));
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
