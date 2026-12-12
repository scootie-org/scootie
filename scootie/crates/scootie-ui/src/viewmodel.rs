//! The cluster view-model: bus state in, display fields out — pure, so it can
//! be asserted off-hardware (the Slint scene cannot).
//!
//! All cluster state lives in one structured [`Cluster`] with a single `apply`
//! method, fed by [`crate::service::Service::pump`] from the typed broker keys.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::consts::STATE_PARKED;

/// `blinker:state` — the vehicle service's four wire values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Blinker {
    #[default]
    Off,
    Left,
    Right,
    Both,
}

impl Blinker {
    fn parse(s: &str) -> Blinker {
        match s {
            "left" => Blinker::Left,
            "right" => Blinker::Right,
            "both" => Blinker::Both,
            _ => Blinker::Off,
        }
    }
}

/// Core vehicle state (`vehicle`, `scooter`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VehicleState {
    /// `vehicle.state` — the raw wire value.
    pub state: String,
    pub blinker: Blinker,
    /// `vehicle.main-power` — 1 means the 48 V bus is cut.
    pub main_power_off: bool,
    /// `vehicle.unable-to-drive` — `on` means the ECU reports the scooter
    /// cannot be driven (lights the engine fault indicator).
    pub unable_to_drive: bool,
    /// `vehicle.seatbox:lock` — Closed(1).
    pub seatbox_closed: bool,
    /// `vehicle.auto-standby-deadline` — Unix timestamp in seconds when parked idle standby fires.
    pub auto_standby_deadline_s: Option<i64>,
    /// `vehicle.dbc-updating` — true while a DBC OTA update owns the panel.
    pub dbc_updating: bool,
    /// `scooter.temperature` — ambient °C (float on the wire).
    pub temp_c: Option<f64>,
}

/// Drivetrain and distance readings (`engine-ecu`, `trip`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DriveTelemetry {
    /// Wheel-corrected speed (the legislated speed shown on the cluster).
    pub speed_kmh: i64,
    /// `engine-ecu.power`, mW on the wire, W on screen.
    pub power_w: i64,
    /// `engine-ecu.odometer` — **metres** on the wire (formatted as km floored
    /// to 100 m in [`total_text`]).
    pub odometer_m: i64,
    /// `trip.distance-m` — the bottom stats bar (`total` is derived from the
    /// odometer).
    pub trip_distance_m: Option<i64>,
}

/// One removable 48 V propulsion battery pack (`battery:0`, `battery:1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MainBatteryPack {
    pub charge_pct: Option<i64>,
    pub health_pct: Option<i64>,
    pub voltage_mv: Option<i64>,
    /// Explicit charging indication. Current BMS producers do not publish it;
    /// simulators can exercise the designer charging state without treating
    /// negative motor power (regeneration) as an external charger.
    pub charging: bool,
    pub low_soc: bool,
    /// `battery:<n>.state` == Active(3) — a pack currently active in the drivetrain.
    pub active: bool,
}

/// 12 V auxiliary and control-board packs (`aux-battery`, `cb-battery`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LowVoltageBatteries {
    /// `aux-battery` — the 12 V auxiliary pack: charge %, voltage, and whether
    /// any field has been published (the wire has no explicit `present`, unlike CBB).
    pub aux_charge_pct: Option<i64>,
    pub aux_voltage_mv: Option<i64>,
    pub aux_present: bool,
    /// `cb-battery.charge` / `.present` / `.voltage` — the 12 V control-board pack.
    pub cb_charge_pct: Option<i64>,
    pub cb_voltage_mv: Option<i64>,
    pub cb_present: bool,
}

/// Active fault code sets (`engine-ecu:fault`, `battery:0:fault`, `battery:1:fault`).
/// Stored as broker sets, read with `set_all`, and pushed in by [`Cluster::set_faults`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    pub ecu: Vec<String>,
    pub battery0: Vec<String>,
    pub battery1: Vec<String>,
}

