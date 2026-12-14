//! Bus input pumping, settings application, command queue draining, and
//! time-sync / scheduled-hibernation dispatch.

use scootie_bus::broker::Hash;
use scootie_bus::field_text;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::clock;
use crate::device::PmDevice;
use crate::fsm::*;
use crate::inhibitor;

use super::{Service, PREP_REJECTED_REASON};

/// Minimum interval between `chronyc tracking` NTP polls.
const NTP_POLL_INTERVAL_MS: u64 = 30_000;

pub(super) const SETTINGS_KEYS: &[&str] = &[
    S_HIBERNATION_TIMER,
    S_DEFAULT_STATE,
    S_SUSPEND_WHEN_ONLINE,
    S_LAST_DITCH_ENABLED,
    S_WAKE_TIMER_MAX_SECONDS,
    S_WAKE_TIMER_ACK_TIMEOUT,
    S_SCHEDULED_ENABLED,
    S_SCHEDULED_CRON,
    S_SCHEDULED_DURATION,
];

pub(super) fn get_field(bus: &mut dyn Bus, key: StateKey, f: &str) -> Option<String> {
    bus.state_get(key)
        .ok()
        .and_then(|h| h.get(f).map(|v| v.to_string()))
}

pub(super) fn get_field_fresh(bus: &mut dyn Bus, key: StateKey, f: &str) -> Option<String> {
    bus.state_get_fresh(key)
        .ok()
        .and_then(|h| h.get(f).map(|v| v.to_string()))
}

pub(super) fn parse_bool(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

pub(super) fn parse_charge(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(n) => n.clamp(0, 100),
        Err(_) => -1,
    }
}

pub(super) fn parse_nonneg(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(n) if n >= 0 => n,
        _ => -1,
    }
}

