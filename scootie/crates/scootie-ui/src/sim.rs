//! Pure state driver for the desktop simulator.
//!
//! Produces a pure list of bus mutations ([`Op`]s — state pushes, set
//! adds/removes, queue sends, topic publishes) so the dashboard receives
//! genuine bus traffic rather than mocked widgets.
//!
//! Deliberately pure (no I/O, no clock): `scootie-sim` applies the [`Op`]s to
//! a real broker, the offscreen capture tool can reuse the same definitions,
//! and every control is unit-tested in `tests/unit/sim.rs`.
//!
//! Fields written for bus completeness without a current UI consumer are
//! listed in [`NO_CONSUMER`].

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Q_HOP_ON;
use crate::consts::{STATE_PARKED, STATE_SHUTTING_DOWN};
use crate::notification::Severity;

#[path = "sim_route.rs"]
mod route;
pub use route::SimRoute;

/// One bus mutation, in the shipped `scootie-bus` client's vocabulary.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// `State.push` — the hash fields to write.
    Push(StateKey, Vec<(String, Val)>),
    /// `Set.add` / `Set.remove` — `<source>:fault` fault sets.
    SetAdd(String, String),
    SetRemove(String, String),
    /// Remove every member of a set; the applier expands it with `Set.all`
    /// (the bus has no "delete set", and a blind member sweep would be 100s of
    /// round-trips per preset).
    SetClear(String),
    /// `Queue.send` — `scooter:hop-on` (`engage`/`release`).
    Queue(String, Vec<u8>),
    /// `Topic.publish` — a momentary button edge on the vehicle port's `buttons`
    /// topic (`"<input>:on"`/`"<input>:off"`). The real `scootie-vehicle`
    /// publishes this alongside the hash level; the sim mirrors both so the UI's
    /// edge path is exercised the way the device drives it.
    Topic(String, Vec<u8>),
}

fn t(v: impl Into<String>) -> Val {
    Val::Text(v.into())
}

fn i(v: i64) -> Val {
    Val::Int(v)
}

