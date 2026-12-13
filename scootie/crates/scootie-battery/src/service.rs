//! The battery service: two reader slots, the vehicle/seatbox/aux inputs it
//! watches on the bus, coordinated pack admission, and the aux-low
//! keep-active override.
//!
//! Bus inputs are delivered via [`Service::apply_inputs`], which diffs watched
//! hashes into change events. Production feeds it a [`crate::mirror::BusMirror`]
//! snapshot so a quiet bus costs no IPC; tests can call [`Service::pump`] to
//! read and apply the same path synchronously.

use std::collections::BTreeMap;

use scootie_bus::broker::{field_bool, field_text, field_u64, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::admission::{Admission, SharedAdmission};
use crate::bus::{inhibitor_member, SET_POWER_INHIBITS};
use crate::config::{aux_low_latch, LiveSettings, Role, ServiceConfig};
use crate::device::NfcDevice;
use crate::mirror::Inputs;
use crate::reader::{Env, Reader, VehicleState};

/// The settings keys the service hot-reloads.
const S_KEEP_ACTIVE: &str = "scooter.battery-keep-active-on-seatbox-open";
const S_MAX_DELTA: &str = "scooter.max-voltage-delta";
const S_AUX_ENTER: &str = "scooter.battery-aux-low-keep-active-enter-mv";
const S_AUX_EXIT: &str = "scooter.battery-aux-low-keep-active-exit-mv";
const S_DUAL_BATTERY: &str = "scooter.dual-battery";

pub struct Service {
    pub cfg: ServiceConfig,
    pub live: LiveSettings,
    pub readers: Vec<Reader>,
    now: u64,
    seen_vehicle_state: Option<String>,
    seen_seatbox: Option<bool>,
    seen_aux_mv: Option<u64>,
    seen_settings: BTreeMap<String, String>,
}

fn env_for<'a>(
    bus: &'a mut Client,
    dev: &'a mut dyn NfcDevice,
    cfg: &'a ServiceConfig,
    live: &'a LiveSettings,
) -> Env<'a> {
    Env {
        bus,
        dev,
        cfg,
        live,
    }
}

