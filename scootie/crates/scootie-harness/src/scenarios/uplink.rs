//! MDM-10 — the cloud bridge.
//!
//! The unit under test is `scootie_uplink::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client), the harness
//! `Devices` facade standing in for the WebSocket
//! socket to `uplink-server`, and the harness virtual clock standing in for time
//! — so the reconnect backoff, the priority debounce, the periodic snapshot and
//! the offline buffer are exercised without a single wall-clock sleep. Nothing
//! about the system under test is mocked: the service is its own code, the bus is
//! a real process, and every frame it claims to send is read back out of the
//! device record.
//!
//! **This is the *single* cloud bridge.** `radio-gaga` (the MQTT bridge) and
//! `data-server` are not ported, and no behaviour of theirs appears here — every
//! frame on the wire is an `uplink-service` protocol message.
//!
//! MDM-10 is **HW=P**: the physical cloud round-trip (a real `uplink-server`, a
//! real `wss://` socket) is the H3 row in `HARDWARE-CHECKLIST.md`, deferred — no
//! board and no server are reachable during construction.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use scootie_uplink::device::{CloudLink, LinkError};
use scootie_uplink::json::{self, Json};
use scootie_uplink::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;


// ------------------------------------------------------------------ scripted hw

/// The cloud transport over the harness `Devices` stub. Dials and sends are
/// recorded (`cloud:*`); the server's replies are scripted: an `auth` frame is
/// answered with an `auth_response` (unless `cloud:auth=reject`), and frames the
/// scenario queues are handed back by `recv`. `cloud:drop=1` makes `recv` fail,
/// which is a link drop.
struct ScriptedCloud<'a> {
    dev: &'a Devices,
    inbound: Rc<RefCell<VecDeque<String>>>,
}

impl CloudLink for ScriptedCloud<'_> {
    fn connect(&mut self, server_url: &str) -> Result<(), LinkError> {
        if self.dev.input("cloud:dial-fail").as_deref() == Some("1") {
            return Err(LinkError::Offline("dial refused".to_string()));
        }
        self.dev.record("cloud:dial", server_url);
        Ok(())
    }

    fn send(&mut self, frame: &str) -> Result<(), LinkError> {
        self.dev.record("cloud:send", frame);
        if frame.contains("\"type\":\"auth\"") {
            let resp = if self.dev.input("cloud:auth").as_deref() == Some("reject") {
                "{\"type\":\"auth_response\",\"status\":\"failed\",\"error\":\"bad token\"}"
            } else {
                "{\"type\":\"auth_response\",\"status\":\"success\"}"
            };
            self.inbound.borrow_mut().push_back(resp.to_string());
        }
        Ok(())
    }

    fn recv(&mut self) -> Result<Option<String>, LinkError> {
        if self.dev.input("cloud:drop").as_deref() == Some("1") {
            return Err(LinkError::Offline("link dropped".to_string()));
        }
        Ok(self.inbound.borrow_mut().pop_front())
    }

    fn close(&mut self) {
        self.dev.record("cloud:close", "");
    }
}

// ------------------------------------------------------------------ scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn cfg() -> ServiceConfig {
    ServiceConfig {
        server_url: "wss://uplink.test/ws".to_string(),
        identifier: "VEHICLE-1".to_string(),
        token: "test-token".to_string(),
        client_version: "test".to_string(),
        environment: "production".to_string(),
        keepalive_ms: 60_000,
        reconnect_initial_ms: 30_000,
        reconnect_max_ms: 30_000,
        transmit_ms: 3_000,
        buffer_max: 5,
        full_resync_every: 20,
    }
}

fn field(client: &mut Client, key: StateKey, f: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(f).map(|v| v.to_string()))
}

fn push(client: &mut Client, key: StateKey, f: &str, v: &str) -> Result<(), Fail> {
    client
        .state_push(key, &[(f.to_string(), Val::Text(v.to_string()))])
        .map_err(|e| Fail::new(format!("state_push {key:?} {f}={v}: {e}")))?;
    Ok(())
}

/// Every frame the service sent, in order.
fn sends(dev: &Devices) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == "cloud:send")
        .map(|a| a.value)
        .collect()
}

/// The first frame of `kind` the service sent, if any.
fn send_of(dev: &Devices, kind: &str) -> Option<String> {
    let needle = format!("\"type\":\"{kind}\"");
    sends(dev).into_iter().find(|f| f.contains(&needle))
}

/// Parse a wire frame into a value so load-bearing assertions match structured
/// fields rather than substrings.
fn parse_frame(frame: &str) -> Result<Json, Fail> {
    json::parse(frame).map_err(|e| Fail::new(format!("frame is not JSON ({e}): {frame}")))
}

/// The sub-slice of sends after the `n`-th frame (a cheap "since the drop" cut).
fn sends_after(dev: &Devices, n: usize) -> Vec<String> {
    sends(dev).into_iter().skip(n).collect()
}

