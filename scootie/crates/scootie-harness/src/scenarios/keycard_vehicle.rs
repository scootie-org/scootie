//! `keycard-vehicle-stale-tap` — multi-service integration between
//! `scootie-keycard` and `scootie-vehicle` over one live `scootie-broker`.
//!
//! Verifies the additive tap epoch: a `keycard` hash already `authentication = passed`
//! when the vehicle service boots is stale state (not a fresh tap), while each
//! subsequent card tap within the 10 s TTL publishes a distinct `tap` value and
//! dispatches exactly one `keycard-auth` event in the vehicle service.

use std::path::Path;

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_keycard::device::{LedDevice, NfcDevice, NfcError, NfcTag, Rgb, TagProtocol};
use scootie_keycard::Service as KeycardService;
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service as VehicleService, ServiceConfig};

use crate::check;
use crate::clock::Clock;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

struct ScriptedNfc<'a> {
    dev: &'a Devices,
}

impl NfcDevice for ScriptedNfc<'_> {
    fn initialize(&mut self) -> Result<(), NfcError> {
        self.dev.record("nfc:init", "");
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<NfcTag>, NfcError> {
        if self.dev.input("nfc:present").as_deref() == Some("1") {
            let uid = self.dev.input("nfc:uid").unwrap_or_default();
            Ok(Some(NfcTag {
                uid: unhex(&uid),
                protocol: TagProtocol::T2t,
            }))
        } else {
            Ok(None)
        }
    }

    fn exchange_apdu(&mut self, _apdu: &[u8]) -> Result<Vec<u8>, NfcError> {
        Err(NfcError::Hal)
    }
}

struct ScriptedLed<'a> {
    dev: &'a Devices,
}

impl LedDevice for ScriptedLed<'_> {
    fn set_rgb(&mut self, color: Rgb) {
        self.dev.record("led:rgb", color.as_str());
    }
    fn start_blink(&mut self, interval_ms: u64) {
        self.dev
            .record("led:rgb:blink", &format!("start:{interval_ms}"));
    }
    fn stop_blink(&mut self) {
        self.dev.record("led:rgb:blink", "stop");
    }
    fn pattern(&mut self, led: u8, mode: u8) {
        self.dev.record(&format!("led:{led}"), &mode.to_string());
    }
}

struct ScriptedVehicleHw<'a> {
    dev: &'a Devices,
}

impl VehicleHardware for ScriptedVehicleHw<'_> {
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
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
}

struct KeycardRig<'a> {
    dev: &'a Devices,
    clock: Clock,
    driver: &'a mut Client,
    bus: Client,
    svc: KeycardService,
    nfc: ScriptedNfc<'a>,
    led: ScriptedLed<'a>,
}

impl<'a> KeycardRig<'a> {
    fn new(
        dev: &'a Devices,
        clock: &Clock,
        socket: &Path,
        driver: &'a mut Client,
    ) -> Result<KeycardRig<'a>, Fail> {
        let bus =
            Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))?;
        Ok(KeycardRig {
            dev,
            clock: clock.clone(),
            driver,
            bus,
            svc: KeycardService::new(),
            nfc: ScriptedNfc { dev },
            led: ScriptedLed { dev },
        })
    }

    fn start(&mut self) {
        self.svc.start(&mut self.bus, &mut self.nfc, &mut self.led);
    }

    fn step(&mut self, ms: u64) {
        self.clock.advance(ms);
        let now = self.clock.now_ms();
        self.svc
            .advance_to(now, &mut self.bus, &mut self.nfc, &mut self.led);
    }

    /// A tap: the card is present for `ms`, then leaves the field, so a second
    /// tap of the same card is a fresh arrival.
    fn tap(&mut self, uid: &str, ms: u64) {
        self.dev.inject("nfc:present", "1");
        self.dev.inject("nfc:uid", uid);
        self.step(ms);
        self.dev.inject("nfc:present", "0");
        self.step(1);
    }

    fn hash(&mut self, field: &str) -> Result<Option<String>, Fail> {
        let h = self
            .driver
            .state_get(StateKey::Keycard)
            .map_err(|e| Fail::new(format!("state_get keycard: {e}")))?;
        Ok(h.get(field).map(|v| v.to_string()))
    }
}

fn cfg_authorized() -> String {
    "[keycard]\nmasters = \"NONE\"\nauthorized = \"04A1B2C3D4E5\"\n".to_string()
}

/// Additive tap epoch across `scootie-keycard` and `scootie-vehicle`: a
/// keycard hash already `passed` when the vehicle starts is stale state, not a
/// tap; each later tap inside the 10 s TTL publishes a distinct `tap` value and
/// dispatches exactly one `keycard-auth` event.
fn keycard_vehicle_stale_tap(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut kc = KeycardRig::new(dev, &clock, &socket, client)?;
    kc.start();

    steps.push("tap the authorized card once".into());
    kc.tap("04A1B2C3D4E5", 10);
    let tap_1 = kc.hash("tap")?;
    check!(
        kc.hash("authentication")?.as_deref() == Some("passed"),
        "authentication={:?}, want passed",
        kc.hash("authentication")?
    );
    check!(tap_1.is_some(), "the tap must publish a tap value");

    kc.step(1_000);
    steps.push("start the vehicle with the stale passed/tap already on the bus".into());
    let mut vbus =
        Client::connect(&socket).map_err(|e| Fail::new(format!("vehicle bus connect: {e}")))?;
    let mut vsvc = VehicleService::new(ServiceConfig::default());
    let mut hw = ScriptedVehicleHw { dev };
    vsvc.start(&mut vbus, &mut hw)
        .map_err(|e| Fail::new(format!("vehicle start: {e}")))?;
    vsvc.pump(&mut vbus, &mut hw);
    let dispatches = |svc: &VehicleService| {
        svc.journal()
            .iter()
            .filter(|l| l.contains("keycard-auth"))
            .count()
    };
    check!(
        dispatches(&vsvc) == 0,
        "a stale authentication at boot dispatched {} keycard-auth events, want 0",
        dispatches(&vsvc)
    );

    steps.push("a second tap one second later".into());
    kc.step(1_000);
    kc.tap("04A1B2C3D4E5", 10);
    let tap_2 = kc.hash("tap")?;
    check!(
        tap_2.is_some() && tap_2 != tap_1,
        "the second tap must publish a fresh tap value: {tap_1:?} -> {tap_2:?}"
    );
    vsvc.pump(&mut vbus, &mut hw);
    check!(
        dispatches(&vsvc) == 1,
        "the second tap dispatched {} keycard-auth events, want 1",
        dispatches(&vsvc)
    );

    steps.push("a third tap one second after the second".into());
    kc.step(1_000);
    kc.tap("04A1B2C3D4E5", 10);
    let tap_3 = kc.hash("tap")?;
    check!(
        tap_3.is_some() && tap_3 != tap_2,
        "the third tap must publish a fresh tap value: {tap_2:?} -> {tap_3:?}"
    );
    vsvc.pump(&mut vbus, &mut hw);
    check!(
        dispatches(&vsvc) == 2,
        "two taps inside the TTL must be two dispatches, got {}",
        dispatches(&vsvc)
    );

    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "tap".into(),
        value: tap_3.unwrap_or_default(),
    });
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "keycard-vehicle-stale-tap",
    title: "keycard + vehicle tap epoch: stale passed at boot is silent; each tap inside TTL is one dispatch",
    layer: Layer::H2,
    hw: Hw::P,
    corpus: true,
    settings_toml: cfg_authorized,
    run: keycard_vehicle_stale_tap,
}];