/// BLE, cellular, SIM, and cloud connectivity (`ble`, `internet`, `modem`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connectivity {
    pub bluetooth_status: Option<String>,
    /// Live BLE pairing PIN (`ble.pin-code`).
    pub ble_pin: Option<String>,
    pub internet_status: Option<String>,
    pub cloud_status: Option<String>,
    pub signal_quality: Option<i64>,
    pub access_tech: Option<String>,
    pub sim_imei: Option<String>,
    pub sim_iccid: Option<String>,
    pub modem_power_state: Option<String>,
    pub modem_apn: Option<String>,
}

/// Live GPS fix state (`gps`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpsState {
    /// `gps.latitude` / `.longitude` — the map camera's position. Absent until
    /// there is a fix; the map then falls back to Berlin (`mapstate::FALLBACK`).
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub course: Option<f64>,
    /// `gps.eph` — the fix's estimated error in metres, which sizes the map
    /// marker's accuracy circle (30–60 px).
    pub eph: Option<f64>,
    /// `gps.active` / `.fix` / `.timestamp` / `.satellites-*` for fix freshness and SystemInfo.
    pub active: Option<bool>,
    pub fix: Option<String>,
    pub timestamp: Option<String>,
    pub satellites_used: Option<i64>,
    pub satellites_visible: Option<i64>,
}

/// Road HUD and active navigation target (`navigation`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NavTarget {
    /// `navigation.road-name` / `.speed-limit` / `.destination` / `.latitude` / `.longitude` / `.address`.
    pub road_name: Option<String>,
    pub speed_limit: Option<String>,
    /// True while `navigation.destination` holds an active target.
    pub active: bool,
    pub dest_lat: Option<f64>,
    pub dest_lon: Option<f64>,
    pub dest_address: Option<String>,
    #[cfg(feature = "desktop")]
    pub simulator: SimulatorNavigation,
}

/// Live component versions & serial (`version:mdb`, `version:dbc`, `system`, `engine-ecu`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FirmwareInfo {
    pub mdb: Option<String>,
    pub dbc: Option<String>,
    pub nrf: Option<String>,
    pub ecu_fw: Option<String>,
    pub ecu_app: Option<String>,
    pub serial_number: Option<String>,
}

/// OTA update state (`ota`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OtaState {
    pub mdb_status: Option<String>,
    pub dbc_status: Option<String>,
    pub mdb_version: Option<String>,
    pub dbc_version: Option<String>,
    pub mdb_progress: Option<i64>,
    pub dbc_progress: Option<i64>,
}

/// Keycard service feedback (`keycard`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeycardFeedback {
    pub command_result: Option<String>,
    pub command_error: Option<String>,
}

/// What the cluster screen renders. `Option`s are `None` until the producer has
/// published the field (no fabricated zero: a missing battery must not read
/// "0 %").
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Cluster {
    pub vehicle: VehicleState,
    pub drive: DriveTelemetry,
    pub packs: [MainBatteryPack; 2],
    pub low_voltage: LowVoltageBatteries,
    pub faults: Faults,
    pub connectivity: Connectivity,
    pub gps: GpsState,
    pub nav: NavTarget,
    pub firmware: FirmwareInfo,
    pub ota: OtaState,
    pub keycard: KeycardFeedback,
}

/// Desktop route fixtures use the ordinary GPS/navigation bus snapshots. This
/// does not pretend to be a device routing service or a trip planner.
#[cfg(feature = "desktop")]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SimulatorNavigation {
    pub route: Option<String>,
    pub remaining_m: i64,
    pub maneuver_m: i64,
    pub maneuver: String,
    pub instruction: String,
    pub next_street: String,
    pub arrived: bool,
}

impl Cluster {
    pub fn new() -> Cluster {
        Cluster::default()
    }

