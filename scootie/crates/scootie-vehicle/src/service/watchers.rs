//! Bus watchers, settings ingestion, keycard taps, and command queue dispatch.

use std::collections::BTreeSet;

use scootie_bus::broker::field_text;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

use crate::bus::{Bus, TripBus};
use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::Event;

use super::Service;

/// Clamp `scooter.lock-on-bluetooth-disconnect-seconds`: negatives become 0
/// (off), values in `1..min` become the floor, and 0 or `>= min` pass through.
fn clamp_lock_on_disconnect(seconds: i64) -> u32 {
    if seconds < 0 {
        return 0;
    }
    if seconds > 0 && seconds < i64::from(LOCK_ON_DISCONNECT_MIN_S) {
        return LOCK_ON_DISCONNECT_MIN_S;
    }
    seconds as u32
}

impl Service {
    pub(super) fn load_settings(&mut self, bus: &mut dyn Bus) {
        let Ok(s) = bus.state_get(StateKey::Settings) else {
            return;
        };
        let mut seen = Vec::new();
        if let Some(v) = field_text(&s, S_AUTO_STANDBY) {
            if let Ok(secs) = v.parse::<u32>() {
                self.settings.auto_standby_seconds = secs;
            }
            seen.push((S_AUTO_STANDBY, v));
        }
        if let Some(v) = field_text(&s, S_OPEN_SEATBOX_ON_UNLOCK) {
            self.settings.open_seatbox_on_unlock = v == "true";
            seen.push((S_OPEN_SEATBOX_ON_UNLOCK, v));
        }
        if let Some(v) = field_text(&s, S_ONBOARDING_COMPLETED) {
            self.settings.onboarding_completed = v == "true";
            seen.push((S_ONBOARDING_COMPLETED, v));
        }
        if let Some(v) = field_text(&s, S_USB0_POLICY) {
            self.settings.usb0_policy = v.clone();
            seen.push((S_USB0_POLICY, v));
        }
        if let Some(v) = field_text(&s, S_BRAKE_HIBERNATION) {
            self.apply_brake_hibernation(&v);
            seen.push((S_BRAKE_HIBERNATION, v));
        }
        if let Some(v) = field_text(&s, S_LOCK_ON_BLE_DISCONNECT) {
            self.settings.lock_on_ble_disconnect_seconds =
                v.parse::<i64>().map(clamp_lock_on_disconnect).unwrap_or(0);
            seen.push((S_LOCK_ON_BLE_DISCONNECT, v));
        }
        if let Some(v) = field_text(&s, S_HORN_ENABLE) {
            self.apply_horn_enable(&v);
            seen.push((S_HORN_ENABLE, v));
        }
        if let Some(v) = field_text(&s, S_HORN_SEATBOX_OPEN) {
            self.settings.horn_when_seatbox_open = v == "true";
            seen.push((S_HORN_SEATBOX_OPEN, v));
        }
        if let Some(v) = field_text(&s, S_HANDLEBAR_UNLOCKED) {
            self.settings.handlebar_unlocked_override = v == "true";
            seen.push((S_HANDLEBAR_UNLOCKED, v));
        }
        if let Some(v) = field_text(&s, S_DBC_BLINKER_LED) {
            self.settings.dbc_blinker_led = v == "enabled";
            seen.push((S_DBC_BLINKER_LED, v));
        }
        for (k, v) in seen {
            self.seen.insert(k.to_string(), v);
        }
    }

    /// Apply `scooter.enable-horn`: `true` / `false` / `in-drive`; anything
    /// else keeps the current mode (startup defaults to `true`).
    fn apply_horn_enable(&mut self, value: &str) {
        if matches!(value, "true" | "false" | "in-drive") {
            self.settings.horn_enable_mode = value.to_string();
        }
    }

