//! The authorization decision for vehicle commands lives at the consumer, not
//! at any producer (`scootie-vehicle/src/service.rs::command`). These tests
//! drive the real `scootie-broker` with a tagged producer and assert, for the
//! same byte payload, that a local origin is accepted and a remote one is
//! refused unless its scopes cover the verb's method.
//!
//! The tag, not the payload's prose, is what is read: `unlock` is accepted
//! untagged and refused when tagged VIEW, with no other difference.

use std::time::Duration;

use scootie_access::{SCOPE_CONTROL, SCOPE_RIDE, SCOPE_VIEW};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir, Clock, Devices};
use scootie_vehicle::consts::*;
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service, ServiceConfig};

const GUEST: u8 = ORIGIN_ROLE_GUEST;
const OWNER: u8 = ORIGIN_ROLE_OWNER;

struct ScriptedHw<'a> {
    dev: &'a Devices,
}

impl VehicleHardware for ScriptedHw<'_> {
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        Ok(self.dev.input(&format!("in:{line}")).as_deref() == Some("1"))
    }
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        self.dev
            .record(&format!("out:{line}"), if value { "1" } else { "0" });
        Ok(())
    }
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        self.dev.record("cue", &cue.to_string());
        Ok(())
    }
    fn set_dbc_led(&mut self, color: &str, brightness: u8) -> Result<(), HwError> {
        self.dev.record("dbc_led", &format!("{color}:{brightness}"));
        Ok(())
    }
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
}

struct Rig {
    _broker: BrokerProc,
    peer: Client,
    bus: Client,
    svc: Service,
    dev: Devices,
}

impl Rig {
    fn new() -> Rig {
        let bin = broker_binary(None).unwrap_or_else(|e| {
            panic!("scootie-broker not built: {e}\nrepro: cargo build --workspace")
        });
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let peer = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        let mut bus = Client::connect(broker.socket()).expect("service connect");
        let clock = Clock::virtual_clock();
        let dev = Devices::scripted(clock);
        for (line, value) in [
            (IN_KICKSTAND, "1"),
            (IN_BRAKE_LEFT, "0"),
            (IN_BRAKE_RIGHT, "0"),
            (IN_SEATBOX_LOCK_SENSOR, "1"),
            (IN_HANDLEBAR_LOCK_SENSOR, "1"),
        ] {
            dev.inject(&format!("in:{line}"), value);
        }
        let mut svc = Service::new(ServiceConfig::default());
        let mut hw = ScriptedHw { dev: &dev };
        svc.start(&mut bus, &mut hw).expect("service start");
        Rig {
            _broker: broker,
            peer,
            bus,
            svc,
            dev,
        }
    }

    fn send(&mut self, queue: &str, origin: Origin, payload: &str) {
        self.peer
            .queue_send_tagged(queue, origin, payload.as_bytes())
            .unwrap_or_else(|e| panic!("queue_send_tagged {queue}={payload}: {e}"));
        let mut hw = ScriptedHw { dev: &self.dev };
        self.svc.drain_commands(&mut self.bus, &mut hw);
    }