fn drive(
    svc: &mut Service,
    bus: &mut Client,
    link: &mut ScriptedCloud<'_>,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, link);
    svc.pump(bus, link);
}

fn record_state(trace: &mut crate::Trace, key: &str, field: &str, value: &str) {
    trace.push(TraceEvent::StateSet {
        key: key.to_string(),
        field: field.to_string(),
        value: value.to_string(),
    });
}

// --------------------------------------------------------------------- scenario

/// MDM-10 — connected: the cloud bridge comes up and writes
/// `internet:unu-cloud=connected`; telemetry snapshots/deltas + buffered
/// telemetry + events flow; cloud commands are accepted and fanned into the
/// `scooter:*` queues.
fn mdm_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, .. } = ctx;

    // The precondition of the row: a connected, parked scooter with a fix.
    push(client, StateKey::Vehicle, "state", "parked")?;
    push(client, StateKey::Internet, "status", "connected")?;
    push(client, StateKey::Battery0, "charge", "90")?;
    push(client, StateKey::Gps, "state", "fix-established")?;
    push(client, StateKey::VersionMdb, "version", "1.0.0")?;
    // One allowed settings key and one that must never leave the vehicle.
    push(client, StateKey::Settings, "alarm.enabled", "true")?;
    push(client, StateKey::Settings, "cellular.password", "hunter2")?;

    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let inbound = Rc::new(RefCell::new(VecDeque::new()));
    let mut link = ScriptedCloud { dev, inbound: inbound.clone() };
    let mut svc = Service::new(cfg());

    steps.push("cold start: the bridge reflects disconnected before any session".into());
    svc.start(&mut bus)
        .map_err(|e| Fail::new(format!("start refused: {e}")))?;
    check!(
        field(client, StateKey::Internet, "unu-cloud")?.as_deref() == Some("disconnected"),
        "internet:unu-cloud should read disconnected before the session, got {:?}",
        field(client, StateKey::Internet, "unu-cloud")?
    );
    check!(
        field(client, StateKey::RemoteAccess, "uplink-service")?.as_deref() == Some("disconnected"),
        "remote-access:uplink-service should read disconnected before the session"
    );

    steps.push("dial + auth: the bridge comes up and sends a full state snapshot".into());
    drive(&mut svc, &mut bus, &mut link, &clock, 0);
    check!(
        field(client, StateKey::Internet, "unu-cloud")?.as_deref() == Some("connected"),
        "internet:unu-cloud should read connected after auth, got {:?}",
        field(client, StateKey::Internet, "unu-cloud")?
    );
    check!(
        field(client, StateKey::RemoteAccess, "uplink-service")?.as_deref() == Some("connected"),
        "remote-access:uplink-service should read connected after auth"
    );
    let state = send_of(dev, "state").ok_or_else(|| Fail::new("no state snapshot was sent"))?;
    let snap = parse_frame(&state)?;
    check!(
        snap.get("type").and_then(Json::as_str) == Some("state"),
        "the first telemetry frame is not a state snapshot: {state}"
    );
    let data = snap
        .get("data")
        .ok_or_else(|| Fail::new(format!("state snapshot carries no `data`: {state}")))?;
    check!(
        data.get("vehicle").and_then(|v| v.get("state")).and_then(Json::as_str)
            == Some("parked"),
        "the state snapshot does not carry vehicle.state=parked: {state}"
    );
    check!(
        data.get("settings").and_then(|s| s.get("alarm.enabled")).and_then(Json::as_str)
            == Some("true"),
        "the allowlisted settings key alarm.enabled is missing or wrong: {state}"
    );
    check!(
        data.get("settings").and_then(|s| s.get("cellular.password")).is_none(),
        "the settings allowlist leaked cellular.password off the vehicle: {state}"
    );
    check!(
        !state.contains("radio-gaga") && !state.contains("data-server"),
        "a non-ported bridge's behaviour appeared on the wire: {state}"
    );
    record_state(trace, "internet", "unu-cloud", "connected");

    steps.push("a watched field changes; the bridge debounces, then sends a delta".into());
    push(client, StateKey::Battery0, "charge", "85")?;
    let before = sends(dev).len();
    drive(&mut svc, &mut bus, &mut link, &clock, 1_000);
    check!(
        sends(dev).len() == before,
        "a delta was sent inside the debounce window: {:?}",
        sends_after(dev, before)
    );
    drive(&mut svc, &mut bus, &mut link, &clock, 5_000);
    let delta = sends_after(dev, before)
        .into_iter()
        .find(|f| f.contains("\"type\":\"telemetry_delta\""))
        .ok_or_else(|| Fail::new("no telemetry_delta after the debounce deadline"))?;
    let d = parse_frame(&delta)?;
    check!(
        d.get("changes")
            .and_then(|c| c.get("battery:0"))
            .and_then(|b| b.get("charge"))
            .and_then(Json::as_str)
            == Some("85"),
        "the delta does not carry the changed battery:0.charge=85: {delta}"
    );
    record_state(trace, "battery:0", "charge", "85");

    steps.push("the link drops; a snapshot taken offline is buffered, not sent".into());
    devices.inject("cloud:drop", "1");
    let at_drop = sends(dev).len();
    drive(&mut svc, &mut bus, &mut link, &clock, 1_000);
    check!(
        field(client, StateKey::Internet, "unu-cloud")?.as_deref() == Some("disconnected"),
        "internet:unu-cloud should read disconnected after the drop"
    );
    push(client, StateKey::Battery0, "charge", "80")?;
    drive(&mut svc, &mut bus, &mut link, &clock, 3_000);
    check!(
        sends_after(dev, at_drop).is_empty(),
        "telemetry was sent while offline: {:?}",
        sends_after(dev, at_drop)
    );

    steps.push("reconnect: a full snapshot and the buffered batch drain".into());
    devices.inject("cloud:drop", "0");
    drive(&mut svc, &mut bus, &mut link, &clock, 30_000);
    check!(
        field(client, StateKey::Internet, "unu-cloud")?.as_deref() == Some("connected"),
        "internet:unu-cloud should read connected after the reconnect"
    );
    // The wire proves the offline snapshot was buffered and drained: the batch
    // must carry the `battery:0.charge=80` the scenario pushed while offline.
    let batch = send_of(dev, "telemetry_batch")
        .ok_or_else(|| Fail::new("the buffered telemetry was not drained as a batch on reconnect"))?;
    let b = parse_frame(&batch)?;
    let has_offline = b
        .get("snapshots")
        .and_then(Json::as_array)
        .map(|snaps| {
            snaps.iter().any(|s| {
                s.get("data")
                    .and_then(|d| d.get("battery:0"))
                    .and_then(|bat| bat.get("charge"))
                    .and_then(Json::as_str)
                    == Some("80")
            })
        })
        .unwrap_or(false);
    check!(
        has_offline,
        "the reconnect batch does not carry the offline battery:0.charge=80 snapshot: {batch}"
    );

    steps.push("a connectivity change is reported as an event".into());
    push(client, StateKey::Internet, "status", "disconnected")?;
    drive(&mut svc, &mut bus, &mut link, &clock, 1_000);
    let event = send_of(dev, "event").ok_or_else(|| Fail::new("no event frame after the change"))?;
    let e = parse_frame(&event)?;
    check!(
        e.get("type").and_then(Json::as_str) == Some("event")
            && e.get("event").and_then(Json::as_str) == Some("connectivity_lost"),
        "the event frame is not connectivity_lost: {event}"
    );
    record_state(trace, "internet", "status", "disconnected");

    steps.push("a cloud command is accepted and fanned into the vehicle queue".into());
    inbound.borrow_mut().push_back(
        "{\"type\":\"command\",\"request_id\":\"r1\",\"command\":\"unlock\"}".to_string(),
    );
    drive(&mut svc, &mut bus, &mut link, &clock, 1_000);
    let payload = bus
        .queue_receive("scooter:state", 500)
        .map_err(|e| Fail::new(format!("queue_receive scooter:state: {e}")))?
        .ok_or_else(|| Fail::new("no scooter:state request for the unlock command"))?;
    check!(
        String::from_utf8_lossy(&payload) == "unlock",
        "the queue payload is not `unlock`: {:?}",
        String::from_utf8_lossy(&payload)
    );
    let resp = sends_after(dev, at_drop)
        .into_iter()
        .find(|f| f.contains("\"type\":\"command_response\""))
        .ok_or_else(|| Fail::new("no command_response was sent"))?;
    let r = parse_frame(&resp)?;
    check!(
        r.get("request_id").and_then(Json::as_str) == Some("r1")
            && r.get("status").and_then(Json::as_str) == Some("success"),
        "the command_response is not request_id=r1 status=success: {resp}"
    );

    // `svc.stats()` and `svc.buffered()` are the SUT's own counters — advisory
    // only, and no assertion here depends on them. Every flow they would count
    // is asserted from the wire frames above: the state snapshot, the
    // `telemetry_delta`, the drained `telemetry_batch`, the connectivity event
    // and the `command_response`, plus the `scooter:state` request the command
    // fanned out.
    Ok(())
}

// ------------------------------------------------------------------ registration

pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "MDM-10",
    title: "cloud bridge up: internet:unu-cloud=connected, telemetry snapshots/deltas + buffered telemetry + events, cloud commands accepted",
    layer: Layer::H2,
    hw: Hw::P,
    corpus: true,
    settings_toml: || String::new(),
    run: mdm_10,
}];
