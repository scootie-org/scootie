//! The `scooter:trip` command bridge: the durable id, the deadline rules and
//! the correlated `trip:command-result`, ported from
//! `trip-service/internal/app/app.go` (`handleCommand`).

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_vehicle::trip::{Bus, Trip as Service, COMMAND_RESULT as RESULT, COUNTER, READY};

const NOW_MS: i64 = 1_700_000_000_000;




#[derive(Default)]
struct FakeBus {
    hashes: BTreeMap<StateKey, Hash>,
    pushes: Vec<(StateKey, Vec<(String, Val)>)>,
    expires: Vec<(StateKey, u64)>,
    queue: VecDeque<Vec<u8>>,
    fail_reads: bool,
    exchanges_left: Option<usize>,
    reads: Vec<StateKey>,
    fail_push_once: Option<StateKey>,
}

impl Bus for FakeBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        self.exchange()?;
        self.reads.push(key);
        if self.fail_reads {
            return Err("broker unavailable".into());
        }
        Ok(self.hashes.get(&key).cloned().unwrap_or_default())
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        self.exchange()?;
        if self.fail_push_once == Some(key) {
            self.fail_push_once = None;
            return Err("broker work budget exhausted".into());
        }
        self.pushes.push((key, fields.to_vec()));
        let hash = self.hashes.entry(key).or_default();
        for (name, value) in fields {
            hash.insert(name.clone(), value.clone());
        }
        Ok(Vec::new())
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), String> {
        self.exchange()?;
        self.expires.push((key, ttl_ms));
        Ok(())
    }

    fn queue_receive(
        &mut self,
        _queue: &str,
        _deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        self.exchange()?;
        Ok(self.queue.pop_front())
    }

}

impl FakeBus {
    fn exchange(&mut self) -> Result<(), String> {
        if let Some(left) = &mut self.exchanges_left {
            if *left == 0 { return Err("more than one exchange in a work slice".into()); }
            *left -= 1;
        }
        Ok(())
    }
    fn last_result(&self) -> Option<Hash> {
        self.pushes
            .iter()
            .rev()
            .find(|(key, _)| *key == RESULT)
            .map(|_| self.hashes.get(&RESULT).cloned().unwrap_or_default())
    }
}

#[test]
fn startup_progresses_with_one_exchange_per_slice_and_retains_publication_progress() {
    let mut svc = Service::new(None);
    let mut bus = FakeBus::default();
    bus.hashes.entry(StateKey::Settings).or_default()
        .insert("trip.counter-reset".into(), Val::Text("battery".into()));
    bus.fail_push_once = Some(scootie_vehicle::trip::TRIP);
    let mut failures = 0;
    for slice in 0..20 {
        bus.exchanges_left = Some(1);
        if svc.start_step(NOW_MS + slice * 100, &mut bus).is_err() { failures += 1; }
        if svc.started() { break; }
    }
    assert!(svc.started(), "must finish instead of restarting the batch each slice");
    assert_eq!(failures, 1, "only the injected failed publication should fail");
    assert_eq!(bus.reads.len(), 5, "no hydration or baseline rereads after publish failure");
    assert_eq!(bus.reads.iter().filter(|key| **key == StateKey::Settings).count(), 1);
    assert_eq!(svc.snapshot().reset_policy, "battery");
    assert_eq!(bus.pushes.iter().filter(|(key, _)| *key == COUNTER).count(), 1);
    assert_eq!(bus.expires.len(), 1);
}

#[test]
fn startup_retries_failed_settings_without_discarding_previous_reads() {
    let mut svc = Service::new(None);
    let mut bus = FakeBus::default();
    svc.start_step(NOW_MS, &mut bus).unwrap();
    bus.fail_reads = true;
    assert!(svc.start_step(NOW_MS, &mut bus).is_err());
    assert!(!svc.started());
    assert!(bus.pushes.is_empty(), "never publish defaults from failed settings read");
    bus.fail_reads = false;
    svc.start(NOW_MS + 1_000, &mut bus).unwrap();
    assert_eq!(bus.reads.iter().filter(|key| **key == StateKey::EngineEcu).count(), 1);
    assert_eq!(bus.reads.iter().filter(|key| **key == StateKey::Settings).count(), 2);
}