    fn state(&mut self) -> String {
        self.peer
            .state_get(StateKey::Vehicle)
            .expect("state_get vehicle")
            .get("state")
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    fn journaled(&self, needle: &str) -> bool {
        self.svc.journal().iter().any(|l| l.contains(needle))
    }
}

fn remote(role: u8, scopes: u16) -> Origin {
    Origin::Remote { role, scopes }
}

/// VIEW and CONTROL each carry no RIDE, so neither may unlock; the state stays
/// where it was and the refusal is recorded once.
#[test]
fn a_remote_view_and_control_command_cannot_unlock() {
    for scopes in [SCOPE_VIEW, SCOPE_CONTROL] {
        let mut r = Rig::new();
        assert_eq!(r.state(), "stand-by");
        r.send(Q_STATE, remote(GUEST, scopes), "unlock");
        assert_eq!(
            r.state(),
            "stand-by",
            "scopes={scopes:#x} must not reach unlock"
        );
        assert!(
            r.journaled("command refused (scope)"),
            "the refusal must be recorded: {:?}",
            r.svc.journal()
        );
    }
}

/// A guest holding RIDE can unlock — the tag is decoded, not the payload
/// guessed.
#[test]
fn a_remote_ride_command_can_unlock() {
    let mut r = Rig::new();
    r.send(Q_STATE, remote(GUEST, SCOPE_RIDE), "unlock");
    assert_eq!(r.state(), "parked");
}

/// The same bytes, twice: untagged → `Parked`; VIEW-tagged → refused. This pair
/// cannot pass if the tag or the check is missing.
#[test]
fn an_identical_untagged_payload_is_accepted_and_a_remote_view_copy_is_not() {
    let mut local = Rig::new();
    local.send(Q_STATE, Origin::Local, "unlock");
    assert_eq!(local.state(), "parked");

    let mut view = Rig::new();
    view.send(Q_STATE, remote(GUEST, SCOPE_VIEW), "unlock");
    assert_eq!(view.state(), "stand-by");
    assert!(view.journaled("command refused (scope)"));
}

/// A remote principal may not reach a verb with no method in the table, even
/// with the owner tag: unmapped commands are local-only by construction.
#[test]
fn a_remote_principal_cannot_send_an_unmapped_verb() {
    let mut r = Rig::new();
    let cues_before = r.dev.recorded().iter().filter(|a| a.line == "cue").count();
    r.send(Q_LED_CUE, remote(GUEST, SCOPE_RIDE), "3");
    assert!(
        r.journaled("command refused (unknown verb)"),
        "an unmapped queue command must be refused: {:?}",
        r.svc.journal()
    );
    assert_eq!(
        r.dev.recorded().iter().filter(|a| a.line == "cue").count(),
        cues_before,
        "a refused LED cue must not reach the device"
    );
}

/// An unknown verb on a mapped queue is dropped for a remote principal — the
/// owner tag does not widen the table.
#[test]
fn an_unknown_verb_from_a_remote_principal_is_dropped() {
    let mut r = Rig::new();
    r.send(Q_STATE, remote(OWNER, SCOPE_CONTROL), "frobnicate");
    assert!(r.journaled("command refused (unknown verb)"));
    assert_eq!(r.state(), "stand-by");
}

/// The seatbox queue keeps its local behaviour and obeys the same rule: RIDE
/// opens it, VIEW is refused without touching a coil.
#[test]
fn a_local_seatbox_open_is_accepted_and_a_remote_view_copy_is_not() {
    let pulse = format!("out:{OUT_SEATBOX_LOCK}");

    let mut local = Rig::new();
    local.send(Q_SEATBOX, Origin::Local, "open");
    assert!(
        local.dev.recorded().iter().any(|a| a.line == pulse),
        "a local seatbox open must pulse the lock: {:?}",
        local.dev.recorded()
    );

    let mut view = Rig::new();
    let before = view
        .dev
        .recorded()
        .iter()
        .filter(|a| a.line == pulse)
        .count();
    view.send(Q_SEATBOX, remote(GUEST, SCOPE_VIEW), "open");
    assert!(view.journaled("command refused (scope)"));
    assert_eq!(
        view.dev
            .recorded()
            .iter()
            .filter(|a| a.line == pulse)
            .count(),
        before,
        "a refused remote open must not pulse"
    );
}

/// The local path is unchanged byte-for-byte: untagged horn and
/// `lock-hibernate` reach their handlers, including the `scooter:power` relay.
#[test]
fn a_local_horn_and_lock_hibernate_still_reach_their_handlers() {
    let mut r = Rig::new();
    r.send(Q_HORN, Origin::Local, "on");
    assert!(
        r.dev
            .recorded()
            .iter()
            .any(|a| a.line == format!("out:{OUT_HORN}") && a.value == "1"),
        "the horn must be driven: {:?}",
        r.dev.recorded()
    );

    r.send(Q_STATE, Origin::Local, "lock-hibernate");
    let relayed = r
        .peer
        .queue_receive(Q_POWER, 1)
        .expect("queue_receive scooter:power");
    assert_eq!(relayed.as_deref(), Some(b"hibernate-manual".as_slice()));
    assert!(
        !r.journaled("command refused"),
        "local commands are never refused"
    );
}

/// Remote `SCOPE_CONTROL` principals (and even remote owners) must be rejected
/// for `engine:on`, `engine:off`, `handlebar:lock`, `handlebar:unlock`, and
/// `dashboard:off:force`, while `dashboard:on` / `dashboard:off` and local
/// callers remain allowed.
#[test]
fn remote_control_cannot_drive_local_only_hardware_verbs() {
    for (origin, label) in [
        (remote(GUEST, SCOPE_CONTROL), "guest(CONTROL)"),
        (remote(OWNER, SCOPE_CONTROL), "owner"),
    ] {
        for payload in [
            "engine:on",
            "engine:off",
            "handlebar:lock",
            "handlebar:unlock",
            "dashboard:off:force",
        ] {
            let mut r = Rig::new();
            let before = r.dev.recorded().len();
            r.send(Q_HARDWARE, origin, payload);
            assert!(
                r.journaled(&format!(
                    "command refused (unknown verb): {Q_HARDWARE}={payload}"
                )),
                "{label} must be refused for {payload}: {:?}",
                r.svc.journal()
            );
            assert_eq!(
                r.dev.recorded().len(),
                before,
                "{label} refused {payload} must not touch any GPIO output"
            );
        }
    }

    // Remote `SCOPE_CONTROL` IS still allowed for `dashboard:on` and `dashboard:off`.
    let mut r = Rig::new();
    r.send(Q_HARDWARE, remote(GUEST, SCOPE_CONTROL), "dashboard:on");
    assert!(
        !r.journaled("command refused"),
        "dashboard:on must be allowed for SCOPE_CONTROL: {:?}",
        r.svc.journal()
    );
    assert!(
        r.dev
            .recorded()
            .iter()
            .any(|a| a.line == format!("out:{OUT_DASHBOARD_POWER}") && a.value == "1"),
        "dashboard:on must assert dashboard power"
    );
    r.send(Q_HARDWARE, remote(GUEST, SCOPE_CONTROL), "dashboard:off");
    assert!(
        !r.journaled("command refused"),
        "dashboard:off must be allowed for SCOPE_CONTROL: {:?}",
        r.svc.journal()
    );

    // Local callers retain full access to engine/handlebar/force hardware verbs
    // and to the local-only `scooter:led:ring` queue.
    let mut local = Rig::new();
    local.send(Q_HARDWARE, Origin::Local, "engine:on");
    local.send(Q_HARDWARE, Origin::Local, "handlebar:unlock");
    local.send(Q_HARDWARE, Origin::Local, "dashboard:off:force");
    local.send(Q_LED_RING, Origin::Local, "rgb:green");
    assert!(
        !local.journaled("command refused"),
        "local commands must not be refused: {:?}",
        local.svc.journal()
    );
    assert!(
        local
            .dev
            .recorded()
            .iter()
            .any(|a| a.line == format!("out:{OUT_ENGINE_POWER}") && a.value == "1"),
        "local engine:on must drive engine power"
    );
    assert!(
        local
            .dev
            .recorded()
            .iter()
            .any(|a| a.line == "dbc_led" && a.value == "green:255"),
        "local scooter:led:ring must drive LP5562"
    );

    // Remote callers cannot drive `scooter:led:ring`.
    let mut rem_ring = Rig::new();
    let before = rem_ring.dev.recorded().len();
    rem_ring.send(Q_LED_RING, remote(OWNER, SCOPE_CONTROL), "rgb:red");
    assert!(rem_ring.journaled("command refused (unknown verb)"));
    assert!(
        !rem_ring.dev.recorded()[before..]
            .iter()
            .any(|a| a.line == "dbc_led"),
        "remote scooter:led:ring must not touch LP5562"
    );
}
