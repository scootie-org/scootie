//! The cluster view-model: bus state in, display fields out — pure, so it can
//! be asserted off-hardware (the Slint scene cannot).
//!
//! The old UI split this across ~40 redis-mirroring stores (`VehicleStore`,
//! `EngineStore`, `BatteryStore`, …). Here it is one struct with one `apply`,
//! fed by [`crate::service::Service::pump`] from the typed bus keys.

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

/// What the cluster screen renders. `Option`s are `None` until the producer has
/// published the field (no fabricated zero: a missing battery must not read
/// "0 %").
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Cluster {
    /// `vehicle.state` — the raw wire value.
    pub vehicle_state: String,
    /// Wheel-corrected speed (the legislated display); `show-raw-speed` is not
    /// ported, so corrected is what the cluster shows.
    pub speed_kmh: i64,
    /// `engine-ecu.power`, mW on the wire, W on screen.
    pub power_w: i64,
    /// `engine-ecu.odometer` — **metres** on the wire (`UnifiedBottomStatusBar`
    /// prints `Math.floor(odometer / 100) / 10` km, i.e. km floored to 100 m).
    pub odometer_m: i64,
    pub battery_charge_pct: Option<i64>,
    pub low_battery: bool,
    pub battery0_health_pct: Option<i64>,
    pub battery1_health_pct: Option<i64>,
    /// Explicit charging indication. Current BMS producers do not publish it;
    /// simulators can exercise the designer charging state without treating
    /// negative motor power (regeneration) as an external charger.
    pub battery0_charging: bool,
    pub battery1_charging: bool,
    pub aux_voltage_mv: Option<i64>,
    pub bluetooth_status: Option<String>,
    pub internet_status: Option<String>,
    pub cloud_status: Option<String>,
    pub signal_quality: Option<i64>,
    pub access_tech: Option<String>,
    pub blinker: Blinker,

    /// `battery:0.state` == Active(3) — a pack actually in play (`TelltalePanel`).
    pub battery0_active: bool,
    /// `vehicle.main-power` — 1 means the 48 V bus is cut.
    pub main_power_off: bool,
    /// `vehicle.unable-to-drive` — `on` means the ECU reports the scooter
    /// cannot be driven (`TelltalePanel.engineFault`'s `isUnableToDrive === 0`).
    pub unable_to_drive: bool,
    /// The active-fault counts from the `<source>:fault` sets — `engine-ecu`,
    /// `battery:0`, `battery:1` (`TelltalePanel.engineFaultActive`/`batteryFault`).
    /// Redis sets, read with `set_all`, so they are pushed in by
    /// [`Cluster::set_faults`], not folded from a hash.
    pub ecu_faults: usize,
    pub battery0_faults: usize,
    pub battery1_faults: usize,
    /// Actual active fault code strings from `<source>:fault` sets.
    pub ecu_fault_codes: Vec<String>,
    pub battery0_fault_codes: Vec<String>,
    pub battery1_fault_codes: Vec<String>,
    /// `vehicle.seatbox:lock` — Closed(1).
    pub seatbox_closed: bool,
    /// `vehicle.auto-standby-deadline` — Unix timestamp in seconds when parked idle standby fires.
    pub auto_standby_deadline_s: Option<i64>,
    /// `vehicle.dbc-updating` — true while a DBC OTA update owns the panel.
    pub dbc_updating: bool,

    /// `aux-battery` — the 12 V auxiliary pack: charge % and whether any field
    /// has been published (the wire has no explicit `present`, unlike CBB).
    pub aux_charge_pct: Option<i64>,
    pub aux_present: bool,

    /// `battery:1.charge` — the second main pack, present only on a dual-pack
    /// scooter.
    pub battery1_charge_pct: Option<i64>,
    pub battery0_voltage_mv: Option<i64>,
    pub battery1_voltage_mv: Option<i64>,
    pub battery0_state: Option<String>,
    pub battery1_state: Option<String>,
    /// `cb-battery.charge` / `.present` / `.voltage` — the 12 V control-board pack.
    pub cb_charge_pct: Option<i64>,
    pub cb_voltage_mv: Option<i64>,
    pub cb_present: bool,
    /// `scooter.temperature` — ambient °C (float on the wire).
    pub temp_c: Option<f64>,
    /// `navigation.road-name` / `.speed-limit` / `.destination` / `.latitude` / `.longitude` / `.address`.
    pub road_name: Option<String>,
    pub speed_limit: Option<String>,
    /// True while `navigation.destination` holds an active target.
    pub nav_active: bool,
    pub nav_dest_lat: Option<f64>,
    pub nav_dest_lon: Option<f64>,
    pub nav_dest_address: Option<String>,
    /// `gps.latitude` / `.longitude` — the map camera's position. Absent until
    /// there is a fix; the map then falls back to Berlin (`mapstate::FALLBACK`,
    /// as `MapScreen.qml` does).
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub gps_course: Option<f64>,
    #[cfg(feature = "desktop")]
    pub simulator_navigation: SimulatorNavigation,
    /// `gps.eph` — the fix's estimated error in metres, which sizes the map
    /// marker's accuracy circle (`VehicleMarker.qml`: 30–60 px).
    pub gps_eph: Option<f64>,
    /// `gps.active` / `.fix` / `.timestamp` / `.satellites-*` for fix freshness and SystemInfo.
    pub gps_active: Option<bool>,
    pub gps_fix: Option<String>,
    pub gps_timestamp: Option<String>,
    pub gps_satellites_used: Option<i64>,
    pub gps_satellites_visible: Option<i64>,
    /// `trip.distance-m` — the bottom stats bar (`total` is derived from the
    /// odometer).
    pub trip_distance_m: Option<i64>,

    /// Live component versions & serial (`version:mdb`, `version:dbc`, `system`, `engine-ecu`).
    pub mdb_version: Option<String>,
    pub mdb_variant: Option<String>,
    pub dbc_version: Option<String>,
    pub nrf_version: Option<String>,
    pub ecu_fw_version: Option<String>,
    pub ecu_base_version: Option<String>,
    pub ecu_app_version: Option<String>,
    pub serial_number: Option<String>,

    /// Live BLE pairing PIN (`ble.pin-code`).
    pub ble_pin: Option<String>,

    /// Modem / SIM identity & network (`internet`, `modem`).
    pub sim_imei: Option<String>,
    pub sim_iccid: Option<String>,
    pub modem_power_state: Option<String>,
    pub modem_apn: Option<String>,
    pub modem_operator: Option<String>,

    /// OTA update state (`ota`).
    pub ota_mdb_status: Option<String>,
    pub ota_dbc_status: Option<String>,
    pub ota_mdb_version: Option<String>,
    pub ota_dbc_version: Option<String>,
    pub ota_mdb_progress: Option<i64>,
    pub ota_dbc_progress: Option<i64>,

    /// Keycard service feedback (`keycard`).
    pub keycard_command_result: Option<String>,
    pub keycard_command_error: Option<String>,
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
        (self.power_w as f32 / 3000.0 * 100.0)
            .clamp(0.0, 100.0)
    }

    pub fn dual_battery(&self) -> bool {
        self.battery_charge_pct.is_some() && self.battery1_charge_pct.is_some()
    }

    pub fn charging(&self) -> bool {
        self.battery0_charging || self.battery1_charging
    }

    /// Nominal 45 km range per healthy full battery pack.
    /// This is an estimate and does not model riding conditions.
    pub fn range_km(&self) -> Option<i64> {
        let packs = [(self.battery_charge_pct, self.battery0_health_pct),
                     (self.battery1_charge_pct, self.battery1_health_pct)];
        let mut range = None;
        for (charge, health) in packs {
            if let Some(charge) = charge {
                *range.get_or_insert(0.0) += 45.0 * charge as f64 / 100.0
                    * health.unwrap_or(100).clamp(0, 100) as f64 / 100.0;
            }
        }
        range.map(|km| km.floor() as i64)
    }

    pub fn overspeed(&self) -> bool {
        self.speed_limit.as_deref().and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|limit| limit > 0 && self.speed_kmh > limit)
    }

    /// `vehicle.state` == parked (`TelltalePanel.parked`).
    pub fn parked(&self) -> bool {
        self.vehicle_state == STATE_PARKED
    }

    /// `TelltalePanel.engineFault` — the ECU-fault branch is driven by the
    /// **active fault set** (`engine-ecu:fault`), not the `fault:code` snapshot,
    /// which can lag a clear and would latch the light, plus the
    /// `unable-to-drive` toggle and the reachable main-power-lost branch.
    pub fn engine_fault(&self) -> bool {
        self.unable_to_drive
            || self.ecu_faults > 0
            || (self.main_power_off
                && self.seatbox_closed
                && (self.vehicle_state == STATE_PARKED
                    || self.vehicle_state == "ready-to-drive"
                    || self.battery0_active))
    }

    /// The active `engine-ecu:fault` set size (the dock's `ecu-fault` count).
    pub fn ecu_fault_count(&self) -> usize {
        self.ecu_faults
    }

    pub fn has_ecu_fault(&self) -> bool {
        self.ecu_faults > 0
    }

    /// `TelltalePanel.batteryFault` — a pack in play reports faults.
    pub fn has_battery_fault(&self) -> bool {
        (self.battery0_active && self.battery0_faults > 0) || self.battery1_faults > 0
    }

    pub fn battery_fault_count(&self) -> usize {
        self.battery0_faults + self.battery1_faults
    }

    /// True while navigation is active on the bus (or in a desktop route fixture).
    pub fn navigating(&self) -> bool {
        #[cfg(feature = "desktop")]
        if self.simulator_navigation.route.is_some() {
            return true;
        }
        self.nav_active
    }

    // --------------------------------------------------------- power / regen

    /// `engine-ecu.power` in kW (mW on the wire → W in `power_w` → kW).
    pub fn power_kw(&self) -> f32 {
        self.power_w as f32 / 1000.0
    }

    /// `PowerDisplay.qml`: regen is a **negative** motor current/power; the fill
    /// is against the fixed regen max (`maxRegenKw` 0.54 single-pack).
    pub fn regen_frac(&self) -> f32 {
        if self.power_w < 0 {
            ((-self.power_w as f32 / 1000.0) / if self.dual_battery() { 1.08 } else { 0.54 }).min(1.0)
        } else {
            0.0
        }
    }

    /// Regenerating = negative motor power (`isRegenerating: motorCurrent < 0`).
    pub fn regenerating(&self) -> bool {
        self.power_w < 0
    }

    /// The `<source>:fault` sets arrived from `set_all` (they are sets, not
    /// hash fields — `bus.rs` has no `StateKey` for them).
    pub fn set_faults(&mut self, ecu: &[String], battery0: &[String], battery1: &[String]) {
        self.ecu_faults = ecu.len();
        self.battery0_faults = battery0.len();
        self.battery1_faults = battery1.len();
        self.ecu_fault_codes = ecu.to_vec();
        self.battery0_fault_codes = battery0.to_vec();
        self.battery1_fault_codes = battery1.to_vec();
    }

    /// Formatted list of all currently active faults for `FaultsScreen`.
    pub fn active_fault_entries(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.ecu_faults + self.battery0_faults + self.battery1_faults);
        for code in &self.ecu_fault_codes {
            out.push(format!("Engine ECU — Fault {code}"));
        }
        for code in &self.battery0_fault_codes {
            out.push(format!("Battery 1 — Fault {code}"));
        }
        for code in &self.battery1_fault_codes {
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
        if let Some(s) = self.ota_dbc_status.as_deref() {
            if let Some(label) = format_status("DBC", s, self.ota_dbc_progress) {
                return Some(label);
            }
        }
        if let Some(s) = self.ota_mdb_status.as_deref() {
            if let Some(label) = format_status("MDB", s, self.ota_mdb_progress) {
                return Some(label);
            }
        }
        if self.dbc_updating || self.vehicle_state == crate::consts::STATE_UPDATING {
            return Some("Updating firmware…".to_string());
        }
        None
    }

    /// Compact summary of OTA status for the Settings ▸ Updates row value label.
    pub fn ota_summary_label(&self) -> String {
        for (board, status, ver, pct) in [
            ("DBC", self.ota_dbc_status.as_deref(), self.ota_dbc_version.as_deref(), self.ota_dbc_progress),
            ("MDB", self.ota_mdb_status.as_deref(), self.ota_mdb_version.as_deref(), self.ota_mdb_progress),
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
        if self.ota_mdb_status.as_deref() == Some("up-to-date")
            || self.ota_dbc_status.as_deref() == Some("up-to-date")
            || self.ota_mdb_status.as_deref() == Some("idle")
            || self.ota_dbc_status.as_deref() == Some("idle")
        {
            return "Up to date".into();
        }
        "Check".into()
    }

    /// Fold one key's published hash in. Returns `true` when a displayed field
    /// changed (the caller only repaints on a change).
    pub fn apply(&mut self, key: StateKey, fields: &Hash) -> bool {
        let before = self.clone();
        match key {
            StateKey::Vehicle => {
                if let Some(v) = field_text(fields, "state") {
                    self.vehicle_state = v;
                }
                if let Some(v) = field_text(fields, "blinker:state") {
                    self.blinker = Blinker::parse(&v);
                }
                // `TelltalePanel.engineFault` inputs: the `unable-to-drive`
                // toggle here; the `<source>:fault` sets arrive through
                // `set_faults`.
                if let Some(v) = field_text(fields, "main-power") {
                    // `1`/`off` = the 48 V bus is cut (`Toggle::Off`); the sim
                    // writes the wire string, the harness an int.
                    self.main_power_off = matches!(v.as_str(), "1" | "off" | "false");
                }
                if let Some(v) = opt_text(fields, "unable-to-drive") {
                    self.unable_to_drive = v == "on";
                }
                if let Some(v) = opt_text(fields, "seatbox:lock") {
                    self.seatbox_closed = v == "1" || v == "closed";
                }
                self.auto_standby_deadline_s = opt_int(fields, "auto-standby-deadline");
                self.dbc_updating = field_bool(fields, "dbc-updating").unwrap_or(false);
            }
            StateKey::EngineEcu => {
                if let Some(v) = field_text(fields, "corrected-speed")
                    .or_else(|| field_text(fields, "speed"))
                {
                    if let Ok(n) = v.parse::<i64>() {
                        self.speed_kmh = n;
                    }
                }
                if let Some(v) = field_int(fields, "power") {
                    self.power_w = v / 1000;
                }
                if let Some(v) = field_int(fields, "odometer") {
                    self.odometer_m = v;
                }
                if let Some(v) = opt_text(fields, "fw-version") {
                    self.ecu_fw_version = Some(v);
                }
                if let Some(v) = opt_text(fields, "fw:base-version") {
                    self.ecu_base_version = Some(v);
                }
                if let Some(v) = opt_text(fields, "fw:app-version") {
                    self.ecu_app_version = Some(v);
                }
            }
            StateKey::Battery0 => {
                self.battery_charge_pct = pack_charge(fields);
                self.battery0_health_pct = opt_int(fields, "state-of-health");
                self.battery0_voltage_mv = opt_int(fields, "voltage");
                self.battery0_charging = self.battery_charge_pct.is_some()
                    && field_bool(fields, "charging").unwrap_or(false);
                self.low_battery = self.battery_charge_pct.is_some()
                    && field_bool(fields, "low-soc").unwrap_or(false);
                if let Some(v) = opt_text(fields, "state") {
                    self.battery0_active = v == "active" || v == "3";
                    self.battery0_state = Some(v);
                } else {
                    self.battery0_state = None;
                }
            }
            StateKey::AuxBattery => {
                // The 12 V pack: no `present` field on the wire, so any
                // published value means it is there (`BatteryDisplay.qml`).
                self.aux_charge_pct = opt_int(fields, "charge");
                self.aux_voltage_mv = opt_int(fields, "voltage");
                self.aux_present = self.aux_charge_pct.is_some()
                    || field_int(fields, "voltage").is_some();
            }
            StateKey::Battery1 => {
                self.battery1_charge_pct = pack_charge(fields);
                self.battery1_health_pct = opt_int(fields, "state-of-health");
                self.battery1_voltage_mv = opt_int(fields, "voltage");
                self.battery1_state = opt_text(fields, "state");
                self.battery1_charging = self.battery1_charge_pct.is_some()
                    && field_bool(fields, "charging").unwrap_or(false);
            }
            StateKey::CbBattery => {
                self.cb_charge_pct = opt_int(fields, "charge");
                self.cb_voltage_mv = opt_int(fields, "voltage");
                if let Some(v) = field_bool(fields, "present") {
                    self.cb_present = v;
                }
            }
            StateKey::Scooter => {
                // Empty / unparseable clears the reading (the sensor drops out).
                self.temp_c = field_text(fields, "temperature")
                    .and_then(|v| v.trim().parse::<f64>().ok()).filter(|t| t.is_finite());
            }
            StateKey::Navigation => {
                self.road_name = opt_text(fields, "road-name");
                self.speed_limit = opt_text(fields, "speed-limit");
                self.nav_active = opt_text(fields, "destination").is_some();
                self.nav_dest_lat = field_text(fields, "latitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 90.0);
                self.nav_dest_lon = field_text(fields, "longitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 180.0);
                self.nav_dest_address = opt_text(fields, "address");
                #[cfg(feature = "desktop")]
                {
                    self.simulator_navigation = SimulatorNavigation {
                        route: opt_text(fields, "simulator-route"),
                        remaining_m: opt_int(fields, "route-remaining-m").unwrap_or(0).max(0),
                        maneuver_m: opt_int(fields, "maneuver-distance-m").unwrap_or(0).max(0),
                        maneuver: opt_text(fields, "maneuver-type").unwrap_or_default(),
                        instruction: opt_text(fields, "maneuver-instruction").unwrap_or_default(),
                        next_street: opt_text(fields, "next-street").unwrap_or_default(),
                        arrived: field_bool(fields, "route-arrived").unwrap_or(false),
                    };
                }
            }
            StateKey::Gps => {
                // Text on the wire; an empty/unparseable value clears the fix.
                self.gps_lat = field_text(fields, "latitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 90.0);
                self.gps_lon = field_text(fields, "longitude")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && v.abs() <= 180.0);
                self.gps_course = field_text(fields, "course")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite()).map(|v| v.rem_euclid(360.0));
                self.gps_eph = field_text(fields, "eph")
                    .and_then(|v| v.trim().parse::<f64>().ok());
                self.gps_active = field_bool(fields, "active");
                self.gps_fix = opt_text(fields, "fix");
                self.gps_timestamp = opt_text(fields, "timestamp");
                self.gps_satellites_used = opt_int(fields, "satellites-used");
                self.gps_satellites_visible = opt_int(fields, "satellites-visible");
            }
            StateKey::Ble => {
                self.bluetooth_status = opt_text(fields, "status");
                self.ble_pin = opt_text(fields, "pin-code");
            }
            StateKey::Internet => {
                self.internet_status = opt_text(fields, "status");
                self.cloud_status = opt_text(fields, "unu-cloud");
                self.signal_quality = opt_int(fields, "signal-quality");
                self.access_tech = opt_text(fields, "access-tech");
                self.sim_imei = opt_text(fields, "sim-imei");
                self.sim_iccid = opt_text(fields, "sim-iccid");
            }
            StateKey::Modem => {
                self.modem_power_state = opt_text(fields, "power-state");
                self.modem_apn = opt_text(fields, "apn");
                self.modem_operator = opt_text(fields, "operator-name");
            }
            StateKey::VersionMdb => {
                self.mdb_version = opt_text(fields, "version_id")
                    .or_else(|| opt_text(fields, "version"));
                self.mdb_variant = opt_text(fields, "variant_id");
            }
            StateKey::VersionDbc => {
                self.dbc_version = opt_text(fields, "version_id")
                    .or_else(|| opt_text(fields, "version"));
            }
            StateKey::System => {
                self.nrf_version = opt_text(fields, "nrf-fw-version");
                if self.mdb_version.is_none() {
                    self.mdb_version = opt_text(fields, "mdb-version");
                }
                self.serial_number = opt_text(fields, "serial-number");
            }
            StateKey::Ota => {
                self.ota_mdb_status = opt_text(fields, "status:mdb");
                self.ota_dbc_status = opt_text(fields, "status:dbc");
                self.ota_mdb_version = opt_text(fields, "update-version:mdb");
                self.ota_dbc_version = opt_text(fields, "update-version:dbc");
                self.ota_mdb_progress = opt_int(fields, "install-progress:mdb")
                    .or_else(|| opt_int(fields, "download-progress:mdb"));
                self.ota_dbc_progress = opt_int(fields, "install-progress:dbc")
                    .or_else(|| opt_int(fields, "download-progress:dbc"));
            }
            StateKey::Keycard => {
                self.keycard_command_result = opt_text(fields, "command-result");
                self.keycard_command_error = opt_text(fields, "command-error");
            }
            StateKey::Trip => {
                self.trip_distance_m = opt_int(fields, "distance-m");
            }
            _ => {}
        }
        *self != before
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

/// The bottom bar's `Total` (`UnifiedBottomStatusBar.qml:138`):
/// `(Math.floor(odometer / 100) / 10).toFixed(1)`. `odometer` is **metres**, so
/// this is kilometres floored to the nearest 100 m — NOT `metres / 10`.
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
    if field_bool(fields, "present") == Some(false) { return None; }
    opt_int(fields, "charge").map(|p| p.clamp(0, 100))
}

#[cfg(test)]
#[path = "../tests/unit/viewmodel_map_telemetry_tests.rs"]
mod map_telemetry_tests;