#[test]
fn periodic_budget_yield_still_offers_both_projections_and_readiness_expiry() {
    let mut svc = Service::new(None);
    let mut bus = FakeBus::default();
    svc.start(NOW_MS, &mut bus).unwrap();
    bus.pushes.clear();
    bus.fail_push_once = Some(COUNTER);
    svc.advance_to(NOW_MS + 30_000, &mut bus);
    assert!(bus.pushes.iter().any(|(key, _)| *key == scootie_vehicle::trip::TRIP),
        "derived UI snapshot must be offered to the owned-state queue after counter yield");
    bus.fail_push_once = Some(READY);
    let expiries = bus.expires.len();
    svc.advance_to(NOW_MS + 60_000, &mut bus);
    assert_eq!(bus.expires.len(), expiries + 1, "readiness expiry cannot be skipped after yield");
    let pushes = bus.pushes.len();
    svc.advance_to(NOW_MS + 60_001, &mut bus);
    assert_eq!(bus.pushes.len(), pushes, "yield does not repeat the periodic checkpoint");
}

struct Rig {
    svc: Service,
    bus: FakeBus,
    _dir: tempfile::TempDir,
}

fn serve_checkpoint_broker(socket: &Path, settings: &Path) {
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(), settings.to_path_buf());
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(socket).unwrap();
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(Arc::new(broker), listener);
    });
}

fn start(svc: &mut Service, bus: &mut FakeBus) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !svc.started() {
        svc.start(NOW_MS, bus).unwrap();
        assert!(Instant::now() < deadline, "trip worker must hydrate from the checkpoint broker");
        if !svc.started() { std::thread::sleep(Duration::from_millis(1)); }
    }
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bus.sock");
    serve_checkpoint_broker(&socket, &dir.path().join("settings.toml"));
    let mut svc = Service::new(Some(socket));
    let mut bus = FakeBus::default();
    start(&mut svc, &mut bus);
    Rig { svc, bus, _dir: dir }
}

fn request(id: &str, expires_at: i64) -> String {
    format!(
        r#"{{"id":"{id}","op":"counter.reset","source":"bluetooth","expires-at":{expires_at}}}"#
    )
}