    /// The designer energy dial scales against the existing power-bar rating.
    pub fn energy_pct(&self) -> f32 {
        (self.drive.power_w as f32 / 3000.0 * 100.0).clamp(0.0, 100.0)
    }

    pub fn dual_battery(&self) -> bool {
        self.packs[0].charge_pct.is_some() && self.packs[1].charge_pct.is_some()
    }

    pub fn charging(&self) -> bool {
        self.packs[0].charging || self.packs[1].charging
    }

    /// Nominal 45 km range per healthy full battery pack.
    /// This is an estimate and does not model riding conditions.
    pub fn range_km(&self) -> Option<i64> {
        let mut range = None;
        for pack in &self.packs {
            if let Some(charge) = pack.charge_pct {
                *range.get_or_insert(0.0) += 45.0 * charge as f64 / 100.0
                    * pack.health_pct.unwrap_or(100).clamp(0, 100) as f64
                    / 100.0;
            }
        }
        range.map(|km| km.floor() as i64)
    }

    pub fn overspeed(&self) -> bool {
        self.nav
            .speed_limit
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|limit| limit > 0 && self.drive.speed_kmh > limit)
    }

    /// `vehicle.state` == parked (drives the parked telltale).
    pub fn parked(&self) -> bool {
        self.vehicle.state == STATE_PARKED
    }

    /// Engine fault indicator — driven by the **active fault set**
    /// (`engine-ecu:fault`) rather than the lagging `fault:code` snapshot, plus
    /// the `unable-to-drive` toggle and the reachable main-power-lost branch.
    pub fn engine_fault(&self) -> bool {
        self.vehicle.unable_to_drive
            || !self.faults.ecu.is_empty()
            || (self.vehicle.main_power_off
                && self.vehicle.seatbox_closed
                && (self.vehicle.state == STATE_PARKED
                    || self.vehicle.state == "ready-to-drive"
                    || self.packs[0].active))
    }

    /// The active `engine-ecu:fault` set size (the dock's `ecu-fault` count).
    pub fn ecu_fault_count(&self) -> usize {
        self.faults.ecu.len()
    }

    pub fn has_ecu_fault(&self) -> bool {
        !self.faults.ecu.is_empty()
    }

    /// Battery fault indicator — true when a pack in play reports active faults.
    pub fn has_battery_fault(&self) -> bool {
        (self.packs[0].active && !self.faults.battery0.is_empty())
            || !self.faults.battery1.is_empty()
    }

    pub fn battery_fault_count(&self) -> usize {
        self.faults.battery0.len() + self.faults.battery1.len()
    }

    pub fn total_fault_count(&self) -> usize {
        self.faults.ecu.len() + self.faults.battery0.len() + self.faults.battery1.len()
    }

    /// True while navigation is active on the bus (or in a desktop route fixture).
    pub fn navigating(&self) -> bool {
        #[cfg(feature = "desktop")]
        if self.nav.simulator.route.is_some() {
            return true;
        }
        self.nav.active
    }

    // --------------------------------------------------------- power / regen

    /// `engine-ecu.power` in kW (mW on the wire → W in `power_w` → kW).
    pub fn power_kw(&self) -> f32 {
        self.drive.power_w as f32 / 1000.0
    }

    /// Recuperation fraction (0..=1): negative motor power scaled against the
    /// fixed regen maximum (0.54 kW for one pack, 1.08 kW for two).
    pub fn regen_frac(&self) -> f32 {
        if self.drive.power_w < 0 {
            ((-self.drive.power_w as f32 / 1000.0) / if self.dual_battery() { 1.08 } else { 0.54 })
                .min(1.0)
        } else {
            0.0
        }
    }

    /// Regenerating = negative motor power (`isRegenerating: motorCurrent < 0`).
    pub fn regenerating(&self) -> bool {
        self.drive.power_w < 0
    }

    /// The `<source>:fault` sets arrived from `set_all` (they are sets, not
    /// hash fields — `bus.rs` has no `StateKey` for them).
    pub fn set_faults(&mut self, ecu: &[String], battery0: &[String], battery1: &[String]) {
        self.faults.ecu = ecu.to_vec();
        self.faults.battery0 = battery0.to_vec();
        self.faults.battery1 = battery1.to_vec();
    }

    /// Formatted list of all currently active faults for `FaultsScreen`.
    pub fn active_fault_entries(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.total_fault_count());
        for code in &self.faults.ecu {
            out.push(format!("Engine ECU — Fault {code}"));
        }
        for code in &self.faults.battery0 {
            out.push(format!("Battery 1 — Fault {code}"));
        }
        for code in &self.faults.battery1 {
            out.push(format!("Battery 2 — Fault {code}"));
        }
        out
    }

    /// True when an OTA installation/preparation phase requires the Maintenance screen.
    pub fn ota_maintenance_label(&self) -> Option<String> {
        let format_status = |board: &str, status: &str, pct: Option<i64>| -> Option<String> {
            match status {
                "preparing" => Some(format!("Preparing {board} update…")),
                "installing" | "updating" => match pct {
                    Some(p) if (0..=100).contains(&p) => Some(format!("Updating {board} ({p}%)…")),
                    _ => Some(format!("Updating {board}…")),
                },
                "rebooting" => Some(format!("Rebooting {board}…")),
                _ => None,
            }
        };
        if let Some(s) = self.ota.dbc_status.as_deref() {
            if let Some(label) = format_status("DBC", s, self.ota.dbc_progress) {
                return Some(label);
            }
        }
        if let Some(s) = self.ota.mdb_status.as_deref() {
            if let Some(label) = format_status("MDB", s, self.ota.mdb_progress) {
                return Some(label);
            }
        }
        if self.vehicle.dbc_updating || self.vehicle.state == crate::consts::STATE_UPDATING {
            return Some("Updating firmware…".to_string());
        }
        None
    }

    /// Compact summary of OTA status for the Settings ▸ Updates row value label.
    pub fn ota_summary_label(&self) -> String {
        for (board, status, ver, pct) in [
            (
                "DBC",
                self.ota.dbc_status.as_deref(),
                self.ota.dbc_version.as_deref(),
                self.ota.dbc_progress,
            ),
            (
                "MDB",
                self.ota.mdb_status.as_deref(),
                self.ota.mdb_version.as_deref(),
                self.ota.mdb_progress,
            ),
        ] {
            match status {
                Some("checking") => return "Checking…".into(),
                Some("downloading") => {
                    return match pct {
                        Some(p) => format!("{board} {p}%"),
                        None => "Downloading".into(),
                    };
                }
                Some("installing" | "updating" | "preparing") => return "Installing".into(),
                Some("available") => {
                    return match ver {
                        Some(v) if !v.is_empty() => v.to_string(),
                        _ => "Available".into(),
                    };
                }
                Some("pending-reboot") => return "Reboot req.".into(),
                Some("error" | "install-failed" | "download-failed") => return "Error".into(),
                _ => {}
            }
        }
        if self.ota.mdb_status.as_deref() == Some("up-to-date")
            || self.ota.dbc_status.as_deref() == Some("up-to-date")
            || self.ota.mdb_status.as_deref() == Some("idle")
            || self.ota.dbc_status.as_deref() == Some("idle")
        {
            return "Up to date".into();
        }
        "Check".into()
    }

    /// Fold one key's published hash in. Returns `true` when a displayed field
    /// changed (the caller only repaints on a change).
    pub fn apply(&mut self, key: StateKey, fields: &Hash) -> bool {
        match key {
            StateKey::Vehicle => {
                let before = self.vehicle.clone();
                if let Some(v) = field_text(fields, "state") {
                    self.vehicle.state = v;
                }
                if let Some(v) = field_text(fields, "blinker:state") {
                    self.vehicle.blinker = Blinker::parse(&v);
                }
                // Engine fault inputs: the `unable-to-drive` toggle here; the
                // `<source>:fault` sets arrive through `set_faults`.
                if let Some(v) = field_text(fields, "main-power") {
                    // `1`/`off` = the 48 V bus is cut (`Toggle::Off`); the sim
                    // writes the wire string, the harness an int.
                    self.vehicle.main_power_off = matches!(v.as_str(), "1" | "off" | "false");
                }
                if let Some(v) = opt_text(fields, "unable-to-drive") {
                    self.vehicle.unable_to_drive = v == "on";
                }
                if let Some(v) = opt_text(fields, "seatbox:lock") {
                    self.vehicle.seatbox_closed = v == "1" || v == "closed";
                }
                self.vehicle.auto_standby_deadline_s = opt_int(fields, "auto-standby-deadline");
                self.vehicle.dbc_updating = field_bool(fields, "dbc-updating").unwrap_or(false);
                self.vehicle != before
            }
            StateKey::EngineEcu => {
                let before = self.drive;
                let mut fw_changed = false;
                if let Some(v) =
                    field_text(fields, "corrected-speed").or_else(|| field_text(fields, "speed"))
                {
                    if let Ok(n) = v.parse::<i64>() {
                        self.drive.speed_kmh = n;
                    }
                }
                if let Some(v) = field_int(fields, "power") {
                    self.drive.power_w = v / 1000;
                }
                if let Some(v) = field_int(fields, "odometer") {
                    self.drive.odometer_m = v;
                }
                if let Some(v) = opt_text(fields, "fw-version") {
                    if self.firmware.ecu_fw.as_deref() != Some(v.as_str()) {
                        self.firmware.ecu_fw = Some(v);
                        fw_changed = true;
                    }
                }
                if let Some(v) = opt_text(fields, "fw:app-version") {
                    if self.firmware.ecu_app.as_deref() != Some(v.as_str()) {
                        self.firmware.ecu_app = Some(v);
                        fw_changed = true;
                    }
                }
                self.drive != before || fw_changed
            }
            StateKey::Battery0 => {
                let before = self.packs[0];
                apply_pack(&mut self.packs[0], fields);
                self.packs[0] != before
            }
            StateKey::Battery1 => {
                let before = self.packs[1];
                apply_pack(&mut self.packs[1], fields);
                self.packs[1] != before
            }
            StateKey::AuxBattery => {
                let before = self.low_voltage;
                // The 12 V auxiliary pack has no `present` field on the wire,
                // so any published charge or voltage indicates it is present.
                self.low_voltage.aux_charge_pct = opt_int(fields, "charge");
                self.low_voltage.aux_voltage_mv = opt_int(fields, "voltage");
                self.low_voltage.aux_present = self.low_voltage.aux_charge_pct.is_some()
                    || field_int(fields, "voltage").is_some();
                self.low_voltage != before
            }
            StateKey::CbBattery => {
                let before = self.low_voltage;
                self.low_voltage.cb_charge_pct = opt_int(fields, "charge");
                self.low_voltage.cb_voltage_mv = opt_int(fields, "voltage");
                if let Some(v) = field_bool(fields, "present") {
                    self.low_voltage.cb_present = v;
                }
                self.low_voltage != before
            }
            StateKey::Scooter => {
                let before = self.vehicle.temp_c;
                // Empty / unparseable clears the reading (the sensor drops out).
                self.vehicle.temp_c = field_text(fields, "temperature")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|t| t.is_finite());
                self.vehicle.temp_c != before
            }
            StateKey::Navigation => {
                let before = self.nav.clone();
                self.nav.road_name = opt_text(fields, "road-name");
                self.nav.speed_limit = opt_text(fields, "speed-limit");
                self.nav.active = opt_text(fields, "destination").is_some();
                self.nav.dest_lat = field_text(fields, "latitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 90.0);
                self.nav.dest_lon = field_text(fields, "longitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 180.0);
                self.nav.dest_address = opt_text(fields, "address");
                #[cfg(feature = "desktop")]
                {
                    self.nav.simulator = SimulatorNavigation {
                        route: opt_text(fields, "simulator-route"),
                        remaining_m: opt_int(fields, "route-remaining-m").unwrap_or(0).max(0),
                        maneuver_m: opt_int(fields, "maneuver-distance-m").unwrap_or(0).max(0),
                        maneuver: opt_text(fields, "maneuver-type").unwrap_or_default(),
                        instruction: opt_text(fields, "maneuver-instruction").unwrap_or_default(),
                        next_street: opt_text(fields, "next-street").unwrap_or_default(),
                        arrived: field_bool(fields, "route-arrived").unwrap_or(false),
                    };
                }
                self.nav != before
            }
            StateKey::Gps => {
                let before = self.gps.clone();
                // Text on the wire; an empty/unparseable value clears the fix.
                self.gps.lat = field_text(fields, "latitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 90.0);
                self.gps.lon = field_text(fields, "longitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 180.0);
                self.gps.course = field_text(fields, "course")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v.rem_euclid(360.0));
                self.gps.eph = field_text(fields, "eph").and_then(|v| v.trim().parse::<f64>().ok());
                self.gps.active = field_bool(fields, "active");
                self.gps.fix = opt_text(fields, "fix");
                self.gps.timestamp = opt_text(fields, "timestamp");
                self.gps.satellites_used = opt_int(fields, "satellites-used");
                self.gps.satellites_visible = opt_int(fields, "satellites-visible");
                self.gps != before
            }
            StateKey::Ble => {
                let before = self.connectivity.clone();
                self.connectivity.bluetooth_status = opt_text(fields, "status");
                self.connectivity.ble_pin = opt_text(fields, "pin-code");
                self.connectivity != before
            }
            StateKey::Internet => {
                let before = self.connectivity.clone();
                self.connectivity.internet_status = opt_text(fields, "status");
                self.connectivity.cloud_status = opt_text(fields, "unu-cloud");
                self.connectivity.signal_quality = opt_int(fields, "signal-quality");
                self.connectivity.access_tech = opt_text(fields, "access-tech");
                self.connectivity.sim_imei = opt_text(fields, "sim-imei");
                self.connectivity.sim_iccid = opt_text(fields, "sim-iccid");
                self.connectivity != before
            }
            StateKey::Modem => {
                let before = self.connectivity.clone();
                self.connectivity.modem_power_state = opt_text(fields, "power-state");
                self.connectivity.modem_apn = opt_text(fields, "apn");
                self.connectivity != before
            }
            StateKey::VersionMdb => {
                let before = self.firmware.clone();
                self.firmware.mdb =
                    opt_text(fields, "version_id").or_else(|| opt_text(fields, "version"));
                self.firmware != before
            }
            StateKey::VersionDbc => {
                let before = self.firmware.clone();
                self.firmware.dbc =
                    opt_text(fields, "version_id").or_else(|| opt_text(fields, "version"));
                self.firmware != before
            }
            StateKey::System => {
                let before = self.firmware.clone();
                self.firmware.nrf = opt_text(fields, "nrf-fw-version");
                if self.firmware.mdb.is_none() {
                    self.firmware.mdb = opt_text(fields, "mdb-version");
                }
                self.firmware.serial_number = opt_text(fields, "serial-number");
                self.firmware != before
            }
            StateKey::Ota => {
                let before = self.ota.clone();
                self.ota.mdb_status = opt_text(fields, "status:mdb");
                self.ota.dbc_status = opt_text(fields, "status:dbc");
                self.ota.mdb_version = opt_text(fields, "update-version:mdb");
                self.ota.dbc_version = opt_text(fields, "update-version:dbc");
                self.ota.mdb_progress = opt_int(fields, "install-progress:mdb")
                    .or_else(|| opt_int(fields, "download-progress:mdb"));
                self.ota.dbc_progress = opt_int(fields, "install-progress:dbc")
                    .or_else(|| opt_int(fields, "download-progress:dbc"));
                self.ota != before
            }
            StateKey::Keycard => {
                let before = self.keycard.clone();
                self.keycard.command_result = opt_text(fields, "command-result");
                self.keycard.command_error = opt_text(fields, "command-error");
                self.keycard != before
            }
            StateKey::Trip => {
                let before = self.drive.trip_distance_m;
                self.drive.trip_distance_m = opt_int(fields, "distance-m");
                self.drive.trip_distance_m != before
            }
            _ => false,
        }
    }
}

fn apply_pack(pack: &mut MainBatteryPack, fields: &Hash) {
    pack.charge_pct = pack_charge(fields);
    pack.health_pct = opt_int(fields, "state-of-health");
    pack.voltage_mv = opt_int(fields, "voltage");
    pack.charging = pack.charge_pct.is_some() && field_bool(fields, "charging").unwrap_or(false);
    pack.low_soc = pack.charge_pct.is_some() && field_bool(fields, "low-soc").unwrap_or(false);
    if let Some(v) = opt_text(fields, "state") {
        pack.active = v == "active" || v == "3";
    }
}

/// `Hash` field as text (`Val::Absent` → `None`).
pub fn field_text(h: &Hash, key: &str) -> Option<String> {
    match h.get(key) {
        None | Some(Val::Absent) => None,
        Some(Val::Text(s)) => Some(s.clone()),
        Some(Val::Int(i)) => Some(i.to_string()),
        Some(Val::Bool(b)) => Some(b.to_string()),
        Some(Val::Float(f)) => Some(f.to_string()),
    }
}

/// `Hash` field as an integer, tolerating the text encoding of the wire.
pub fn field_int(h: &Hash, key: &str) -> Option<i64> {
    match h.get(key) {
        Some(Val::Int(i)) => Some(*i),
        Some(Val::Text(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

/// Like [`field_int`], but a present-but-unparseable value clears to `None`
/// (the `Option` fields above track the producer's live value, not just a
/// one-way latch).
pub fn opt_int(h: &Hash, key: &str) -> Option<i64> {
    field_text(h, key).and_then(|v| v.trim().parse::<i64>().ok())
}

/// Like [`field_text`], but an empty string clears to `None` (a HUD row with no
/// road name must vanish, not render an empty pill).
pub fn opt_text(h: &Hash, key: &str) -> Option<String> {
    field_text(h, key).filter(|v| !v.is_empty())
}

/// Format the bottom bar's `Total` odometer reading: `odometer_m` is in
/// **metres**, floored to the nearest 100 m and displayed in kilometres with
/// one decimal place (e.g. 107_000 m -> `"107.0"`).
pub fn total_text(odometer_m: i64) -> String {
    format!("{:.1}", (odometer_m / 100) as f64 / 10.0)
}

/// `Hash` field as a bool, tolerating `"true"`/`"1"`.
pub fn field_bool(h: &Hash, key: &str) -> Option<bool> {
    match h.get(key) {
        Some(Val::Bool(b)) => Some(*b),
        Some(Val::Int(0)) => Some(false),
        Some(Val::Int(1)) => Some(true),
        Some(Val::Text(s)) => match s.as_str() {
            "true" | "1" | "on" => Some(true),
            "false" | "0" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Explicit absence wins over the stale charge retained by a disconnected BMS.
fn pack_charge(fields: &Hash) -> Option<i64> {
    if field_bool(fields, "present") == Some(false) {
        return None;
    }
    opt_int(fields, "charge").map(|p| p.clamp(0, 100))
}

#[cfg(test)]
#[path = "../tests/unit/viewmodel_map_telemetry_tests.rs"]
mod map_telemetry_tests;