/// `vehicle.seatbox:lock` as a bool: accepts `"closed"`/`"open"` text or a
/// typed bool.
fn seatbox_closed(h: &scootie_bus::broker::Hash) -> Option<bool> {
    field_bool(h, "seatbox:lock").or_else(|| field_text(h, "seatbox:lock").map(|s| s == "closed"))
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        Service {
            cfg,
            live: LiveSettings::default(),
            readers: Vec::new(),
            now: 0,
            seen_vehicle_state: None,
            seen_seatbox: None,
            seen_aux_mv: None,
            seen_settings: BTreeMap::new(),
        }
    }

    pub fn with_readers(cfg: ServiceConfig, readers: Vec<Reader>) -> Service {
        let mut s = Service::new(cfg);
        s.readers = readers;
        s.share_admission(Admission::new());
        s
    }

    pub fn share_admission(&mut self, admission: SharedAdmission) {
        for reader in &mut self.readers {
            reader.share_admission(admission.clone());
        }
    }

    pub fn reader(&self, i: usize) -> &Reader {
        &self.readers[i]
    }

    /// Startup precondition: at least one configured reader must have the
    /// active role, or no slot can ever report a pack.
    pub fn validate(&self) -> Result<(), String> {
        if self.readers.iter().any(|r| r.role == Role::Active) {
            Ok(())
        } else {
            Err("failed to create any active role readers - service cannot function".into())
        }
    }

    /// `service.Start()`: load settings, apply the dual-battery role, latch the
    /// aux override, then start every reader.
    pub fn start(&mut self, bus: &mut Client, dev: &mut dyn NfcDevice) {
        log::info!("starting {} reader(s)", self.readers.len());
        // Never allow a broker reconnect replay to re-assert `power-confirmed-off=true`
        // from a stale pre-disconnect cache; the interlock must be freshly proven.
        bus.set_reconnect_override(StateKey::Battery0, "power-confirmed-off", Val::Bool(false));
        bus.set_reconnect_override(StateKey::Battery1, "power-confirmed-off", Val::Bool(false));
        // A `power:inhibits` member has no TTL, so a crash between take and
        // release leaves a stale per-reader entry that would block suspend
        // forever. Clear only this worker's own stale entries on start so one
        // reader never releases another worker's live inhibitor.
        for reader in &self.readers {
            let _ = bus.set_remove(SET_POWER_INHIBITS, &inhibitor_member(reader.index));
        }

        self.load_settings(bus);
        self.load_dual_battery(bus);
        let aux = bus.state_get(StateKey::AuxBattery).unwrap_or_default();
        self.recompute_aux(&aux, false);

        let Service {
            readers,
            cfg,
            live,
            now,
            ..
        } = self;
        for r in readers.iter_mut() {
            let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
            r.advance_to(*now, &mut env);
            r.start(&mut env);
        }
    }

    /// Republish each reader's `power-confirmed-off` when its bus session was
    /// replaced. Returns without IPC when nothing is stale.
    pub fn refresh_power_state(&mut self, bus: &mut Client, dev: &mut dyn NfcDevice) {
        let Service {
            readers, cfg, live, ..
        } = self;
        for r in readers.iter_mut() {
            let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
            r.refresh_power_state(&mut env);
        }
    }

    /// Whether any reader's interlock publication predates the live bus
    /// session, so the scheduler must come back quickly.
    pub fn needs_refresh(&self, bus: &Client) -> bool {
        self.readers.iter().any(|r| r.needs_refresh(bus))
    }

    /// Graceful shutdown handed to the SIGTERM/SIGINT path: stop every reader
    /// (timers, inhibitor, HAL deinit). Bus state is deliberately left at its
    /// last published values.
    pub fn stop(&mut self, bus: &mut Client, dev: &mut dyn NfcDevice) {
        log::info!("battery service stopping");
        let Service {
            readers, cfg, live, ..
        } = self;
        for r in readers.iter_mut() {
            let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
            r.stop(&mut env);
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.readers.iter().filter_map(|r| r.next_deadline()).min()
    }

    pub fn advance_to(&mut self, target: u64, bus: &mut Client, dev: &mut dyn NfcDevice) {
        let Service {
            readers,
            cfg,
            live,
            now,
            ..
        } = self;
        // Virtual scenarios must interleave the independent readers in global
        // deadline order too. Advancing slot zero all the way to the target
        // before slot one manufactures acquisition skew and stale peer data.
        while let Some(next) = readers
            .iter()
            .filter_map(Reader::next_deadline)
            .min()
            .filter(|d| *d <= target)
        {
            for reader in readers.iter_mut() {
                let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
                reader.advance_to(next, &mut env);
            }
            *now = next;
        }
        for reader in readers.iter_mut() {
            let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
            reader.advance_to(target, &mut env);
        }
        *now = target;
    }

    /// Read the watched hashes and apply them. The virtual scenarios drive
    /// inputs synchronously through this; production applies a
    /// [`crate::mirror::BusMirror`] snapshot instead, so a quiet bus costs no
    /// IPC at all.
    pub fn pump(&mut self, bus: &mut Client, dev: &mut dyn NfcDevice) {
        let inputs = Inputs {
            vehicle: bus.state_get(StateKey::Vehicle).unwrap_or_default(),
            aux: bus.state_get(StateKey::AuxBattery).unwrap_or_default(),
            settings: bus.state_get(StateKey::Settings).unwrap_or_default(),
        };
        self.apply_inputs(&inputs, bus, dev);
    }

    /// Diff the watched keys and dispatch change events to the readers.
    pub fn apply_inputs(&mut self, inputs: &Inputs, bus: &mut Client, dev: &mut dyn NfcDevice) {
        // vehicle.state / vehicle.seatbox:lock
        let vehicle = &inputs.vehicle;
        let state_txt = field_text(vehicle, "state");
        let seatbox = seatbox_closed(vehicle);
        // Missing/unreachable state is unknown for NEW pack admission, while an
        // established supply continues to receive heartbeats.
        for reader in &mut self.readers {
            reader.refresh_vehicle_evidence(state_txt.as_deref().map(VehicleState::from_wire));
        }

        // A removed `vehicle.state` key is not a state change.
        if state_txt.is_some() && state_txt != self.seen_vehicle_state {
            let new_state = VehicleState::from_wire(state_txt.as_deref().unwrap_or(""));
            log::info!(
                "vehicle state {} -> {:?}",
                self.seen_vehicle_state.as_deref().unwrap_or("<unset>"),
                new_state
            );
            self.seen_vehicle_state = state_txt;
            let Service {
                readers, cfg, live, ..
            } = self;
            for r in readers.iter_mut() {
                let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
                r.handle_vehicle_state_change(new_state, &mut env);
            }
        }
        if seatbox != self.seen_seatbox {
            if let Some(closed) = seatbox {
                log::info!("seatbox {}", if closed { "closed" } else { "open" });
                self.seen_seatbox = Some(closed);
                let Service {
                    readers, cfg, live, ..
                } = self;
                for r in readers.iter_mut() {
                    let mut env = env_for(&mut *bus, &mut *dev, cfg, live);
                    r.handle_seatbox_lock_change(closed, &mut env);
                }
            }
        }

        // aux-battery.voltage
        let aux = &inputs.aux;
        let aux_mv = field_u64(aux, "voltage");
        if aux_mv.is_some() && aux_mv != self.seen_aux_mv {
            log::debug!("aux voltage -> {:?} mV", aux_mv);
            self.seen_aux_mv = aux_mv;
            self.recompute_aux(aux, true);
        }

        // settings
        let settings = &inputs.settings;
        let watched = [
            S_KEEP_ACTIVE,
            S_MAX_DELTA,
            S_AUX_ENTER,
            S_AUX_EXIT,
            S_DUAL_BATTERY,
        ];
        let mut changed: Vec<&str> = Vec::new();
        for k in watched {
            let v = field_text(settings, k);
            if v != self.seen_settings.get(k).cloned() {
                match v {
                    Some(val) => {
                        self.seen_settings.insert(k.to_string(), val);
                    }
                    None => {
                        self.seen_settings.remove(k);
                    }
                }
                changed.push(k);
            }
        }
        if changed.is_empty() {
            return;
        }

        let mut restart_readers = false;
        for k in &changed {
            match *k {
                S_KEEP_ACTIVE => {
                    if let Some(v) = field_bool(settings, k) {
                        self.live.keep_active_on_seatbox_open = v;
                        restart_readers = true;
                    }
                }
                S_MAX_DELTA => {
                    if let Some(v) = field_u64(settings, k) {
                        self.live.max_voltage_delta_mv = v;
                    }
                }
                S_AUX_ENTER => {
                    if let Some(v) = field_u64(settings, k) {
                        self.live.aux_enter_mv = v;
                        self.recompute_aux(aux, true);
                    }
                }
                S_AUX_EXIT => {
                    if let Some(v) = field_u64(settings, k) {
                        self.live.aux_exit_mv = v;
                        self.recompute_aux(aux, true);
                    }
                }
                S_DUAL_BATTERY => {
                    if let Some(v) = field_bool(settings, k) {
                        self.live.dual_battery = v;
                        // An absent/invalid setting is a no-op so slot-1 role
                        // is not updated from a stale value.
                        self.handle_dual_battery_change(vehicle);
                    }
                }
                _ => {}
            }
        }
        if restart_readers {
            self.restart_active_readers();
        }
    }

    fn load_settings(&mut self, bus: &mut Client) {
        let settings = bus.state_get(StateKey::Settings).unwrap_or_default();
        if let Some(v) = field_bool(&settings, S_KEEP_ACTIVE) {
            self.live.keep_active_on_seatbox_open = v;
        }
        if let Some(v) = field_u64(&settings, S_MAX_DELTA) {
            self.live.max_voltage_delta_mv = v;
        }
        if let Some(v) = field_u64(&settings, S_AUX_ENTER) {
            self.live.aux_enter_mv = v;
        }
        if let Some(v) = field_u64(&settings, S_AUX_EXIT) {
            self.live.aux_exit_mv = v;
        }
        if let Some(v) = field_bool(&settings, S_DUAL_BATTERY) {
            self.live.dual_battery = v;
        }
        for k in [
            S_KEEP_ACTIVE,
            S_MAX_DELTA,
            S_AUX_ENTER,
            S_AUX_EXIT,
            S_DUAL_BATTERY,
        ] {
            if let Some(v) = field_text(&settings, k) {
                self.seen_settings.insert(k.to_string(), v);
            }
        }
    }

    fn restart_active_readers(&mut self) {
        for r in self.readers.iter_mut() {
            if r.role == Role::Active {
                r.trigger_restart();
            }
        }
    }

    /// Schmitt trigger over the aux voltage for the low-aux keep-active latch.
    fn recompute_aux(&mut self, aux: &scootie_bus::broker::Hash, allow_restart: bool) {
        let Some(mv) = field_u64(aux, "voltage") else {
            return;
        };
        let enter = self.live.aux_enter_mv;
        let exit = self.live.aux_exit_mv;
        let was = self.live.aux_low_keep_active;
        let have_history = std::mem::replace(&mut self.live.aux_low_evaluated, true);
        let engaged = aux_low_latch(was, have_history, mv, enter, exit);
        if engaged == was && have_history {
            return;
        }
        self.live.aux_low_keep_active = engaged;
        if engaged != was && allow_restart {
            self.restart_active_readers();
        }
    }

    fn load_dual_battery(&mut self, bus: &mut Client) {
        let settings = bus.state_get(StateKey::Settings).unwrap_or_default();
        let Some(dual) = field_bool(&settings, S_DUAL_BATTERY) else {
            return;
        };
        for reader in &mut self.readers {
            reader.coordinate_dual(dual);
        }
        if let Some(reader) = self.readers.iter_mut().find(|r| r.index == 1) {
            reader.set_role(if dual { Role::Active } else { Role::Inactive });
        }
    }

    fn handle_dual_battery_change(&mut self, vehicle: &scootie_bus::broker::Hash) {
        for reader in &mut self.readers {
            reader.coordinate_dual(self.live.dual_battery);
        }
        let Some(reader) = self.readers.iter_mut().find(|r| r.index == 1) else {
            return;
        };
        let role = if self.live.dual_battery {
            Role::Active
        } else {
            Role::Inactive
        };
        if reader.role == role {
            return;
        }
        // Role preference never bypasses admission; cached dashboard voltages
        // cannot be used to admit or evict a supply.
        reader.set_role(role);
        reader.enabled = role == Role::Active
            && (self.live.effective_keep_active() || seatbox_closed(vehicle) == Some(true));
        reader.trigger_restart();
    }
}