    /// Apply `scooter.brake-hibernation`: the string enum `enabled` /
    /// `disabled`; an unknown value keeps the current decision (startup
    /// defaults to enabled).
    fn apply_brake_hibernation(&mut self, value: &str) {
        match value {
            "enabled" => self.settings.brake_hibernation_enabled = true,
            "disabled" => self.settings.brake_hibernation_enabled = false,
            _ => {}
        }
    }

    /// Handle `ble.status` changes: a **connected→disconnected** edge while
    /// parked arms a short standby countdown; a reconnect during that window
    /// cancels it.
    fn handle_ble_status(&mut self, status: &str, bus: &mut dyn Bus) {
        let prev = self.last_ble_status.replace(status.to_string());
        match status {
            "disconnected" => {
                if prev.as_deref() != Some("connected")
                    || self.settings.lock_on_ble_disconnect_seconds == 0
                    || self.keyless_countdown_active
                    || self.state != VehicleState::Parked
                {
                    return;
                }
                let secs = self.settings.lock_on_ble_disconnect_seconds;
                self.record_journal_fmt(|| {
                    format!("ble disconnected while parked; locking in {secs} s")
                });
                self.keyless_countdown_active = true;
                self.cancel_auto_standby(bus);
                self.arm_auto_standby(bus, u64::from(secs) * 1_000);
            }
            "connected" if self.keyless_countdown_active => {
                self.record_journal("ble reconnected during lock countdown; cancelling");
                self.clear_keyless_countdown(bus);
            }
            _ => {}
        }
    }