#[test]
fn a_valid_reset_publishes_the_snapshot_then_the_result() {
    let mut rig = rig();
    rig.svc
        .handle_command(&request("ble-1", NOW_MS + 15_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();

    let result = rig.bus.last_result().unwrap();
    assert_eq!(text(&result, "id"), "ble-1");
    assert_eq!(text(&result, "op"), "counter.reset");
    assert_eq!(text(&result, "status"), "ok");
    assert_eq!(text(&result, "error"), "");

    let counter = rig.bus.hashes.get(&COUNTER).cloned().unwrap();
    assert_eq!(text(&counter, "api-version"), "1");
    assert_eq!(text(&counter, "generation"), "1");
    assert_eq!(text(&counter, "reset-reason"), "manual");
    assert_eq!(text(&counter, "distance-m"), "0");
    assert_eq!(text(&counter, "status"), "idle");

    // The snapshot is pushed before the result so a listener never observes a
    // result whose generation it has not seen.
    let counter_at = rig
        .bus
        .pushes
        .iter()
        .position(|(k, _)| *k == COUNTER)
        .unwrap();
    let result_at = rig
        .bus
        .pushes
        .iter()
        .position(|(k, _)| *k == RESULT)
        .unwrap();
    assert!(counter_at < result_at);
}

#[test]
fn a_retried_id_answers_from_the_durable_record() {
    let mut rig = rig();
    rig.svc
        .handle_command(&request("ble-1", NOW_MS + 15_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    rig.svc
        .handle_command(&request("ble-1", NOW_MS + 20_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    let counter = rig.bus.hashes.get(&COUNTER).cloned().unwrap();
    assert_eq!(text(&counter, "generation"), "1");
    assert_eq!(text(&rig.bus.last_result().unwrap(), "status"), "ok");
}

#[test]
fn a_reset_while_recording_is_busy() {
    let mut rig = rig();
    rig.bus
        .hashes
        .entry(StateKey::Vehicle)
        .or_default()
        .insert("state".into(), Val::Text("ready-to-drive".into()));
    rig.svc.pump(&mut rig.bus).unwrap();
    let generation_before = text(&rig.bus.hashes.get(&COUNTER).unwrap(), "generation");
    rig.svc
        .handle_command(&request("ble-busy", NOW_MS + 15_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    let result = rig.bus.last_result().unwrap();
    assert_eq!(text(&result, "id"), "ble-busy");
    assert_eq!(text(&result, "status"), "error");
    assert_eq!(text(&result, "error"), "busy");
    assert_eq!(
        text(&rig.bus.hashes.get(&COUNTER).unwrap(), "generation"),
        generation_before
    );
}

#[test]
fn malformed_and_unknown_commands_produce_expected_replies() {
    let mut rig = rig();
    rig.svc.handle_command("not json", &mut rig.bus).unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    let result = rig.bus.last_result().unwrap();
    assert_eq!(text(&result, "id"), "");
    assert_eq!(text(&result, "op"), "counter.reset");
    assert_eq!(text(&result, "status"), "error");
    assert_eq!(text(&result, "error"), "invalid");

    rig.svc
        .handle_command(
            r#"{"id":"x","op":"counter.other","expires-at":0}"#,
            &mut rig.bus,
        )
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    let result = rig.bus.last_result().unwrap();
    assert_eq!(text(&result, "id"), "x");
    assert_eq!(text(&result, "op"), "counter.other");
    assert_eq!(text(&result, "error"), "invalid");
}

#[test]
fn a_missing_or_out_of_range_deadline_times_out() {
    let mut rig = rig();
    rig.svc
        .handle_command(&request("ble-old", 0), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(text(&rig.bus.last_result().unwrap(), "error"), "timeout");

    rig.svc
        .handle_command(&request("ble-far", NOW_MS + 60_001), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(text(&rig.bus.last_result().unwrap(), "error"), "timeout");

    // The window is inclusive: exactly one minute ahead is still valid.
    rig.svc
        .handle_command(&request("ble-edge", NOW_MS + 60_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(
        text(&rig.bus.last_result().unwrap(), "status"),
        "ok",
        "the deadline window is inclusive"
    );
}

#[test]
fn an_expired_deadline_is_silent_so_a_retry_can_reuse_the_id() {
    let mut rig = rig();
    let before = rig.bus.pushes.len();
    rig.svc
        .handle_command(&request("ble-stale", NOW_MS), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(
        rig.bus.pushes.len(),
        before,
        "an expired attempt publishes nothing"
    );

    rig.svc
        .handle_command(&request("ble-stale", NOW_MS + 15_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(text(&rig.bus.last_result().unwrap(), "status"), "ok");
}

#[test]
fn an_empty_id_is_invalid() {
    let mut rig = rig();
    rig.svc
        .handle_command(&request("", NOW_MS + 15_000), &mut rig.bus)
        .unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    let result = rig.bus.last_result().unwrap();
    assert_eq!(text(&result, "id"), "");
    assert_eq!(text(&result, "error"), "invalid");
    assert_eq!(
        text(&rig.bus.hashes.get(&COUNTER).unwrap(), "generation"),
        "0"
    );
}

#[test]
fn the_service_publishes_ready_and_its_counter() {
    let rig = rig();
    let ready = rig.bus.hashes.get(&READY).cloned().unwrap();
    assert_eq!(text(&ready, "value"), "1");
    assert!(rig
        .bus
        .expires
        .iter()
        .any(|(k, ttl)| *k == READY && *ttl == 90_000));
    let counter = rig.bus.hashes.get(&COUNTER).cloned().unwrap();
    assert_eq!(text(&counter, "api-version"), "1");
    assert_eq!(text(&counter, "reset-policy"), "ride");
    assert_eq!(text(&counter, "status"), "idle");
}

#[test]
fn queue_items_are_drained_by_pump() {
    let mut rig = rig();
    rig.bus
        .queue
        .push_back(request("ble-queued", NOW_MS + 15_000).into_bytes());
    rig.svc.pump(&mut rig.bus).unwrap();
    rig.svc.flush();
    rig.svc.pump(&mut rig.bus).unwrap();
    assert_eq!(text(&rig.bus.last_result().unwrap(), "id"), "ble-queued");
}

fn text(hash: &Hash, field: &str) -> String {
    match hash.get(field) {
        Some(Val::Text(s)) => s.clone(),
        Some(Val::Int(i)) => i.to_string(),
        Some(Val::Bool(b)) => b.to_string(),
        Some(Val::Float(f)) => f.to_string(),
        Some(Val::Absent) | None => String::new(),
    }
}

#[test]
fn a_reset_is_not_acknowledged_when_its_id_cannot_be_made_durable() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("not-a-directory");
    std::fs::write(&blocker, b"occupied").unwrap();
    let socket = dir.path().join("bus.sock");
    serve_checkpoint_broker(&socket, &blocker.join("settings.toml"));
    let mut svc = Service::new(Some(socket));
    let mut bus = FakeBus::default();
    start(&mut svc, &mut bus);
    svc.handle_command(&request("must-survive-restart", NOW_MS + 15_000), &mut bus).unwrap();
    svc.flush();
    svc.pump(&mut bus).unwrap();
    assert!(bus.last_result().is_none(), "RAM-only acceptance must not become a durable success reply");
}