/// Parse a duration string into milliseconds. Accepts compound/fractional
/// units (`ns`, `us`, `ms`, `s`, `m`, `h`, e.g. `8h30m`, `1.5h`) or a bare
/// integer in seconds.
fn parse_duration_ms(v: &str) -> Option<i64> {
    let s = v.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(secs) = s.parse::<i64>() {
        return (secs >= 0).then(|| secs.checked_mul(1_000)).flatten();
    }
    let b = s.as_bytes();
    let mut i = 0;
    if b[0] == b'-' {
        return None;
    }
    if b[0] == b'+' {
        i = 1;
    }
    let mut total_ms = 0.0_f64;
    let mut any = false;
    while i < b.len() {
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i < b.len() && b[i] == b'.' {
            i += 1;
            let frac = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == frac {
                return None;
            }
        }
        if i == start {
            return None;
        }
        let num: f64 = s[start..i].parse().ok()?;
        let unit_start = i;
        while i < b.len() && b[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult_ms = match &s[unit_start..i] {
            "ns" => 1e-6,
            "us" => 1e-3,
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => return None,
        };
        total_ms += num * mult_ms;
        any = true;
    }
    if !any || !total_ms.is_finite() || total_ms < 0.0 || total_ms > i64::MAX as f64 {
        return None;
    }
    Some(total_ms.round() as i64)
}

fn is_valid_default_state(s: &str) -> bool {
    matches!(
        s,
        "run" | "suspend" | "hibernate" | "hibernate-manual" | "hibernate-timer" | "reboot"
    )
}

impl Service {
    /// Dispatch a **scheduled** hibernation. The persistent
    /// `/data/pm-scheduled-hibernate` marker is written *before* the power
    /// event, so a boot after the poweroff suppresses the first scheduled-fire
    /// window. A write failure is logged and the fire proceeds. Explicit
    /// `hibernate-for` never comes here.
    pub(super) fn dispatch_scheduled_hibernate(&mut self, secs: u32, dev: &mut dyn PmDevice) {
        if let Err(e) = dev.write_marker(SCHEDULED_MARKER) {
            self.log_warn(format!("scheduled-hibernate marker: {e}"));
        }
        self.enqueue(Event::power(
            EV_POWER_HIBERNATE_FOR,
            T_HIBERNATE_FOR,
            false,
            secs,
        ));
    }

    /// Resolve the plausibility floor: the configured override wins, else the
    /// newest of `/etc/build-timestamp` and `/data/scootie/hwclock` under `clock_root`.
    pub(super) fn load_clock_floor(&mut self) {
        self.clock_sync.floor = self
            .cfg
            .clock_floor_ms
            .or_else(|| clock::load_floor(&self.cfg.clock_root));
    }

    pub fn pump(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        self.flush_modem_command(bus);
        let mirror_gen = bus.mirror_generation();
        if mirror_gen != 0 && self.last_mirror_gen == Some(mirror_gen) {
            // Mirrored state, sets, and queues have not changed since the last
            // pass; skip redundant hash clones while still checking external
            // NTP time-sync evidence when unsynced.
            if !self.clock_sync.time_synced {
                if let Some(secs) = self.accept_time_sync_from(None) {
                    self.dispatch_scheduled_hibernate(secs, dev);
                }
            }
            return;
        }

        // Fetch each watched StateKey at most once per pump pass.
        let vehicle_hash = bus.state_get(StateKey::Vehicle).ok();
        let vehicle_state = vehicle_hash.as_ref().and_then(|h| field_text(h, F_STATE));

        // Settings are read first, so a target change is in effect before any
        // telemetry event it should gate.
        if let Ok(h) = bus.state_get(StateKey::Settings) {
            let mut changed: Vec<(String, String)> = Vec::new();
            for k in SETTINGS_KEYS {
                if let Some(v) = field_text(&h, k) {
                    if self.changed(&format!("settings:{k}"), &v) {
                        changed.push((k.to_string(), v));
                    }
                }
            }
            for (k, v) in changed {
                self.apply_setting(&k, &v, vehicle_state.as_deref(), true);
            }
        }
        if let Some(v) = vehicle_state {
            if self.changed("vehicle:state", &v) {
                self.on_vehicle_input(&v, dev);
            }
        }
        if let Ok(h) = bus.state_get(StateKey::Battery0) {
            self.pump_battery(0, &h);
        }
        if let Ok(h) = bus.state_get(StateKey::Battery1) {
            self.pump_battery(1, &h);
        }
        if let Ok(h) = bus.state_get(StateKey::CbBattery) {
            if let Some(v) = field_text(&h, F_PRESENT) {
                if self.changed("cb:present", &v) {
                    self.battery_guard.cb_present = parse_bool(&v);
                    self.send_last_ditch_check();
                }
            }
            if let Some(v) = field_text(&h, F_CHARGE) {
                if self.changed("cb:charge", &v) {
                    self.battery_guard.cb_charge = parse_charge(&v);
                    self.send_last_ditch_check();
                }
            }
        }
        if let Ok(h) = bus.state_get(StateKey::AuxBattery) {
            if let Some(v) = field_text(&h, F_VOLTAGE) {
                if self.changed("aux:voltage", &v) {
                    self.set_aux(parse_nonneg(&v));
                    self.send_last_ditch_check();
                }
            }
        }
        // Time-sync evidence: accept a confirmed GPS clock set (`gps.synced-at`
        // or `gps.active`), a trusted `clock` bus publication (`source` in
        // `gps`/`ble`/`nrf-rtc`/`ntp` with non-empty `synced-at`), or NTP
        // (`chronyc tracking`). A bare GPS fix without a confirmed clock set
        // sets none of these.
        let gps_synced = bus.state_get(StateKey::Gps).ok().is_some_and(|h| {
            field_text(&h, F_SYNCED_AT).is_some_and(|v| !v.trim().is_empty())
                || field_text(&h, F_ACTIVE).is_some_and(|v| parse_bool(&v))
        });
        let clock_bus: Option<(&'static str, String)> =
            bus.state_get(StateKey::Clock).ok().and_then(|h| {
                let synced_at = field_text(&h, F_SYNCED_AT)?;
                let trimmed = synced_at.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let src = match field_text(&h, F_SOURCE).as_deref().map(str::trim) {
                    Some("gps") => "gps",
                    Some("ble") => "ble",
                    Some("nrf-rtc") => "nrf-rtc",
                    Some("ntp") => "ntp",
                    _ => return None,
                };
                Some((src, trimmed.to_string()))
            });
        let bus_clock_source: Option<&'static str> = if gps_synced {
            Some("gps")
        } else {
            clock_bus.as_ref().map(|(src, _)| *src)
        };
        if let Some(secs) = self.accept_time_sync_from(bus_clock_source) {
            self.dispatch_scheduled_hibernate(secs, dev);
        }
        if let Some((src, synced_at)) = clock_bus {
            if self.clock_sync.time_synced
                && self.clock_sync.last_synced_at != synced_at
                && clock::clock_plausible(self.wall_ms, self.clock_sync.floor)
            {
                let first_record = self.clock_sync.last_synced_at.is_empty();
                self.clock_sync.last_synced_at = synced_at;
                if !first_record {
                    if let Some(boot_ms) = self.clock_sync.sources.boot_elapsed_ms() {
                        self.clock_sync.guard.mark(self.wall_ms, boot_ms);
                        self.sched
                            .set_clock_valid(self.clock_sync.guard.valid(self.wall_ms, boot_ms));
                        self.log_info(format!("clock:reanchored-{src}"));
                    }
                }
            }
        }
        if let Ok(h) = bus.state_get(StateKey::PowerManager) {
            if let Some(v) = field_text(&h, F_WAKE_TIMER_ACK_SECONDS) {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    self.wake_timer.ack_seconds = None;
                } else if let Ok(n) = trimmed.parse::<u32>() {
                    if n > 0 {
                        self.wake_timer.ack_seconds = Some(n);
                    }
                }
            }
            if let Some(v) = field_text(&h, F_WAKE_TIMER_ARMED) {
                self.wake_timer.ack_armed_flag = parse_bool(&v);
            }
            // Read the nRF quiesce ack as live state rather than a delta:
            // `begin_issue` / `start_hibernate_quiesce` clears the field before
            // announcing, so every round is a fresh transition and a repeat ack is
            // visible without the `changed` tracker.
            if self.quiesce.awaiting && !self.quiesce.expected.is_empty() {
                if let Some(v) = field_text(&h, F_POWER_STATE_SENT) {
                    if v.trim() == self.quiesce.expected {
                        self.quiesce.acked = true;
                    }
                }
            }
        }
        if let Ok(h) = bus.state_get(StateKey::RemoteAccess) {
            let was_connected = self.remote_connected();
            self.remote_access.providers =
                h.iter().map(|(k, v)| (k.clone(), v.to_string())).collect();
            let now_connected = self.remote_connected();
            if was_connected && !now_connected && !self.remote_access.suspend_when_online {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }

        // An unavailable snapshot is itself a blocking inhibitor. Never turn
        // broker loss into permission to cut power or suspend an active pack.
        let had_modem = self.inhibitors.iter().any(|i| i.who == INHIBIT_MODEM);
        let inhibitors_result = bus.set_all(SET_POWER_INHIBITS);
        let inhibitors_ok = inhibitors_result.is_ok();
        let members =
            inhibitors_result.unwrap_or_else(|_| vec!["scootie-pm:inhibitor-state-unknown".into()]);
        let mut sorted = members.clone();
        sorted.sort();
        sorted.dedup();
        if sorted != self.inhibitor_members {
            self.inhibitor_members = sorted;
            self.inhibitors = inhibitor::decode(&members);
            self.publish_inhibitors(bus);
            let has_modem = self.inhibitors.iter().any(|i| i.who == INHIBIT_MODEM);
            if has_modem && !had_modem && self.transition.modem_disabled {
                // scootie-modem restarted and re-acquired its inhibitor while
                // PM still wants it disabled: re-send `disable`.
                self.resend_disable_modem(bus);
            }
            self.enqueue(Event::new(EV_INHIBITORS_CHANGED));
        }

        self.drain_commands(bus);
        if mirror_gen != 0 && inhibitors_ok {
            self.last_mirror_gen = Some(mirror_gen);
        }
    }

    /// Evaluate time-sync evidence: on the first acceptance anchor the guard,
    /// publish its validity to the scheduler, then open the time-sync latch
    /// and return any catch-up wake seconds.
    ///
    /// The order is load-bearing: a catch-up is never dispatched from an
    /// unmarked guard, because `set_time_synced` re-evaluates the missed
    /// occurrence only after `set_clock_valid` has seen the anchor.
    #[cfg(test)]
    pub(super) fn accept_time_sync(&mut self, gps: bool) -> Option<u32> {
        self.accept_time_sync_from(gps.then_some("gps"))
    }

    fn accept_time_sync_from(&mut self, bus_source: Option<&'static str>) -> Option<u32> {
        if self.clock_sync.time_synced {
            return None;
        }
        let bus_synced = bus_source.is_some();
        let ntp = if bus_synced {
            false
        } else {
            self.ntp_evidence(self.now_ms)
        };
        if !clock::time_sync_evidence(self.wall_ms, self.clock_sync.floor, bus_synced, ntp) {
            return None;
        }
        let boot = self.clock_sync.sources.boot_elapsed_ms();
        if let Some(boot_ms) = boot {
            self.clock_sync.guard.mark(self.wall_ms, boot_ms);
        }
        let valid = boot
            .map(|boot_ms| self.clock_sync.guard.valid(self.wall_ms, boot_ms))
            .unwrap_or(false);
        self.sched.set_clock_valid(valid);
        self.clock_sync.time_synced = true;
        self.log_info(match bus_source {
            Some("gps") => "clock:validated-gps",
            Some("ble") => "clock:validated-ble",
            Some("nrf-rtc") => "clock:validated-nrf-rtc",
            Some("ntp") | None => "clock:validated-ntp",
            Some(_) => "clock:validated-gps",
        });
        if !valid {
            self.log_warn("clock guard not anchored; scheduled hibernation suppressed");
        }
        self.sched.set_time_synced(true, self.wall_ms, self.now_ms)
    }

    /// The NTP half of the evidence, cached across watcher passes: `chronyc`
    /// must not be executed every pump. A new result is taken only when the
    /// previous probe is older than the poll interval.
    pub(super) fn ntp_evidence(&mut self, now: u64) -> bool {
        if self.clock_sync.sources.is_async_chrony() {
            if let Some(res) = self.clock_sync.sources.take_chrony_result() {
                self.clock_sync.ntp_ok = res.map(|out| clock::ntp_synced(&out)).unwrap_or(false);
            }
            if !self.clock_sync.ntp_ok {
                let due = self
                    .clock_sync
                    .ntp_probed_at
                    .is_none_or(|at| now >= at.saturating_add(NTP_POLL_INTERVAL_MS));
                if due {
                    self.clock_sync.ntp_probed_at = Some(now);
                    self.clock_sync.sources.trigger_chrony();
                }
            }
            return self.clock_sync.ntp_ok;
        }
        if let Some(at) = self.clock_sync.ntp_probed_at {
            if now < at.saturating_add(NTP_POLL_INTERVAL_MS) {
                return self.clock_sync.ntp_ok;
            }
        }
        self.clock_sync.ntp_probed_at = Some(now);
        self.clock_sync.ntp_ok = self
            .clock_sync
            .sources
            .chrony_tracking()
            .map(|out| clock::ntp_synced(&out))
            .unwrap_or(false);
        self.clock_sync.ntp_ok
    }

    fn pump_battery(&mut self, slot: u8, hash: &Hash) {
        let prefix = if slot == 0 { "battery0" } else { "battery1" };
        let mut emitted_inactive = false;
        if let Some(v) = field_text(hash, F_STATE) {
            if self.changed(&format!("{prefix}:state"), &v) {
                if slot == 0 {
                    self.transition.battery0 = v.clone();
                } else {
                    self.transition.battery1 = v.clone();
                }
                let id = if v == "active" {
                    EV_BATTERY_BECAME_ACTIVE
                } else {
                    emitted_inactive = true;
                    EV_BATTERY_BECAME_INACTIVE
                };
                self.enqueue(Event::with(
                    id,
                    Payload::Battery {
                        slot: slot.to_string(),
                        state: v,
                    },
                ));
            }
        }
        if let Some(v) = field_text(hash, F_PRESENT) {
            if self.changed(&format!("{prefix}:present"), &v) {
                let b = parse_bool(&v);
                if slot == 0 {
                    self.battery_guard.b0_present = b;
                } else {
                    self.battery_guard.b1_present = b;
                }
                self.send_last_ditch_check();
                let slot_state = if slot == 0 {
                    &self.transition.battery0
                } else {
                    &self.transition.battery1
                };
                if !b && !emitted_inactive && slot_state != "active" {
                    emitted_inactive = true;
                    self.enqueue(Event::new(EV_BATTERY_BECAME_INACTIVE));
                }
            }
        }
        if let Some(v) = field_text(hash, F_POWER_CONFIRMED_OFF) {
            if self.changed(&format!("{prefix}:power-confirmed-off"), &v) {
                let slot_state = if slot == 0 {
                    &self.transition.battery0
                } else {
                    &self.transition.battery1
                };
                if v == "true" && !emitted_inactive && slot_state != "active" {
                    self.enqueue(Event::new(EV_BATTERY_BECAME_INACTIVE));
                }
            }
        }
        if let Some(v) = field_text(hash, F_CHARGE) {
            if self.changed(&format!("{prefix}:charge"), &v) {
                let c = parse_charge(&v);
                if slot == 0 {
                    self.battery_guard.b0_charge = c;
                } else {
                    self.battery_guard.b1_charge = c;
                }
                self.send_last_ditch_check();
            }
        }
    }

    fn changed(&mut self, key: &str, val: &str) -> bool {
        match self.seen.get(key) {
            Some(prev) if prev == val => false,
            _ => {
                self.seen.insert(key.to_string(), val.to_string());
                true
            }
        }
    }

    pub(super) fn on_vehicle_input(&mut self, state: &str, dev: &mut dyn PmDevice) {
        // `vehicle_standby` mirrors the live state for the last-ditch
        // pre-filter, while `self.transition.vehicle` is only advanced by the
        // FSM action — so the action still sees the previous state when it
        // manages the idle timer (and the guards read the payload, not the
        // cache).
        self.transition.vehicle_standby = state == VEHICLE_STANDBY;
        self.enqueue(Event::vehicle(state));
        if let Some(secs) = self.sched.on_vehicle_state(state, self.wall_ms) {
            self.dispatch_scheduled_hibernate(secs, dev);
        }
        self.send_last_ditch_check();
    }

    pub(super) fn apply_setting(
        &mut self,
        key: &str,
        value: &str,
        vehicle_state: Option<&str>,
        runtime: bool,
    ) {
        match key {
            S_HIBERNATION_TIMER => {
                if let Ok(secs) = value.trim().parse::<i64>() {
                    self.timer.set_value(secs, self.now_ms);
                }
            }
            S_DEFAULT_STATE => {
                if is_valid_default_state(value) && self.cfg.default_state != value {
                    self.cfg.default_state = value.to_string();
                    if runtime {
                        if value == T_RUN {
                            self.enqueue(Event::power(EV_POWER_RUN, T_RUN, false, 0));
                        } else {
                            self.enqueue(Event::power(EV_DEFAULT_STATE_CHANGED, value, false, 0));
                            let v = vehicle_state.unwrap_or_default();
                            self.enqueue(Event::vehicle(v));
                        }
                    }
                }
            }
            S_SUSPEND_WHEN_ONLINE => {
                let was = self.remote_access.suspend_when_online;
                self.remote_access.suspend_when_online = parse_bool(value);
                if runtime
                    && !was
                    && self.remote_access.suspend_when_online
                    && self.state == S_RUNNING
                {
                    self.enqueue(Event::new(EV_REEVALUATE));
                }
            }
            S_LAST_DITCH_ENABLED => {
                let enabled = value != "false";
                let changed = self.battery_guard.last_ditch_enabled != enabled;
                self.battery_guard.last_ditch_enabled = enabled;
                if runtime && changed {
                    if enabled {
                        self.send_last_ditch_check();
                    } else {
                        self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
                    }
                }
            }
            S_WAKE_TIMER_MAX_SECONDS => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    if v >= 60 {
                        self.wake_timer.max_override = v;
                        self.sched.set_max_seconds(v);
                    }
                }
            }
            S_WAKE_TIMER_ACK_TIMEOUT => {
                if let Some(ms) = parse_duration_ms(value) {
                    if ms >= 1000 {
                        self.wake_timer.ack_timeout_override_ms = ms as u64;
                    }
                }
            }
            S_SCHEDULED_ENABLED => {
                self.sched.set_enabled(value == "true", self.wall_ms);
                if runtime {
                    self.log_info(format!(
                        "scheduled-hibernate enabled={} next_fire_wall_ms={:?}",
                        value == "true",
                        self.sched.next_fire_wall_ms()
                    ));
                }
            }
            S_SCHEDULED_CRON => {
                if let Err(why) = self.sched.try_set_cron(value, self.wall_ms) {
                    self.log_warn(format!(
                        "scheduled-hibernate cron rejected ({value:?}): {why}"
                    ));
                } else if runtime {
                    self.log_info(format!(
                        "scheduled-hibernate cron={value:?} next_fire_wall_ms={:?}",
                        self.sched.next_fire_wall_ms()
                    ));
                }
            }
            S_SCHEDULED_DURATION => {
                if value.is_empty() {
                    self.sched.set_duration_ms(0);
                } else if let Some(ms) = parse_duration_ms(value) {
                    if ms == 0 || ms >= 1000 {
                        self.sched.set_duration_ms(ms);
                    } else {
                        self.log_warn(format!(
                            "scheduled-hibernate duration too short ({value:?})"
                        ));
                    }
                } else {
                    self.log_warn(format!("scheduled-hibernate duration rejected ({value:?})"));
                }
            }
            _ => {}
        }
    }

    fn drain_commands(&mut self, bus: &mut dyn Bus) {
        let dirty = bus.take_dirty_queues();
        if dirty.as_ref().is_none_or(|q| q.contains(Q_POWER)) {
            while let Ok(Some(payload)) = bus.queue_try_receive(Q_POWER) {
                let cmd = String::from_utf8_lossy(&payload).trim().to_string();
                self.on_power_command(&cmd);
            }
        }
        if dirty.as_ref().is_none_or(|q| q.contains(Q_GOVERNOR)) {
            while let Ok(Some(payload)) = bus.queue_try_receive(Q_GOVERNOR) {
                let gov = String::from_utf8_lossy(&payload).trim().to_string();
                if matches!(gov.as_str(), "ondemand" | "powersave" | "performance") {
                    self.transition.pending_governor = Some(gov);
                }
            }
        }
    }

    fn on_power_command(&mut self, command: &str) {
        let kind = match command.split(':').next().unwrap_or("") {
            "run" => "run",
            "suspend" => "suspend",
            "hibernate" => "hibernate",
            "hibernate-manual" => "hibernate-manual",
            "hibernate-auto" => "hibernate-auto",
            "hibernate-timer" => "hibernate-timer",
            "hibernate-for" => "hibernate-for",
            "hibernate-cancel" => "hibernate-cancel",
            "reboot" => "reboot",
            "hibernate-preparation-failed" => "hibernate-preparation-failed",
            _ => "unknown",
        };
        if kind == "unknown" {
            log::warn!("unknown power command ignored");
        } else {
            log::info!("power command={kind}");
        }
        // The vehicle service reports a rejected preparation as
        // `hibernate-preparation-failed:<id>`. Checked before `hibernate-for:`;
        // an empty id or a missing colon is ignored.
        if let Some(raw) = command.strip_prefix("hibernate-preparation-failed:") {
            let id = raw.trim();
            if id.is_empty() {
                return;
            }
            self.enqueue(Event::with(
                EV_HIBERNATE_PREPARATION_FAILED,
                Payload::HibernatePrep {
                    request_id: id.to_string(),
                    error: PREP_REJECTED_REASON.to_string(),
                },
            ));
            return;
        }
        if let Some(raw) = command.strip_prefix("hibernate-for:") {
            let Ok(secs) = raw.trim().parse::<u32>() else {
                return;
            };
            if secs == 0 {
                return;
            }
            let secs = secs.min(self.wake_timer_max_seconds());
            self.enqueue(Event::power(
                EV_EXPLICIT_HIBERNATE,
                T_HIBERNATE_FOR,
                true,
                secs,
            ));
            return;
        }
        if command == "hibernate-cancel" {
            self.transition.pending_disarm = true;
            self.enqueue(Event::power(EV_POWER_RUN, T_RUN, false, 0));
            return;
        }
        let (id, target, explicit) = match command {
            "run" => (EV_POWER_RUN, T_RUN, false),
            "suspend" => (EV_POWER_SUSPEND, T_SUSPEND, false),
            "hibernate" | "hibernate-manual" => (EV_EXPLICIT_HIBERNATE, T_HIBERNATE_MANUAL, true),
            "hibernate-auto" => (EV_POWER_HIBERNATE, T_HIBERNATE, false),
            "hibernate-timer" => (EV_POWER_HIBERNATE_TIMER, T_HIBERNATE_TIMER, false),
            "reboot" => (EV_POWER_REBOOT, T_REBOOT, false),
            _ => return,
        };
        self.enqueue(Event::power(id, target, explicit, 0));
    }
}