    /// Process watched bus state keys (served from [`crate::LiveBus`]'s
    /// in-memory `StateMirror` in production), advance/pump the folded trip
    /// counter, and drain pending command queues in a single pass.
    pub fn pump(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.observe_motion(bus);
        self.maintain_hardware(bus, dev);

        let dirty = bus.take_dirty_states();
        let dirty_queues = bus.take_dirty_queues();
        let should_check = |key: StateKey| dirty.as_ref().is_none_or(|keys| keys.contains(&key));

        if should_check(StateKey::Dashboard) {
            // `dashboard.ready`
            if let Ok(h) = bus.state_get(StateKey::Dashboard) {
                let ready = field_text(&h, "ready").map(|v| v == "true");
                if let Some(ready) = ready {
                    if self.seen.get("dashboard:ready") != Some(&ready.to_string()) {
                        self.seen
                            .insert("dashboard:ready".into(), ready.to_string());
                        self.dashboard_ready = ready;
                        self.dispatch(
                            if ready {
                                Event::DashboardReady
                            } else {
                                Event::DashboardNotReady
                            },
                            bus,
                            dev,
                        );
                    }
                }
                // `dashboard.menu-open`: brake taps navigate the menu, so the parked
                // on-cue is suppressed while it is open; closing replays it when a
                // lever is still held.
                if let Some(v) = field_text(&h, "menu-open") {
                    let open = v == "true";
                    if self.seen.get("dashboard:menu-open") != Some(&v) {
                        self.seen.insert("dashboard:menu-open".into(), v);
                        if self.menu_open != open {
                            self.menu_open = open;
                            if !open {
                                self.resync_brake_light(dev);
                            }
                        }
                    }
                }
            }
        }

        if should_check(StateKey::PowerManager) {
            // `power-manager.state` == "running": re-read every input after resume,
            // so edges the kernel masked during suspend surface.
            if let Ok(h) = bus.state_get(StateKey::PowerManager) {
                if let Some(v) = field_text(&h, "state") {
                    if self.seen.get("power-manager:state") != Some(&v) {
                        self.seen.insert("power-manager:state".into(), v.clone());
                        if v == "running" {
                            self.record_journal("power state -> running, resyncing inputs");
                            dev.resync_inputs();
                        }
                    }
                }
            }
        }

        if should_check(StateKey::Ble) {
            // `ble.status`: a connected→disconnected edge while parked arms the
            // lock-on-disconnect countdown.
            if let Ok(h) = bus.state_get(StateKey::Ble) {
                if let Some(v) = field_text(&h, "status") {
                    if self.seen.get("ble:status") != Some(&v) {
                        self.seen.insert("ble:status".into(), v.clone());
                        self.handle_ble_status(&v, bus);
                    }
                }
            }
        }

        if should_check(StateKey::Keycard) {
            // keycard tap. The producer publishes the constant
            // `authentication=passed`, so the authentication value alone cannot
            // distinguish a second tap inside the 10 s TTL: the additive monotonic
            // `tap` is the edge. An older producer without `tap` falls back to the
            // value-change rule on `authentication`.
            if let Ok(h) = bus.state_get(StateKey::Keycard) {
                let auth = field_text(&h, "authentication");
                match field_text(&h, "tap") {
                    Some(tap) => {
                        if let Some(v) = auth {
                            self.seen.insert("keycard:authentication".into(), v);
                        }
                        if self.seen.get("keycard:tap") != Some(&tap) {
                            self.seen.insert("keycard:tap".into(), tap);
                            self.keycard_tap(bus, dev);
                        }
                    }
                    None => {
                        if let Some(v) = auth {
                            if self.seen.get("keycard:authentication") != Some(&v) {
                                self.seen.insert("keycard:authentication".into(), v);
                                self.keycard_tap(bus, dev);
                            }
                        }
                    }
                }
            }
        }

        if should_check(StateKey::System) {
            // system keycard pairing counts feed the usb0 gate.
            self.refresh_keycard_counts(bus);
        }

        if should_check(StateKey::Settings) {
            // settings (the schema is a broker capability; only changed keys act).
            if let Ok(s) = bus.state_get(StateKey::Settings) {
                let watched = [
                    S_AUTO_STANDBY,
                    S_BRAKE_HIBERNATION,
                    S_OPEN_SEATBOX_ON_UNLOCK,
                    S_ONBOARDING_COMPLETED,
                    S_USB0_POLICY,
                    S_LOCK_ON_BLE_DISCONNECT,
                    S_HORN_ENABLE,
                    S_HORN_SEATBOX_OPEN,
                    S_HANDLEBAR_UNLOCKED,
                    S_DBC_BLINKER_LED,
                ];
                let mut changed: Vec<(&str, String)> = Vec::new();
                for k in watched {
                    if let Some(v) = field_text(&s, k) {
                        if self.seen.get(k) != Some(&v) {
                            self.seen.insert(k.to_string(), v.clone());
                            changed.push((k, v));
                        }
                    }
                }
                for (k, v) in changed {
                    self.record_journal_fmt(|| format!("settings:{k}={v}"));
                    match k {
                        S_AUTO_STANDBY => {
                            let old = self.settings.auto_standby_seconds;
                            if let Ok(secs) = v.parse::<u32>() {
                                self.settings.auto_standby_seconds = secs;
                                // Parked only, and only when the value actually
                                // changed.
                                if self.state == VehicleState::Parked {
                                    if secs == 0 {
                                        self.cancel_auto_standby(bus);
                                    } else if old != secs {
                                        self.arm_auto_standby(bus, u64::from(secs) * 1_000);
                                    }
                                }
                            }
                        }
                        S_OPEN_SEATBOX_ON_UNLOCK => {
                            self.settings.open_seatbox_on_unlock = v == "true";
                        }
                        S_ONBOARDING_COMPLETED => {
                            let was = self.settings.onboarding_completed;
                            self.settings.onboarding_completed = v == "true";
                            self.reapply_usb0_gate(bus, dev);
                            if self.state == VehicleState::Parked {
                                if !self.settings.onboarding_completed {
                                    self.cancel_auto_standby(bus);
                                } else if !was && self.settings.auto_standby_seconds > 0 {
                                    self.arm_auto_standby(
                                        bus,
                                        u64::from(self.settings.auto_standby_seconds) * 1_000,
                                    );
                                }
                            }
                        }
                        S_USB0_POLICY => {
                            // Anything but `always-on`/`auto` falls back to `auto`.
                            self.settings.usb0_policy =
                                if v == "always-on" { v } else { "auto".into() };
                            // Apply the new usb0 policy to the link immediately,
                            // not on the next rail change.
                            self.reapply_usb0_gate(bus, dev);
                        }
                        // The gate is on the FSM entry transition, so a mid-sequence
                        // disable still lets `brakes-released` cancel the hold.
                        S_BRAKE_HIBERNATION => self.apply_brake_hibernation(&v),
                        S_LOCK_ON_BLE_DISCONNECT => {
                            self.settings.lock_on_ble_disconnect_seconds =
                                v.parse::<i64>().map(clamp_lock_on_disconnect).unwrap_or(0);
                        }
                        S_HORN_ENABLE => self.apply_horn_enable(&v),
                        S_HORN_SEATBOX_OPEN => self.settings.horn_when_seatbox_open = v == "true",
                        S_HANDLEBAR_UNLOCKED => {
                            self.apply_handlebar_override(bus, dev, v == "true");
                        }
                        S_DBC_BLINKER_LED => self.settings.dbc_blinker_led = v == "enabled",
                        _ => {}
                    }
                }
            }
        }

        if should_check(StateKey::Ota) {
            // `ota` watcher: any `:dbc` field change resets the DBC update
            // watchdog, and `heartbeat:dbc` latches the short timeout.
            if let Ok(h) = bus.state_get(StateKey::Ota) {
                let mut changed: Vec<String> = Vec::new();
                for f in h.keys() {
                    if !f.ends_with(OTA_DBC_SUFFIX) {
                        continue;
                    }
                    if let Some(v) = field_text(&h, f) {
                        let key = format!("ota:{f}");
                        if self.seen.get(&key) != Some(&v) {
                            self.seen.insert(key, v);
                            changed.push(f.clone());
                        }
                    }
                }
                for f in changed {
                    self.record_journal_fmt(|| format!("ota:{f}=changed"));
                    self.reset_dbc_watchdog(&f);
                }
            }
        }

        if self.realtime {
            self.pump_trip(bus, dirty.as_ref(), dirty_queues.as_ref());
        } else if self.trip.started() {
            if let Err(e) =
                self.trip
                    .pump_dirty(&mut TripBus(bus), dirty.as_ref(), dirty_queues.as_ref())
            {
                log::warn!("trip: pump: {e}");
            }
        }

        self.drain_commands_dirty(bus, dev, dirty_queues.as_ref());
        crate::nav::drain_rpcs(bus);
    }