fn push(key: StateKey, fields: &[(&str, Val)]) -> Op {
    Op::Push(
        key,
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// Everything the simulator can write, accumulated as a list of [`Op`]s.
///
/// The builder is fluent and infallible so each panel control maps cleanly to
/// a sequence of operations applied in one batch.
#[derive(Default, Clone, Debug)]
pub struct Sim {
    ops: Vec<Op>,
    /// Set by a `preset` that starts auto-drive; the bin owns the timer.
    autodrive: Option<f64>,
}

impl Sim {
    pub fn new() -> Sim {
        Sim::default()
    }

    /// The accumulated operations, ready to apply in order.
    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// Take the operations, leaving the builder empty (reuse across ticks).
    pub fn take(&mut self) -> Vec<Op> {
        std::mem::take(&mut self.ops)
    }

    /// Raw escape hatch: any bus hash field the panel offers (`setRaw`).
    pub fn field(mut self, key: StateKey, name: &str, value: Val) -> Self {
        self.ops.push(push(key, &[(name, value)]));
        self
    }

    /// Raw topic publish (the button-edge channel).
    pub fn topic(mut self, topic: &str, payload: impl Into<Vec<u8>>) -> Self {
        self.ops.push(Op::Topic(topic.to_string(), payload.into()));
        self
    }

    /// A settings write (`settings` key; validated by `scootie-broker`).
    pub fn setting(self, key: &str, value: &str) -> Self {
        self.field(StateKey::Settings, key, t(value))
    }

    // ------------------------------------------------------------- engine

    /// `engine-ecu.speed` (the wire value the cluster's speed needle reads).
    pub fn speed(self, kmh: i64) -> Self {
        self.field(StateKey::EngineEcu, "speed", i(kmh))
    }

    /// `gps.latitude` / `.longitude` / `.eph` — the fix. Consumed by the map
    /// camera (`Service::map_position`) and the map vehicle chevron's accuracy
    /// circle and fix-freshness styling (`has-recent-fix`, `eph-circle`).
    pub fn gps(self, lat: f64, lon: f64, eph: f64) -> Self {
        self.field(StateKey::Gps, "latitude", t(format!("{lat:.6}")))
            .field(StateKey::Gps, "longitude", t(format!("{lon:.6}")))
            .field(StateKey::Gps, "eph", t(format!("{eph:.1}")))
    }

    /// Drop the fix (no-fix state: the marker greys out, grows to its
    /// dead-reckoning size and runs its sonar rings).
    pub fn gps_clear(self) -> Self {
        self.field(StateKey::Gps, "latitude", t(""))
            .field(StateKey::Gps, "longitude", t(""))
            .field(StateKey::Gps, "eph", t(""))
    }

    /// `engine-ecu.power`, mW on the wire (drives the energy/recuperation display).
    pub fn power(self, milliwatts: i64) -> Self {
        self.field(StateKey::EngineEcu, "power", i(milliwatts))
    }

    /// `engine-ecu.odometer` — **metres** on the wire. The bottom bar prints
    /// `floor(odometer / 100) / 10` km (`viewmodel::total_text`).
    pub fn odometer_m(self, meters: i64) -> Self {
        self.field(StateKey::EngineEcu, "odometer", i(meters))
    }

    // ------------------------------------------------------------- battery

    /// `battery:<slot>` charge plus derived fields (`voltage` 42.0–58.8 V,
    /// `remaining-capacity`, `low-soc`).
    pub fn battery(mut self, slot: u8, pct: i64) -> Self {
        let key = if slot == 0 {
            StateKey::Battery0
        } else {
            StateKey::Battery1
        };
        let mv = 42_000 + pct * 168;
        self.ops.push(push(
            key,
            &[
                ("charge", i(pct)),
                ("voltage", i(mv)),
                ("remaining-capacity", i((pct * 47_000 + 50) / 100)),
                ("low-soc", t(if pct <= 10 { "true" } else { "false" })),
            ],
        ));
        self
    }

    /// `battery:<slot>.present`.
    pub fn battery_present(self, slot: u8, present: bool) -> Self {
        let key = if slot == 0 {
            StateKey::Battery0
        } else {
            StateKey::Battery1
        };
        self.field(key, "present", t(if present { "true" } else { "false" }))
    }

    /// `cb-battery` (the 12 V control-board pack): `charge` + `present`.
    pub fn cb_battery(mut self, pct: i64) -> Self {
        self.ops.push(push(
            StateKey::CbBattery,
            &[("present", t("true")), ("charge", i(pct))],
        ));
        self
    }

    /// `aux-battery` — sets `charge` (shown on `TopBar`; the designer AUX
    /// warning keys off `aux-battery.voltage` below 11700 mV, see [`NO_CONSUMER`]).
    pub fn aux_battery(mut self, pct: i64) -> Self {
        self.ops.push(push(
            StateKey::AuxBattery,
            &[("present", t("true")), ("charge", i(pct))],
        ));
        self
    }

    // ------------------------------------------------------- vehicle state

    /// `vehicle.state` — drives the cluster, shutdown path, and status indicators.
    pub fn vehicle_state(self, state: &str) -> Self {
        self.field(StateKey::Vehicle, "state", t(state))
    }

    /// `vehicle.blinker:state` (`off`/`left`/`right`/`both`).
    pub fn blinker(self, state: &str) -> Self {
        self.field(StateKey::Vehicle, "blinker:state", t(state))
    }

    /// `vehicle.kickstand` (`down`/`up`).
    pub fn kickstand(self, state: &str) -> Self {
        self.field(StateKey::Vehicle, "kickstand", t(state))
    }

    /// `vehicle.main-power` (`on`/`off`).
    pub fn main_power(self, on: bool) -> Self {
        self.field(
            StateKey::Vehicle,
            "main-power",
            t(if on { "on" } else { "off" }),
        )
    }

    /// `vehicle.seatbox:lock` (`open`/`closed`).
    pub fn seatbox(self, lock: &str) -> Self {
        self.field(StateKey::Vehicle, "seatbox:lock", t(lock))
    }

    /// A raw momentary input level on the `vehicle` hash — the fields
    /// `scootie-vehicle`'s `publish_input_level` writes (`brake:left`,
    /// `brake:right`, `seatbox:button`, `horn:button`) and the UI reads for *state*.
    pub fn input(self, name: &str, on: bool) -> Self {
        self.field(StateKey::Vehicle, name, t(if on { "on" } else { "off" }))
    }

    /// A momentary-button **edge**, matching `scootie-vehicle`'s output: the
    /// `vehicle` hash level (`state_push`) **and** the `buttons` topic event
    /// (`"<input>:on"`/`"<input>:off"`) in one `Op` pair. `name` is the hash
    /// field name; the topic event name drops the `:button` suffix.
    pub fn button(self, name: &str, on: bool) -> Self {
        let event = match name {
            "seatbox:button" => "seatbox",
            "horn:button" => "horn",
            other => other,
        };
        self.input(name, on).topic(
            crate::consts::TOPIC_BUTTONS,
            format!("{event}:{}", if on { "on" } else { "off" }),
        )
    }

    // ------------------------------------------------------ ambient / nav

    /// `scooter.temperature` — the ambient °C in the top status bar.
    pub fn ambient(self, celsius: f64) -> Self {
        self.field(StateKey::Scooter, "temperature", t(format!("{celsius:.1}")))
    }

    /// `scooter.temperature` cleared (the sensor drops out).
    pub fn ambient_clear(self) -> Self {
        self.field(StateKey::Scooter, "temperature", t(""))
    }

    /// `navigation.road-name` — the dial's road pill.
    pub fn road(self, name: &str) -> Self {
        self.field(StateKey::Navigation, "road-name", t(name))
    }

    /// `navigation.speed-limit` — the StVO sign ("30", "none", ""; empty hides).
    pub fn speed_limit(self, limit: &str) -> Self {
        self.field(StateKey::Navigation, "speed-limit", t(limit))
    }

    /// `trip` — the bottom stats bar (`distance-m`, `duration-s`,
    /// `average-speed-kmh`).
    pub fn trip(mut self, distance_m: i64, duration_s: i64, avg_kmh: f64) -> Self {
        self.ops.push(push(
            StateKey::Trip,
            &[
                ("distance-m", i(distance_m)),
                ("duration-s", i(duration_s)),
                ("average-speed-kmh", t(format!("{avg_kmh:.1}"))),
            ],
        ));
        self
    }

    // --------------------------------------------------------- appearance

    /// `dashboard.theme` (`dark`/`light`/`auto`).
    pub fn theme(self, theme: &str) -> Self {
        self.setting(crate::settings::THEME, theme)
    }

    /// `dashboard.map.view-mode` (`3d`/`2d`) — consumed by `Service::map_view_2d`
    /// when rendering the map screen (`settings::MAP_VIEW_MODE`).
    pub fn map_view(self, mode: &str) -> Self {
        self.setting(crate::settings::MAP_VIEW_MODE, mode)
    }

    /// `dashboard.hop-on-combo` — the hop-on combo setting.
    pub fn hop_on_combo(self, combo: &str) -> Self {
        self.setting(crate::settings::HOP_ON_COMBO, combo)
    }

    // -------------------------------------------------------------- faults

    /// Clear all active `<source>:fault` sets.
    pub fn faults_clear(self) -> Self {
        let mut s = self;
        for source in FAULT_SOURCES {
            s = s.fault_clear(source, 0);
        }
        s
    }

    /// `Set.add <source>:fault <code>` — raise one active fault.
    pub fn fault(mut self, source: &str, code: i64) -> Self {
        self.ops
            .push(Op::SetAdd(fault_set(source), code.to_string()));
        self
    }

    /// `Set.remove <source>:fault <code>` — clear one active fault. `code == 0`
    /// clears the whole set.
    pub fn fault_clear(mut self, source: &str, code: i64) -> Self {
        if code == 0 {
            self.ops.push(Op::SetClear(fault_set(source)));
        } else {
            self.ops
                .push(Op::SetRemove(fault_set(source), code.to_string()));
        }
        self
    }

    /// `scooter:hop-on` queue — `engage` / `release` (the UI's own command).
    pub fn hop_on(mut self, command: &str) -> Self {
        self.ops
            .push(Op::Queue(Q_HOP_ON.to_string(), command.as_bytes().to_vec()));
        self
    }

    // ------------------------------------------------------------ presets

    /// Apply a named simulator preset.
    pub fn preset(self, name: &str) -> Sim {
        match name {
            "parked" => self.parked(),
            "ready" => self.parked().ready(),
            // The genuine offline preview is route1 at Schillerstraße, Berlin.
            "navigation" => self
                .parked()
                .ready()
                .speed(21)
                .power(800_000)
                .gps(52.50993, 13.305006, 0.0)
                .road("Schillerstraße")
                .topic("simulator:view", b"map".to_vec()),
            "driving" => self.parked().ready().apply_autodrive(25.0),
            "driving-fast" => self.parked().ready().apply_autodrive(45.0),
            "low-battery" => self.parked().battery(0, 8).battery(1, 5),
            "single-battery" => self.parked().battery_present(1, false),
            "charging" => self
                .parked()
                .field(StateKey::Battery0, "charging", Val::Bool(true))
                .field(StateKey::Battery1, "charging", Val::Bool(true)),
            // `no-gps` / `offline` map to `parked`.
            "no-gps" | "offline" => self.parked(),
            "off" => self.vehicle_state("off").speed(0),
            _ => self,
        }
    }

    /// Default `parked` preset.
    fn parked(self) -> Sim {
        self.faults_clear()
            .vehicle_state(STATE_PARKED)
            .kickstand("down")
            .main_power(true)
            .seatbox("closed")
            .blinker("off")
            .speed(0)
            .power(0)
            .odometer_m(0)
            .battery(0, 80)
            .battery_present(0, true)
            .field(StateKey::Battery0, "charging", Val::Bool(false))
            .battery(1, 75)
            .battery_present(1, true)
            .field(StateKey::Battery1, "charging", Val::Bool(false))
            .cb_battery(95)
            .aux_battery(100)
            .field(StateKey::AuxBattery, "voltage", i(12_500))
            .ambient(18.5)
            .road("Alexanderplatz")
            .speed_limit("30")
            .trip(0, 0, 0.0)
    }

    fn ready(self) -> Sim {
        self.vehicle_state("ready-to-drive")
            .kickstand("up")
            .seatbox("closed")
    }
}

/// A preset's auto-drive is started by the *bin* (it owns the timer), so the
/// pure builder only records the intent. The bin reads it back with
/// [`Sim::autodrive_target`].
impl Sim {
    fn apply_autodrive(mut self, target_kmh: f64) -> Sim {
        self.autodrive = Some(target_kmh);
        self
    }

    /// The auto-drive target a `preset` requested, if any.
    pub fn autodrive_target(&self) -> Option<f64> {
        self.autodrive
    }
}

/// Fault set source names supported by the simulator.
pub const FAULT_SOURCES: &[&str] = &[
    "engine-ecu",
    "battery:0",
    "battery:1",
    "vehicle",
    "ble",
    "internet",
];

/// Bus set name for a source's active faults.
pub fn fault_set(source: &str) -> String {
    format!("{source}:fault")
}

/// Canonical title/body for simulator severity buttons, shared with the
/// offscreen capture binary; `None` yields a generic notification.
pub fn notification_payload(severity: Option<Severity>) -> (&'static str, &'static str) {
    match severity {
        Some(Severity::Warning) => ("Simulator warning", "Local test notification"),
        Some(Severity::Error) => ("Simulator error", "Local test transient error"),
        Some(Severity::Critical) => ("Simulator critical", "Local test critical condition"),
        _ => ("Notification", ""),
    }
}

/// Vehicle-state wire names selectable in the simulator panel.
pub const VEHICLE_STATES: &[&str] = &[
    "parked",
    "ready-to-drive",
    "stand-by",
    "off",
    STATE_SHUTTING_DOWN,
    "booting",
    "hibernating",
    "waiting-hibernation",
];

/// Fields a control writes but the running `scootie-ui` still does not render:
/// `(field, why)`. The simulator still writes them (the bus stays truthful);
/// they are not claimed as visible until a UI consumer is wired.
pub const NO_CONSUMER: &[(&str, &str)] = &[(
    "aux-battery.charge",
    "the designer AUX warning uses voltage below 11700 mV; use aux-voltage to exercise it",
)];

// ------------------------------------------------------------------ auto-drive

/// Pure auto-drive model: 5 km/h/s acceleration toward target speed,
/// accumulating odometer and trip distance while draining the two main packs.
#[derive(Clone, Debug)]
pub struct AutoDrive {
    target_kmh: f64,
    pub speed_kmh: f64,
    /// `engine-ecu.odometer`, **metres** on the wire.
    odometer_m: i64,
    distance_m: f64,
    duration_s: f64,
    battery: [f64; 2],
    /// Accumulated distance since the last whole-metre push (fractional m).
    since_push_m: f64,
    route: Option<SimRoute>,
    route_distance_m: f64,
    paused: bool,
}

/// `autoDriveTick`'s acceleration, km/h per second.
pub const AUTODRIVE_ACCEL_KMH_S: f64 = 5.0;

impl AutoDrive {
    pub fn set_target(&mut self, target_kmh: f64) {
        self.target_kmh = target_kmh.clamp(0.0, 100.0);
    }

    /// Begin driving toward `target_kmh`; `odometer_m` is the current
    /// `engine-ecu.odometer` (metres), `battery` the charge of packs 0 and 1
    /// (drained as the distance grows).
    pub fn start(target_kmh: f64, odometer_m: i64, battery: [f64; 2]) -> AutoDrive {
        AutoDrive {
            target_kmh: target_kmh.clamp(0.0, 100.0),
            speed_kmh: 0.0,
            odometer_m,
            distance_m: 0.0,
            duration_s: 0.0,
            battery,
            since_push_m: 0.0,
            route: None,
            route_distance_m: 0.0,
            paused: false,
        }
    }

    pub fn target_kmh(&self) -> f64 {
        self.target_kmh
    }

    /// Loading a route parks at its start. Starting again resumes this cursor;
    /// only an explicit load/reset rewinds it.
    pub fn set_route(&mut self, route: Option<SimRoute>) -> Vec<Op> {
        self.route = route;
        self.route_distance_m = 0.0;
        let mut ops = self.pause();
        ops.extend(
            Sim::new()
                .field(
                    StateKey::Navigation,
                    "simulator-route",
                    t(self.route.as_ref().map_or("", SimRoute::geojson)),
                )
                .take(),
        );
        ops.extend(self.route_state().take());
        ops
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn finished(&self) -> bool {
        self.route
            .as_ref()
            .is_some_and(|r| self.route_distance_m >= r.length_m())
    }

    pub fn pause(&mut self) -> Vec<Op> {
        self.paused = true;
        self.speed_kmh = 0.0;
        Sim::new()
            .speed(0)
            .power(0)
            .field(StateKey::Gps, "speed", t("0"))
            .take()
    }

    pub fn resume(&mut self) {
        if !self.finished() {
            self.paused = false;
        }
    }

    pub fn reset_route(&mut self) -> Vec<Op> {
        self.route_distance_m = 0.0;
        let mut ops = self.pause();
        ops.extend(self.route_state().take());
        ops
    }

    fn route_state(&self) -> Sim {
        let Some(route) = &self.route else {
            return Sim::new();
        };
        let (lat, lon, course) = route.position(self.route_distance_m);
        let progress = route.progress(self.route_distance_m);
        Sim::new()
            .gps(lat, lon, 0.0)
            .field(StateKey::Gps, "course", t(format!("{course:.2}")))
            .field(StateKey::Gps, "speed", t(format!("{:.2}", self.speed_kmh)))
            .road(progress.road)
            .field(
                StateKey::Navigation,
                "route-remaining-m",
                i(progress.remaining_m.round() as i64),
            )
            .field(
                StateKey::Navigation,
                "maneuver-distance-m",
                i(progress.maneuver_m.round() as i64),
            )
            .field(StateKey::Navigation, "maneuver-type", t(progress.kind))
            .field(
                StateKey::Navigation,
                "maneuver-instruction",
                t(progress.instruction),
            )
            .field(StateKey::Navigation, "next-street", t(progress.next_street))
            .field(
                StateKey::Navigation,
                "route-arrived",
                Val::Bool(self.finished()),
            )
    }

    /// Advance by `dt_ms` and return the ops to publish, or an empty list when
    /// nothing changed by enough to be worth a bus write.
    pub fn tick(&mut self, dt_ms: u64) -> Vec<Op> {
        if self.paused || dt_ms == 0 {
            return Vec::new();
        }
        let dt = dt_ms as f64 / 1000.0;
        let step = AUTODRIVE_ACCEL_KMH_S * dt;
        if self.speed_kmh < self.target_kmh {
            self.speed_kmh = (self.speed_kmh + step).min(self.target_kmh);
        } else if self.speed_kmh > self.target_kmh {
            self.speed_kmh = (self.speed_kmh - step).max(self.target_kmh);
        }

        let mut dist_m = self.speed_kmh / 3.6 * dt;
        if let Some(route) = &self.route {
            dist_m = dist_m.min((route.length_m() - self.route_distance_m).max(0.0));
            self.route_distance_m += dist_m;
            if self.finished() {
                // Never drift past the destination or add phantom odometer
                // distance while braking there. Reset is required to replay.
                self.speed_kmh = 0.0;
                self.paused = true;
            }
        }
        self.since_push_m += dist_m;
        let previous_m = self.distance_m.round() as i64;
        self.distance_m += dist_m;
        self.duration_s += dt;
        // Carry fractional metres across ticks; rounding every 250 ms drifts.
        self.odometer_m += self.distance_m.round() as i64 - previous_m;
        for b in &mut self.battery {
            *b = (*b - 0.06 * dt).max(0.0);
        }

        let mut s = Sim::new()
            .speed(self.speed_kmh.round() as i64)
            .power((9_600.0 * self.speed_kmh).round() as i64)
            .odometer_m(self.odometer_m)
            .trip(
                self.distance_m.round() as i64,
                self.duration_s.round() as i64,
                if self.duration_s > 0.0 {
                    (self.distance_m / 1000.0) / (self.duration_s / 3600.0)
                } else {
                    0.0
                },
            );
        if self.since_push_m >= 10.0 {
            self.since_push_m = 0.0;
            s = s.battery(0, self.battery[0].round() as i64);
            s = s.battery(1, self.battery[1].round() as i64);
        }
        s.ops.extend(self.route_state().take());
        s.take()
    }
}

// ------------------------------------------------------------------ controls

/// The control list the panel and the usage note share: `(command, what it
/// writes)`.
pub const CONTROLS: &[(&str, &str)] = &[
    ("preset <name>", "load a simulator preset (parked, ready, driving, driving-fast, low-battery, single-battery, charging, navigation, off)"),
    ("speed <kmh>", "engine-ecu.speed"),
    ("power <watts>", "engine-ecu.power"),
    ("autodrive <kmh>", "start the auto-drive loop"),
    ("route <berlin|off>", "load the Berlin example at its start, or disable route following"),
    ("pause", "pause auto-drive without losing route progress"),
    ("resume", "resume auto-drive from the current route position"),
    ("reset", "rewind the loaded route and pause"),
    ("stop", "stop the auto-drive loop"),
    ("battery <0|1> <pct>", "battery:<slot> charge/voltage/low-soc"),
    ("battery-present <0|1> <0|1>", "battery:<slot>.present"),
    ("cbb <pct>", "cb-battery charge"),
    ("aux <pct>", "aux-battery charge (AUX warning uses voltage)"),
    ("aux-voltage <mv>", "aux-battery voltage; below 11700 mV shows the AUX warning"),
    ("state <wire>", "vehicle.state"),
    ("blinker <off|left|right|both>", "vehicle.blinker:state"),
    (
        "gps <lat> <lon> [eph]",
        "gps.latitude/.longitude/.eph — the map camera and the marker's accuracy circle",
    ),
    ("gps-clear", "drop the fix (the marker greys out and its sonar rings run)"),
    ("kickstand <down|up>", "vehicle.kickstand"),
    ("main-power <on|off>", "vehicle.main-power"),
    ("seatbox <open|closed>", "vehicle.seatbox:lock"),
    (
        "press <input> / release <input>",
        "vehicle.<input>=on|off  AND  buttons topic \"<input>:on|off\" — matches \
         scootie-vehicle publish_input_level (brake:left|brake:right|seatbox:button|horn:button)",
    ),
    (
        "tap <input> / double-tap <input>",
        "a whole down+up (or down+up+down+up) edge pair, sub-second by construction — \
         exercising the event-driven buttons topic path",
    ),
    ("temp <c>", "scooter.temperature"),
    ("temp-clear", "clear scooter.temperature"),
    ("road <name>", "navigation.road-name"),
    ("roadmode <street|limit|overspeed|none>", "dashboard.road-display"),
    ("limit <n|none|->", "navigation.speed-limit"),
    ("total <km>", "engine-ecu.odometer in metres (km x 1000)"),
    ("trip <m> <s> <avg_kmh>", "trip stats"),
    ("fault <source> <code>", "add to <source>:fault (drives the engine telltale + the dock)"),
    ("unfault <source> <code>", "remove from <source>:fault"),
    ("faults-clear", "clear every simulated fault set"),
    ("theme <dark|light|auto>", "dashboard.theme"),
    ("screen <map|cluster>", "desktop view selection"),
    ("map <2d|3d>", "dashboard.map.view-mode (requires a map-enabled build)"),
    ("combo <LB|RB|HORN|BL|BR|SBOX|...>", "dashboard.hop-on-combo"),
    ("hop-on <engage|release>", "scooter:hop-on queue"),
    ("screen shutdown", "vehicle.state=shutting-down (blacks the panel out)"),
    ("dump <key>", "read a state key back (vehicle, engine-ecu, battery:0, ...)"),
    ("help", "print this list"),
    ("quit", "leave the simulator"),
];

#[cfg(test)]
#[path = "../tests/unit/sim.rs"]
mod tests;
