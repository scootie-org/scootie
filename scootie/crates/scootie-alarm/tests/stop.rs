//! SIGTERM cleanup for the alarm service: `Service::stop` silences the horn,
//! stops the hazard cue, retracts `alarm-active` and releases the suspend
//! inhibitor.
//!
//! Driven against a real in-process `scootie-broker`; the queues are read back
//! from a second client, the way `scootie-vehicle` drains them.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use scootie_alarm::{Service, ServiceConfig};
use scootie_bus::broker::{bind, serve, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

const Q_HORN: &str = "scooter:horn";
const Q_BLINKER: &str = "scooter:blinker";
const Q_ALARM: &str = "scooter:alarm";
const SET_POWER_INHIBITS: &str = "power:inhibits";
const INHIBIT_ALARM: &str = "scootie-alarm";

struct Rig {
    dir: std::path::PathBuf,
    bus: Client,
    peer: Client,
    svc: Service,
}

impl Rig {
    fn new() -> Rig {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("scootie-alarm-stop-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
        broker.seed_settings().unwrap();
        let listener = bind(&socket).unwrap();
        let broker = Arc::new(broker);
        std::thread::spawn(move || {
            let _ = serve(broker, listener);
        });
        let mut peer = Client::connect(&socket).expect("peer connect");
        // Alarm enabled, vehicle not yet at rest: startup lands in `disarmed`.
        peer.state_push(
            StateKey::Settings,
            &[("alarm.enabled".into(), Val::Text("true".into()))],
        )
        .unwrap();
        let mut bus = Client::connect(&socket).expect("service connect");
        let mut svc = Service::new(ServiceConfig::default());
        svc.start(&mut bus, 0, 1_700_000_000_000).unwrap();
        // Vehicle → stand-by: the 5 s arm delay starts and the alarm takes the
        // suspend inhibitor.
        peer.state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("stand-by".into()))],
        )
        .unwrap();
        svc.pump(&mut bus);
        let status = peer
            .state_get(StateKey::Alarm)
            .ok()
            .and_then(|h| match h.get("status") {
                Some(Val::Text(t)) => Some(t.clone()),
                _ => None,
            });
        assert_eq!(status.as_deref(), Some("delay-armed"));
        Rig {
            dir,
            bus,
            peer,
            svc,
        }
    }

    /// Pop the next payload from a vehicle queue (non-blocking).
    fn queue_pop(&mut self, queue: &str) -> Option<String> {
        self.peer
            .queue_receive(queue, 1)
            .ok()
            .flatten()
            .map(|p| String::from_utf8_lossy(&p).into_owned())
    }

    fn alarm_active(&mut self) -> Option<String> {
        self.peer
            .state_get(StateKey::Alarm)
            .ok()?
            .get("alarm-active")
            .map(|v| match v {
                Val::Text(t) => t.clone(),
                other => format!("{other:?}"),
            })
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn stop_silences_the_horn_stops_hazards_and_clears_alarm_active() {
    let mut r = Rig::new();
    // An active alarm: the command sets `alarm-active`, queues hazards and arms
    // the horn cadence.
    r.peer.queue_send(Q_ALARM, b"start:10").unwrap();
    r.svc.pump(&mut r.bus);
    assert_eq!(r.alarm_active().as_deref(), Some("true"));
    assert_eq!(r.queue_pop(Q_BLINKER).as_deref(), Some("both"));

    r.svc.stop(&mut r.bus);

    assert_eq!(
        r.queue_pop(Q_HORN).as_deref(),
        Some("off"),
        "the horn output must be driven off"
    );
    assert_eq!(
        r.queue_pop(Q_BLINKER).as_deref(),
        Some("off"),
        "the hazards must stop"
    );
    assert_eq!(
        r.alarm_active().as_deref(),
        Some("false"),
        "alarm-active must be retracted"
    );
    assert_eq!(
        r.svc.next_deadline(),
        None,
        "no horn/blink/suspend timer may survive the stop"
    );
}

#[test]
fn stop_releases_the_suspend_inhibitor() {
    let mut r = Rig::new();
    // The startup path armed the alarm; delay-armed holds the blocker.
    assert!(
        r.peer
            .set_has(SET_POWER_INHIBITS, INHIBIT_ALARM)
            .expect("set_has"),
        "precondition: the member is on the bus"
    );

    r.svc.stop(&mut r.bus);

    assert!(
        !r.peer
            .set_has(SET_POWER_INHIBITS, INHIBIT_ALARM)
            .expect("set_has"),
        "a stopped alarm must not keep the vehicle awake"
    );
}

/// A stop with nothing running is safe and still writes the explicit offs (a
/// crashed predecessor may have left the horn queue at `on`).
#[test]
fn stop_is_idempotent_and_always_writes_the_offs() {
    let mut r = Rig::new();
    r.svc.stop(&mut r.bus);
    r.svc.stop(&mut r.bus);
    assert_eq!(r.queue_pop(Q_HORN).as_deref(), Some("off"));
    assert_eq!(r.queue_pop(Q_BLINKER).as_deref(), Some("off"));
}