    /// A keycard tap: three taps within the window while a brake is held is the
    /// force-standby gesture, anything else is a plain auth.
    fn keycard_tap(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if !self.keycard.tapped
            || self.now.saturating_sub(self.keycard.last_tap_ms) > T_KEYCARD_TAP_WINDOW
        {
            self.keycard.taps = 1;
        } else {
            self.keycard.taps += 1;
        }
        self.keycard.tapped = true;
        self.keycard.last_tap_ms = self.now;

        let (l, r) = self.brake_states(dev);
        if self.keycard.taps >= KEYCARD_FORCE_STANDBY_TAPS {
            self.keycard.taps = 0;
            if l || r {
                self.record_journal("keycard:force-standby gesture");
                self.dispatch(Event::ForceLock, bus, dev);
                return;
            }
        }
        self.dispatch(Event::KeycardAuth, bus, dev);
    }

    /// Drain pending commands from consumed command queues. When backed by a
    /// connected push-based mirror (`take_dirty_queues() == Some(dirty)`), only
    /// queues notified via `QueueReady` are drained (0 RPCs/s while idle); when
    /// using a direct client or unit-test double (`None`), every queue in
    /// [`COMMAND_QUEUES`] is drained non-blockingly via `queue_try_receive_tagged`.
    pub fn drain_commands(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let dirty = bus.take_dirty_queues();
        self.drain_commands_dirty(bus, dev, dirty.as_ref());
    }

    fn drain_commands_dirty(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
        dirty: Option<&BTreeSet<String>>,
    ) {
        for &q in COMMAND_QUEUES {
            if dirty.is_some_and(|qs| !qs.contains(q)) {
                continue;
            }
            loop {
                match bus.queue_try_receive_tagged(q) {
                    Ok(Some((origin, payload))) => {
                        let text = String::from_utf8_lossy(&payload).into_owned();
                        self.record_journal_fmt(|| format!("command:{q}={text}"));
                        self.command(q, origin, &text, bus, dev);
                    }
                    Ok(None) => break,
                    Err(e) if e.is_disconnected() => return,
                    Err(_) => break,
                }
            }
        }
    }

    /// Handle one command payload from `queue`, issued by `origin`.
    ///
    /// The authorization decision lives here, at the consumer, because a
    /// producer can push any verb onto these queues without passing the CLI.
    /// Every origin goes through the same `authorize` call: a local bus client
    /// resolves to `Path::Local` (`SCOPE_ALL`), an owner-tagged remote command
    /// to the owner path, and any other remote tag to the share path carrying
    /// its declared scopes. A failed check, or a remote verb the table does not
    /// know, is dropped and changes no state.
    fn command(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &str,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        use scootie_access::{MethodId, Principal};

        let principal = match origin {
            Origin::Local => Principal::local(),
            Origin::Remote {
                role: ORIGIN_ROLE_OWNER,
                ..
            } => Principal::owner_path(),
            // Any other tag is a share path carrying its declared scopes; an
            // unknown role code is demoted to anonymous rather than trusted.
            Origin::Remote {
                role: ORIGIN_ROLE_GUEST,
                scopes,
            } => Principal::share_path(scopes),
            Origin::Remote { .. } => Principal::anonymous(),
        };
        match command_method(queue, payload) {
            Some(id) if scootie_access::authorize(&principal, MethodId(id)).is_ok() => {}
            Some(_) => {
                self.record_journal_fmt(|| format!("command refused (scope): {queue}={payload}"));
                return;
            }
            None if principal.is_local() => {}
            None => {
                self.record_journal_fmt(|| {
                    format!("command refused (unknown verb): {queue}={payload}")
                });
                return;
            }
        }
        log::debug!("command {queue}: {payload}");
        match queue {
            Q_STATE => match payload {
                "unlock" => {
                    if self.state == VehicleState::ShuttingDown && self.dbc_ota.poweroff_sent {
                        // The DBC is already halting: the FSM abort is gated off,
                        // so drop any armed hibernation intent and queue the
                        // unlock for replay from standby.
                        self.cancel_hibernation_request(bus);
                        self.pending_unlock = true;
                        self.record_journal("unlock deferred until standby");
                        return;
                    }
                    self.dispatch(Event::Unlock, bus, dev);
                }
                "lock" => {
                    if !matches!(
                        self.state,
                        VehicleState::Parked | VehicleState::WaitingSeatbox
                    ) {
                        self.record_journal("lock refused (not parked)");
                        return;
                    }
                    self.dispatch(Event::Lock, bus, dev);
                }
                "force-lock" => {
                    self.dispatch(Event::ForceLock, bus, dev);
                }
                "lock-hibernate" => {
                    // `scootie-pm` is the admission authority, so this only
                    // forwards the manual request and leaves the FSM alone.
                    self.record_journal("queue:scooter:power=hibernate-manual");
                    let _ = bus.queue_send(Q_POWER, b"hibernate-manual");
                }
                other if other.starts_with("prepare-hibernate:") => {
                    // The `scootie-pm` preparation handshake: it sets
                    // `power-manager.hibernate-request-id` first, then asks here.
                    // The id must still match for the vehicle to prepare; if it
                    // did not move to `shutting-down`, tell `scootie-pm` that
                    // preparation failed.
                    let id = &other["prepare-hibernate:".len()..];
                    if id.is_empty() {
                        self.record_journal("prepare-hibernate: missing request id");
                        return;
                    }
                    self.dispatch_payload(Event::LockHibernate, Some(id), bus, dev);
                    if self.state != VehicleState::ShuttingDown {
                        self.record_journal_fmt(|| {
                            format!("queue:scooter:power=hibernate-preparation-failed:{id}")
                        });
                        let _ = bus.queue_send(
                            Q_POWER,
                            format!("hibernate-preparation-failed:{id}").as_bytes(),
                        );
                    }
                }
                _ => {}
            },
            Q_SEATBOX => {
                if payload == "open" {
                    self.open_seatbox(bus, dev);
                }
            }
            Q_BLINKER => self.blinker_request(payload, bus, dev),
            Q_HOP_ON => {
                let target = match payload {
                    "engage" => Some((VehicleState::HopOn, Event::HopOnEngage)),
                    "engage-learning" => {
                        Some((VehicleState::HopOnLearning, Event::HopOnLearningEngage))
                    }
                    _ => None,
                };
                if let Some((want, ev)) = target {
                    if self.state == want {
                        self.record_journal("hop-on:already engaged");
                        return;
                    }
                    if self.state != VehicleState::Parked {
                        self.record_journal("hop-on:refused (not parked)");
                        return;
                    }
                    self.dispatch(ev, bus, dev);
                } else if payload == "release" {
                    if !matches!(
                        self.state,
                        VehicleState::HopOn | VehicleState::HopOnLearning
                    ) {
                        self.record_journal("hop-on:release ignored (not engaged)");
                        return;
                    }
                    self.dispatch(Event::HopOnRelease, bus, dev);
                }
            }
            Q_HORN => {
                // An `on` request is silently refused when the horn mode
                // disallows it; `off` always reaches the line.
                if payload == "on" && !self.horn_allowed() {
                    self.record_journal("horn:request denied (mode)");
                    return;
                }
                self.write_output(dev, OUT_HORN, payload == "on");
            }
            Q_LED_CUE => match payload.parse::<u8>() {
                Ok(cue) => self.cue(dev, cue),
                Err(_) => {
                    self.record_journal_fmt(|| format!("led-cue: invalid payload {payload:?}"))
                }
            },
            Q_LED_FADE => {
                // Payload format: `channel:index`.
                let mut parts = payload.split(':');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(ch), Some(fade), None) => match (ch.parse::<u8>(), fade.parse::<u8>()) {
                        (Ok(ch), Ok(fade)) => {
                            self.record_journal_fmt(|| format!("fade:{ch}:{fade}"));
                            let _ = dev.play_fade(ch, fade);
                        }
                        _ => self.record_journal_fmt(|| {
                            format!("led-fade: invalid payload {payload:?}")
                        }),
                    },
                    _ => {
                        self.record_journal_fmt(|| format!("led-fade: invalid payload {payload:?}"))
                    }
                }
            }
            Q_LED_RING => self.ring_led_request(payload, dev),
            Q_UPDATE => match payload {
                // The DBC's updater brackets its install with `start-dbc` /
                // `complete-dbc`, driving the flag and watchdog without
                // changing the FSM state.
                CMD_UPDATE_START_DBC => {
                    self.dbc_update_start(bus, dev);
                }
                CMD_UPDATE_COMPLETE_DBC => {
                    self.dbc_update_complete(bus, dev);
                }
                // Unknown or non-DBC update payloads are ignored.
                _ => self.log_info("update:ignored payload"),
            },
            Q_HARDWARE => self.hardware_request(payload, bus, dev),
            _ => {}
        }
    }
}
