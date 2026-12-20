//! BLE tunnel control plane: `0xB6`/`0xB7`/`0xB8`/`0xB9` session lifecycle,
//! CBOR CTRL RPC interception, telemetry notification draining, BULK read
//! pumping, keycard/DBC deferred waits, and OTA install/range polling.

use scootie_bus::client::{BusError, Client, Notification};
use scootie_bus::mirror::StateMirror;
use scootie_bus::state_keys_capnp::StateKey;

use crate::ble_cbor;
use crate::bulk;
use crate::consts::*;
use crate::link::NrfLink;
use crate::mux::{self, Inbound, LinkFrame};
use crate::ota;
use crate::rpc;
use crate::usock;

use super::mirror::{mirror_state_get, MirrorCache};
use super::ota_host::{clear_owned_inhibitors, TunnelHost};
use super::Service;

/// Poll cadence for `scooter:ota:<component>:req` while a BLE range session is open.
pub(super) const OTA_RANGE_POLL_INTERVAL_MS: u64 = 20;

/// Cadence for re-claiming the DBC lifecycle while a map range session is open.
const MAP_DBC_HEARTBEAT_MS: u64 = 5 * 60 * 1_000;
const DBC_UPDATE_QUEUE: &str = "scooter:update";
const CMD_START_DBC: &[u8] = b"start-dbc";
const CMD_COMPLETE_DBC: &[u8] = b"complete-dbc";

/// MDB-side DBC orchestration state for an open map range session. The DBC
/// may be powered off in stand-by when the phone opens the session; `start-dbc`
/// wakes and holds the dashboard rail and arms the DBC update watchdog.
#[derive(Default)]
pub(super) struct MapDbcHold {
    active: bool,
    /// Whether this session claimed `start-dbc`, so it must release it with
    /// `complete-dbc`; a concurrently running DBC install keeps its own lock.
    owned: bool,
    next_heartbeat_ms: u64,
}

/// A serialized keycard command awaiting the driver's state change.
pub(super) struct KeycardWait {
    req_id: u32,
    deadline_ms: u64,
    /// `command-result` generation at send time.
    generation: u64,
    /// For a phone removal, the fingerprint the driver must actually drop.
    phone: Option<String>,
}

/// A deferred `system.dbc_power` `on-wait`/`off-wait`: the response is sent
/// when the dashboard reports the requested state or the 60 s deadline passes.
pub(super) struct DbcWait {
    req_id: u32,
    on: bool,
    deadline_ms: u64,
    pub(super) next_poll_ms: u64,
}

impl Service {
    /// Drain every queued bus notification without blocking, forwarding
    /// `StateDelta` frames into telemetry while an authenticated peer is
    /// subscribed. Always drains even when idle so subscriptions registered on
    /// `bus` can never accumulate into a 1024-frame backlog overflow.
    pub(super) fn drain_bus_notifications(&mut self, bus: &mut Client) {
        // Read routed RPC invokes first: the notification poll treats an
        // inbound invoke as a protocol error and would drop the connection.
        self.drain_bus_rpcs(bus);
        let forward_telemetry = self.phone.session.has_scope(SCOPE_VIEW)
            && !self.phone.telemetry.subscription().is_empty();
        loop {
            match bus.try_next_notification() {
                Ok(Some(Notification::StateDelta { key, changed })) => {
                    if forward_telemetry {
                        self.phone.telemetry.on_state_delta(key, &changed);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }

    /// Drive the tunnel: mux retransmits, the TELEM tick, OTA deadlines and
    /// the `ble-files` inhibitor. Fragments the mux produced go out as `0xB7`.
    pub(super) fn poll_tunnel(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.drain_bus_notifications(bus);
        self.update.dbc_handoff.poll(bus, self.lifecycle.now_ms);
        let now = self.lifecycle.now_ms;
        let timed_out = {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                mux: &mut self.phone.mux,
                dbc: &mut self.update.dbc_handoff,
                now_ms: now,
                bulk_busy: self.phone.bulk.busy(),
            };
            self.update.ota_tunnel.poll(now, &mut host);
            let events = self.phone.mux.tick(now);
            let mut ended = false;
            for event in events {
                if matches!(event, Inbound::Timeout { .. } | Inbound::Silence) {
                    log::warn!("tunnel session ended by {event:?}");
                    ended = true;
                }
            }
            ended
        };
        if timed_out {
            self.end_tunnel_session(bus, link);
        }
        // TELEM rides its own tick; only authenticated sessions with SCOPE_VIEW receive telemetry.
        if self.phone.session.has_scope(SCOPE_VIEW) {
            let payloads = self
                .phone
                .telemetry
                .tick(now, self.phone.session.max_fragment());
            for payload in payloads {
                self.phone.mux.send_telem(&payload);
            }
        }
        self.poll_keycard(bus);
        self.poll_dbc_response(bus);
        self.pump_bulk_reads();
        self.apply_bulk_inhibitor(bus);
        self.poll_ota_install_fields(bus);
        self.poll_ota_map_fields(bus);
        self.poll_ota_range_requests(bus);
        self.sync_map_dbc_hold(bus);
        self.flush_outbound(link);
    }

    /// Keep the DBC powered while a BLE map range session is open. The mapstore
    /// lives on the DBC, so the MDB must wake/hold the dashboard rail and arm
    /// the DBC watchdog exactly like a firmware update would.
    pub(super) fn sync_map_dbc_hold(&mut self, bus: &mut Client) {
        let map_open = self
            .update
            .ota_tunnel
            .receiver
            .range_session()
            .is_some_and(|session| session.component == ota::Component::Map);
        let now = self.lifecycle.now_ms;
        if map_open {
            if !self.update.map_dbc_hold.active {
                let already_updating = self
                    .read_state(bus, StateKey::Vehicle)
                    .ok()
                    .and_then(|h| h.get("dbc-updating").map(|v| v.to_string()))
                    .is_some_and(|v| v == "true");
                let owned = !already_updating;
                if owned {
                    if let Err(e) = bus.queue_send(DBC_UPDATE_QUEUE, CMD_START_DBC) {
                        log::warn!("OTA: failed to wake DBC for map range session: {e}");
                    } else {
                        log::info!("OTA: claimed DBC update lifecycle for map range session");
                    }
                }
                self.update.map_dbc_hold = MapDbcHold {
                    active: true,
                    owned,
                    next_heartbeat_ms: now.saturating_add(MAP_DBC_HEARTBEAT_MS),
                };
            } else if now >= self.update.map_dbc_hold.next_heartbeat_ms {
                if let Err(e) = bus.queue_send(DBC_UPDATE_QUEUE, CMD_START_DBC) {
                    log::warn!("OTA: DBC map-update heartbeat failed: {e}");
                }
                self.update.map_dbc_hold.next_heartbeat_ms =
                    now.saturating_add(MAP_DBC_HEARTBEAT_MS);
            }
        } else if self.update.map_dbc_hold.active {
            let owned = self.update.map_dbc_hold.owned;
            self.update.map_dbc_hold = MapDbcHold::default();
            if owned {
                if let Err(e) = bus.queue_send(DBC_UPDATE_QUEUE, CMD_COMPLETE_DBC) {
                    log::warn!("OTA: failed to release DBC map-update lifecycle: {e}");
                } else {
                    log::info!("OTA: released DBC update lifecycle after map range session");
                }
            }
        }
    }

    /// Stream pending `files.open_read` chunks over `CH_BULK`, keeping at most
    /// two messages queued in the mux (one transmitting, one ahead) so
    /// fragment credits bound the pipeline without overflowing the backlog.
    fn pump_bulk_reads(&mut self) {
        if !self.phone.tunnel_ready {
            return;
        }
        while let Some(session) = self.phone.bulk.active_read_session() {
            // Always reap an already-finished read session even when CH_BULK
            // is at its in-flight cap; otherwise wait for peer ACKs.
            if self.phone.mux.queued(CH_BULK) >= 2 && !self.phone.bulk.read_at_eof(session) {
                break;
            }
            match self.phone.bulk.read_chunk(session) {
                Ok(Some((offset, data))) => {
                    let frame = bulk::encode_data_frame(session, offset, &data);
                    if let Err(e) = self.phone.mux.send(CH_BULK, &frame) {
                        log::warn!("queueing BULK read chunk failed: {e}");
                        let _ = self.phone.bulk.abort(session);
                        break;
                    }
                }
                Ok(None) => {
                    // EOF: `read_chunk` already closed the read session.
                }
                Err(code) => {
                    log::warn!("reading BULK session {session} failed: error {code}");
                    let _ = self.phone.bulk.abort(session);
                }
            }
        }
    }

    /// Write every queued fragment as one `0xB7` USOCK frame.
    pub(super) fn flush_outbound(&mut self, link: &mut dyn NrfLink) {
        if !self.phone.tunnel_ready {
            return;
        }
        self.phone.mux.flush(self.lifecycle.now_ms);
        for fragment in self.phone.mux.take_outbound() {
            let mut payload = Vec::with_capacity(1 + fragment.len());
            payload.push(self.phone.session.path);
            payload.extend_from_slice(&fragment);
            if let Ok(frame) = usock::try_encode_frame(T_BLE_TUNNEL_OUT, &payload) {
                if let Err(e) = link.write(&frame) {
                    log::warn!("writing a tunnel frame failed: {e}");
                }
            }
        }
    }

    fn apply_bulk_inhibitor(&mut self, bus: &mut Client) {
        let active = self.phone.bulk.busy();
        if active == self.phone.bulk_inhibited {
            return;
        }
        let result = if active {
            bus.set_add("power:inhibits", "ble-files")
        } else {
            bus.set_remove("power:inhibits", "ble-files")
        };
        match result {
            Ok(_) => self.phone.bulk_inhibited = active,
            Err(e) => log::warn!("ble-files inhibitor update failed: {e}"),
        }
    }

    /// Capture the pre-install `ota` hash baseline right before handing a
    /// completed bundle to `update-service`, so the next `poll_ota_install_fields`
    /// tick does not mistake stale pre-install `idle`/`error`/`pending-reboot`
    /// values for an outcome of the install that was just queued.
    fn snapshot_ota_seen(&mut self, bus: &mut Client) {
        self.update.ota_seen.clear();
        let Ok(hash) = self.read_state(bus, StateKey::Ota) else {
            return;
        };
        for component in ["mdb", "dbc", "map"] {
            for field in [
                format!("install-progress:{component}"),
                format!("status:{component}"),
                format!("error-message:{component}"),
                format!("update-version:{component}"),
            ] {
                if let Some(value) = hash.get(&field) {
                    self.update
                        .ota_seen
                        .insert(format!("ota.{field}"), value.to_string());
                }
            }
        }
    }

    /// Relay update-service's install progress (`ota` hash) to the phone.
    fn poll_ota_install_fields(&mut self, bus: &mut Client) {
        let receiver = &self.update.ota_tunnel.receiver;
        if receiver.state() != ota::State::Installing && !receiver.waiting_outcome() {
            // Keep the map relay's baseline while a map range session is open.
            let map_open = receiver
                .range_session()
                .is_some_and(|session| session.component == ota::Component::Map);
            if !map_open {
                self.update.ota_seen.clear();
            }
            return;
        }
        let Ok(hash) = self.read_state(bus, StateKey::Ota) else {
            return;
        };
        let mut changes = Vec::new();
        for component in ["mdb", "dbc"] {
            let mut meta_changed = false;
            for meta in [
                format!("error-message:{component}"),
                format!("update-version:{component}"),
            ] {
                if let Some(value) = hash.get(&meta) {
                    let value = value.to_string();
                    let slot = format!("ota.{meta}");
                    if self.update.ota_seen.get(&slot) != Some(&value) {
                        self.update.ota_seen.insert(slot, value);
                        meta_changed = true;
                    }
                }
            }
            for field in [
                format!("install-progress:{component}"),
                format!("status:{component}"),
            ] {
                let Some(value) = hash.get(&field) else {
                    continue;
                };
                let value = value.to_string();
                let slot = format!("ota.{field}");
                let unchanged = self.update.ota_seen.get(&slot) == Some(&value);
                // If an install fails so fast that `status:<c>` went
                // `error -> downloading -> error` between two polls, a changed
                // `error-message` or `update-version` still lets us relay the
                // new failure rather than missing it.
                let fast_repeat_error = unchanged
                    && meta_changed
                    && field == format!("status:{component}")
                    && value == "error";
                if unchanged && !fast_repeat_error {
                    continue;
                }
                self.update.ota_seen.insert(slot, value.clone());
                changes.push((component, field, value));
            }
        }
        if changes.is_empty() {
            return;
        }
        for (component, field, value) in changes {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                mux: &mut self.phone.mux,
                dbc: &mut self.update.dbc_handoff,
                now_ms: self.lifecycle.now_ms,
                bulk_busy: self.phone.bulk.busy(),
            };
            self.update.ota_tunnel.receiver.on_install_field(
                self.lifecycle.now_ms,
                component,
                &field,
                &value,
                &mut host,
            );
        }
    }

    /// Relay mapstore's map-update progress (`status:map`, progress percent,
    /// error text on the `ota` hash) to the phone while a map range session is
    /// open. Map updates do not pass through the bundled-install receiver.
    fn poll_ota_map_fields(&mut self, bus: &mut Client) {
        let map_open = self
            .update
            .ota_tunnel
            .receiver
            .range_session()
            .is_some_and(|session| session.component == ota::Component::Map);
        if !map_open {
            return;
        }
        let Ok(hash) = self.read_state(bus, StateKey::Ota) else {
            return;
        };
        let status = hash.get("status:map").map(ToString::to_string);
        let pct_field = ["install-progress:map", "download-progress:map"]
            .into_iter()
            .find_map(|field| hash.get(field).map(|value| (field, value.to_string())));
        let detail = hash
            .get("error-message:map")
            .or_else(|| hash.get("error:map"))
            .map(ToString::to_string)
            .unwrap_or_default();
        let mut changed = false;
        if let Some(status) = status.as_deref() {
            let slot = "ota.status:map".to_string();
            if self.update.ota_seen.get(&slot).map(String::as_str) != Some(status) {
                self.update.ota_seen.insert(slot, status.to_string());
                changed = true;
            }
        }
        if let Some((field, text)) = &pct_field {
            let slot = format!("ota.{field}");
            if self.update.ota_seen.get(&slot) != Some(text) {
                self.update.ota_seen.insert(slot, text.clone());
                changed = true;
            }
        }
        let status_is_error = matches!(status.as_deref(), Some("failure" | "error" | "failed"));
        let detail_slot = "ota.error-message:map".to_string();
        if self.update.ota_seen.get(&detail_slot).map(String::as_str) != Some(detail.as_str())
            && status_is_error
        {
            self.update.ota_seen.insert(detail_slot, detail.clone());
            changed = true;
        }
        if !changed {
            return;
        }
        let mut fields: Vec<(&'static str, ble_cbor::Value)> = Vec::new();
        if let Some(status) = status {
            fields.push(("phase", ble_cbor::Value::Text(status)));
        }
        if let Some((_, text)) = pct_field {
            if let Some(pct) = text.parse::<i64>().ok().filter(|p| (0..=100).contains(p)) {
                fields.push(("pct", ble_cbor::Value::U64(pct as u64)));
            }
        }
        if status_is_error && !detail.is_empty() {
            fields.push(("detail", ble_cbor::Value::Text(detail)));
        }
        if !fields.is_empty() {
            self.send_ctrl_event("ota.progress", &ble_cbor::map(fields));
        }
    }

    /// Poll `scooter:ota:<component>:req` while a phone range session is open
    /// and forward each `"range-req:<offset>:<len>"` to the phone as an
    /// outbound `ota.range_req` CTRL event (Contract 1).
    pub(super) fn poll_ota_range_requests(&mut self, bus: &mut Client) -> bool {
        let Some(component) = self
            .update
            .ota_tunnel
            .receiver
            .range_session()
            .map(|session| session.component)
        else {
            return false;
        };
        let queue = ota::handoff::range_req_queue(component);
        let mut emitted = false;
        while self.update.ota_tunnel.receiver.range_slots_available() > 0 {
            let payload = match bus.queue_try_receive(&queue) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => break,
                Err(e) => {
                    log::warn!("OTA: polling {queue} failed: {e}");
                    break;
                }
            };
            let Ok(text) = std::str::from_utf8(&payload) else {
                log::warn!("OTA: non-UTF-8 request on {queue}; dropping");
                continue;
            };
            let Some(req) = ota::handoff::parse_range_req_request(text) else {
                log::warn!("OTA: ignoring malformed request on {queue}: {text:?}");
                continue;
            };
            if self.update.ota_tunnel.receiver.enqueue_range_req(req) {
                let event = ble_cbor::map([
                    ("offset", ble_cbor::Value::U64(req.offset)),
                    ("len", ble_cbor::Value::U64(u64::from(req.len))),
                ]);
                self.send_ctrl_event("ota.range_req", &event);
                emitted = true;
            }
        }
        emitted
    }

    /// Drop every bulk session and the tunnel's association state. Used on
    /// shutdown and a dead link, where nothing can continue to own the power
    /// inhibitor.
    pub(super) fn release_bulk(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let _ = link;
        {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                mux: &mut self.phone.mux,
                dbc: &mut self.update.dbc_handoff,
                now_ms: self.lifecycle.now_ms,
                bulk_busy: false,
            };
            self.update.ota_tunnel.disconnect(&mut host);
        }
        self.phone.mux.on_disconnect();
        self.phone.session.reset();
        self.phone.telemetry.reset();
        self.phone.bulk.disconnect();
        self.bridge.dbc_wait = None;
        self.bridge.keycard_wait = None;
        if self.phone.bulk_inhibited {
            let _ = bus.set_remove("power:inhibits", "ble-files");
            self.phone.bulk_inhibited = false;
        }
        clear_owned_inhibitors(bus, self.state_mirror());
        self.sync_map_dbc_hold(bus);
    }

    /// `0xB8`: connection, TX, MTU, security and drop events.
    pub(super) fn handle_link_event(
        &mut self,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) {
        let Some((event, rest)) = payload.split_first() else {
            return;
        };
        let mtu_of = |bytes: &[u8]| -> Option<u16> {
            (bytes.len() >= 2).then(|| u16::from_le_bytes([bytes[0], bytes[1]]))
        };
        match *event {
            LINK_EV_CONNECTED => {
                // A new connection starts a new session; clean up any stale
                // prior session so nothing carries over (OTA, inhibitors, waits).
                self.end_tunnel_session(bus, link);
                let mtu = mtu_of(rest).unwrap_or(23);
                self.phone.session.set_mtu(mtu);
                self.phone.mux.set_mtu(mtu);
                self.phone.bulk.set_max_fragment(mux::max_fragment(mtu));
                if rest.len() >= 8 {
                    let addr = &rest[2..8];
                    // SoftDevice ble_gap_addr_t.addr is LSB-first on the wire;
                    // format MSB-first (`addr[5]:addr[4]:...:addr[0]`).
                    self.phone.session.peer = addr
                        .iter()
                        .rev()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(":");
                }
                // CONNECTED's security level is always 1; ownership waits for
                // SEC_CHANGED.
                self.phone.sec = (0, 1, 0);
            }
            LINK_EV_DISCONNECTED => {
                if self.phone.session.hello_received || self.update.ota_tunnel.busy() {
                    log::info!("tunnel peer disconnected");
                }
                self.end_tunnel_session(bus, link);
            }
            LINK_EV_TX_READY => {
                if !self.phone.tunnel_ready {
                    log::warn!("TX_READY before LINK_CAP_TUNNEL; the tunnel stays off");
                }
                if let Some(path) = rest.first() {
                    self.phone.session.path = *path;
                }
                let mtu = mtu_of(rest.get(1..).unwrap_or(&[])).unwrap_or(self.phone.session.mtu);
                self.phone.session.set_mtu(mtu);
                self.phone.mux.on_tx_ready(mtu);
                self.phone.bulk.set_max_fragment(mux::max_fragment(mtu));
            }
            LINK_EV_TX_DISABLED => {
                if rest
                    .first()
                    .is_none_or(|&path| path == self.phone.session.path)
                {
                    if self.phone.session.hello_received || self.update.ota_tunnel.busy() {
                        log::info!("tunnel TX notifications disabled by peer");
                    }
                    self.end_tunnel_session(bus, link);
                }
            }
            LINK_EV_MTU_CHANGED => {
                if let Some(mtu) = mtu_of(rest) {
                    self.phone.session.set_mtu(mtu);
                    self.phone.mux.set_mtu(mtu);
                    self.phone.bulk.set_max_fragment(mux::max_fragment(mtu));
                }
            }
            LINK_EV_SEC_CHANGED => {
                if rest.len() >= 3 {
                    self.phone.sec = (rest[0], rest[1], rest[2]);
                }
            }
            LINK_EV_DROP => {
                if rest.get(4) == Some(&DROP_TX_FULL) {
                    log::warn!("nRF dropped a tunnel frame (TX_FULL): {:?}", rest);
                } else {
                    log::debug!("nRF dropped a tunnel frame: {:?}", rest);
                }
            }
            other => log::warn!("unknown 0xB8 event {other:#04x}"),
        }
        self.flush_outbound(link);
    }

    /// `0xB6`: one ATT write relayed by the nRF (`[path][fragment]`).
    pub(super) fn handle_tunnel_in(
        &mut self,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) {
        let Some((path, fragment)) = payload.split_first() else {
            return;
        };
        if !self.phone.tunnel_ready {
            // Never answer a tunnel frame before the caps gate opens: the peer
            // does not speak this protocol yet.
            return;
        }
        if !self.phone.session.hello_received {
            self.phone.session.path = *path;
        }
        let events = match self.phone.mux.ingest(fragment, self.lifecycle.now_ms) {
            Ok(events) => events,
            Err(e) => {
                log::warn!("dropping malformed tunnel fragment: {e}");
                return;
            }
        };
        for event in events {
            match event {
                Inbound::Message {
                    channel: CH_CTRL,
                    payload,
                } => self.handle_ctrl_request(&payload, bus, link),
                Inbound::Message {
                    channel: CH_BULK,
                    payload,
                } => match bulk::decode_data_frame(&payload) {
                    Ok((session, offset, data)) => {
                        if let Err(code) = self.phone.bulk.write_data(session, offset, data) {
                            log::warn!("bulk write rejected: error {code}");
                        }
                    }
                    Err(_) => log::warn!("malformed BULK data frame"),
                },
                Inbound::Message {
                    channel: CH_OTA,
                    payload,
                } => {
                    let mut host = TunnelHost {
                        bus: &mut *bus,
                        mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                        mux: &mut self.phone.mux,
                        dbc: &mut self.update.dbc_handoff,
                        now_ms: self.lifecycle.now_ms,
                        bulk_busy: self.phone.bulk.busy(),
                    };
                    if self
                        .update
                        .ota_tunnel
                        .on_data(&payload, self.lifecycle.now_ms, &mut host)
                        .is_err()
                    {
                        log::warn!("OTA data frame rejected");
                    }
                }
                Inbound::Message {
                    channel: CH_TELEM, ..
                } => {}
                Inbound::Message { .. } => {}
                Inbound::Link(LinkFrame::Ping { nonce }) => {
                    self.phone.mux.send_link(&LinkFrame::Pong { nonce });
                }
                Inbound::Link(other) => log::debug!("LINK event: {other:?}"),
                Inbound::Timeout { channel, msg_id } => {
                    log::warn!("tunnel timeout on channel {channel}: msg {msg_id}");
                    self.end_tunnel_session(bus, link);
                    break;
                }
                Inbound::Silence => {
                    log::warn!("tunnel silence timeout; ending the session");
                    self.end_tunnel_session(bus, link);
                    break;
                }
            }
            self.pump_bulk_reads();
            self.flush_outbound(link);
        }
        // A LINK frame can release credits or retire a BULK chunk without
        // producing an event (a bare WINDOW or ACK); pump and flush now.
        self.pump_bulk_reads();
        self.flush_outbound(link);
    }

    /// One CTRL message: decode the request envelope, dispatch, answer.
    fn handle_ctrl_request(&mut self, payload: &[u8], bus: &mut Client, link: &mut dyn NrfLink) {
        let Ok(request) = ble_cbor::decode(payload) else {
            log::warn!("CTRL payload is not CBOR ({} bytes)", payload.len());
            return;
        };
        let method = request.u16_field("m").unwrap_or(0);
        let req_id = request.u32_field("i").unwrap_or(0);
        let p = request.get("p").cloned().unwrap_or(ble_cbor::Value::Null);
        // The one scope decision for every method, intercepted or dispatched:
        // an id absent from the table is `e=2` before any handler,
        // a known id outside the session's scopes is `e=3`. `authorize` owns
        // both codes in that order; nothing below re-checks a scope.
        let principal = self.phone.session.principal();
        if let Err(code) = scootie_access::authorize(&principal, scootie_access::MethodId(method)) {
            self.send_ctrl_response(req_id, Err(code));
            return;
        }
        // The keycard driver takes one command at a time; the reply waits for
        // its `command-result` state change.
        if matches!(
            method,
            M_KEYCARD_ADD | M_KEYCARD_REMOVE | M_KEYCARD_PHONE_REMOVE
        ) {
            self.keycard_command(method, &p, req_id, bus, link);
            return;
        }
        // Methods intercepted below never reach `rpc::dispatch`, so their
        // grant re-check happens here.
        if self.phone.session.grant.is_some()
            && matches!(
                method,
                M_OTA_START
                    | M_OTA_COMPLETE
                    | M_OTA_ABORT
                    | M_OTA_STATUS
                    | M_OTA_RANGE_OPEN
                    | M_OTA_RANGE_REQ
                    | M_OTA_RANGE_END
                    | M_SYSTEM_LTC
                    | M_SYSTEM_TIME_SET
                    | M_SYSTEM_DBC_POWER
            )
        {
            let now_s = self.effective_grant_now_s();
            if let Some(code) =
                rpc::recheck_grant(&mut self.phone.session, &self.phone.shares, now_s)
            {
                self.phone.telemetry.reset();
                self.send_ctrl_event(scootie_access::SESSION_REVOKED_EVENT, &ble_cbor::map([]));
                let unscoped = METHODS
                    .iter()
                    .find(|(id, _, _)| *id == method)
                    .is_some_and(|(_, _, scope)| *scope == 0);
                if !unscoped {
                    self.send_ctrl_response(req_id, Err(code));
                    self.flush_outbound(link);
                    return;
                }
            }
        }
        let mut rpc_events: Vec<(String, ble_cbor::Value)> = Vec::new();
        let mut rpc_end_session = false;
        let result: Result<Option<ble_cbor::Value>, u16> = match method {
            M_SESSION_HELLO => self.session_hello(&p, bus).map(Some),
            M_OTA_START | M_OTA_COMPLETE | M_OTA_ABORT | M_OTA_STATUS | M_OTA_RANGE_OPEN
            | M_OTA_RANGE_REQ | M_OTA_RANGE_END => self.ota_method(method, &p, bus, link).map(Some),
            M_SYSTEM_LTC => self.ltc_method(&p, link).map(Some),
            M_SYSTEM_TIME_SET => self.time_method(&p, bus, link).map(Some),
            M_SYSTEM_DBC_POWER => self.dbc_method(&p, bus, req_id, link),
            M_ACCESS_PAIRING_OPEN => self.pairing_open(&p, link).map(Some),
            _ => {
                let now_s = self.effective_grant_now_s();
                let scooter_id = self.phone.session.scooter_id.clone();
                let mut ctx = rpc::RpcCtx {
                    bus: &mut *bus,
                    session: &mut self.phone.session,
                    telemetry: &mut self.phone.telemetry,
                    shares: &mut self.phone.shares,
                    bulk: &mut self.phone.bulk,
                    scooter_id,
                    now_ms: self.lifecycle.now_ms,
                    now_s,
                    events: &mut rpc_events,
                    end_session: &mut rpc_end_session,
                    origin: self.lifecycle.frame_origin,
                    root_password: &self.lifecycle.cfg.root_password,
                };
                rpc::dispatch(&mut ctx, method, &p).map(Some)
            }
        };
        for (name, payload) in rpc_events {
            self.send_ctrl_event(&name, &payload);
        }
        let access_changed =
            matches!(method, M_ACCESS_GRANT_CREATE | M_ACCESS_GRANT_REVOKE) && result.is_ok();
        match result {
            Ok(Some(value)) => self.send_ctrl_response(req_id, Ok(value)),
            Ok(None) => {}
            Err(code) => {
                self.send_ctrl_response(req_id, Err(code));
                // A refused or incompatible HELLO answers first, then ends the
                // session (the answer must leave before the mux is cleared).
                if method == M_SESSION_HELLO && matches!(code, E_BAD_VERSION | E_DENIED) {
                    self.flush_outbound(link);
                    self.end_tunnel_session(bus, link);
                }
            }
        }
        if access_changed {
            self.publish_access(bus);
        }
        if rpc_end_session {
            // Five failed redeems: the answer leaves first, then the session.
            self.flush_outbound(link);
            self.end_tunnel_session(bus, link);
        }
    }

    /// One keycard command: only one may be outstanding. Its reply is
    /// the `Keycard.command-result` change, or `e=8` after five seconds.
    fn keycard_command(
        &mut self,
        method: u16,
        p: &ble_cbor::Value,
        req_id: u32,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) {
        let now_s = self.effective_grant_now_s();
        if let Some(code) = rpc::recheck_grant(&mut self.phone.session, &self.phone.shares, now_s) {
            self.send_ctrl_event(scootie_access::SESSION_REVOKED_EVENT, &ble_cbor::map([]));
            self.send_ctrl_response(req_id, Err(code));
            self.flush_outbound(link);
            return;
        }
        if self.bridge.keycard_wait.is_some() {
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        }
        // `(queue item, fingerprint the item must remove)`.
        let command = match method {
            M_KEYCARD_ADD => p.text_field("uid").map(|uid| (format!("add:{uid}"), None)),
            M_KEYCARD_REMOVE => p
                .text_field("uid")
                .map(|uid| (format!("remove:{uid}"), None)),
            M_KEYCARD_PHONE_REMOVE => p.text_field("fingerprint").map(|fp| {
                // The driver's one spelling is `phone:remove:<FP>` and it
                // reports `phone-removed:<FP>`; the fingerprint is upper-case
                // hex, so normalise it at this, the only send site.
                let fp = fp.to_ascii_uppercase();
                (format!("phone:remove:{fp}"), Some(fp))
            }),
            _ => None,
        };
        let Some((command, phone)) = command else {
            self.send_ctrl_response(req_id, Err(E_INVALID));
            return;
        };
        let generation = bus
            .state_get_gen(StateKey::Keycard)
            .ok()
            .and_then(|(_, gens)| gens.get("command-result").copied())
            .unwrap_or(0);
        if let Err(e) = bus.queue_send(Q_KEYCARD, command.as_bytes()) {
            log::warn!("queueing keycard command failed: {e}");
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        }
        self.bridge.keycard_wait = Some(KeycardWait {
            req_id,
            deadline_ms: self
                .lifecycle
                .now_ms
                .saturating_add(KEYCARD_RESULT_TIMEOUT_MS),
            generation,
            phone,
        });
    }

    /// Complete a serialized keycard command once the driver changed
    /// `command-result` (or the five-second deadline expired).
    fn poll_keycard(&mut self, bus: &mut Client) {
        let Some(wait) = self.bridge.keycard_wait.as_ref() else {
            return;
        };
        let observed = bus
            .state_get_gen(StateKey::Keycard)
            .ok()
            .and_then(|(hash, gens)| {
                let generation = gens.get("command-result").copied()?;
                (generation != wait.generation).then(|| {
                    let field =
                        |key: &str| hash.get(key).map(|v| v.to_string()).unwrap_or_default();
                    (field("command-result"), field("command-error"))
                })
            });
        let Some((result, error)) = observed else {
            if self.lifecycle.now_ms >= wait.deadline_ms {
                let req_id = wait.req_id;
                self.bridge.keycard_wait = None;
                self.send_ctrl_response(req_id, Err(E_TIMEOUT));
            }
            return;
        };
        let (req_id, phone) = (wait.req_id, wait.phone.clone());
        self.bridge.keycard_wait = None;
        let reply = keycard_outcome(&result, &error, phone.as_deref(), bus);
        self.send_ctrl_response(req_id, reply);
    }

    /// Emit one CTRL event (`i = 0`).
    fn send_ctrl_event(&mut self, name: &str, payload: &ble_cbor::Value) {
        let event = ble_cbor::map([
            ("ev", ble_cbor::Value::Text(name.to_string())),
            ("p", payload.clone()),
        ]);
        let bytes = ble_cbor::encode(&event);
        if let Err(e) = self.phone.mux.send(CH_CTRL, &bytes) {
            log::warn!("queueing a CTRL event failed: {e}");
        }
    }

    fn send_ctrl_response(&mut self, req_id: u32, result: Result<ble_cbor::Value, u16>) {
        let (ok, error, payload) = match result {
            Ok(value) => (true, 0u16, value),
            Err(code) => (false, code, ble_cbor::Value::Null),
        };
        let response = ble_cbor::map([
            ("i", ble_cbor::Value::U64(req_id as u64)),
            ("o", ble_cbor::Value::Bool(ok)),
            ("e", ble_cbor::Value::U64(error as u64)),
            ("p", payload),
        ]);
        let bytes = ble_cbor::encode(&response);
        if let Err(e) = self.phone.mux.send(CH_CTRL, &bytes) {
            log::warn!("queueing a CTRL response failed: {e}");
        }
    }

    /// `session.hello`.
    fn session_hello(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
    ) -> Result<ble_cbor::Value, u16> {
        if p.u16_field("ver") != Some(PROTO_VERSION) {
            return Err(E_BAD_VERSION);
        }
        let challenge = if self.phone.session.path == PATH_OWNER {
            let (sm, lv, bonded) = self.phone.sec;
            if !(sm == 1 && lv >= 3 && bonded == 1) {
                log::warn!(
                    "owner HELLO without an authenticated bond (sm={sm} lv={lv} bonded={bonded}): denied"
                );
                return Err(E_DENIED);
            }
            self.phone.session.role = mux::Role::Owner;
            self.phone.session.scopes = SCOPE_ALL;
            None
        } else {
            self.phone.session.role = mux::Role::Anonymous;
            self.phone.session.scopes = 0;
            Some(Self::random32()?)
        };
        self.phone.session.challenge = challenge;
        self.phone.session.hello_received = true;
        self.phone.session.hello_ms = self.lifecycle.now_ms;
        // Telemetry is installed only once the peer holds SCOPE_VIEW (bonded owner at HELLO,
        // or guest after access.redeem succeeds). Unauthenticated peers receive zero vehicle data.
        if self.phone.session.has_scope(SCOPE_VIEW) {
            self.phone.telemetry.install_defaults();
            let _ = self.phone.telemetry.subscribe_bus(bus);
            self.phone.telemetry.prime(bus);
        } else {
            self.phone.telemetry.reset();
        }

        let mut fields = vec![
            ("ver", ble_cbor::Value::U64(PROTO_VERSION as u64)),
            (
                "path",
                ble_cbor::Value::Text(
                    if self.phone.session.path == PATH_OWNER {
                        "owner"
                    } else {
                        "share"
                    }
                    .to_string(),
                ),
            ),
            (
                "role",
                ble_cbor::Value::Text(self.phone.session.role.as_str().to_string()),
            ),
            (
                "scopes",
                ble_cbor::Value::U64(self.phone.session.scopes as u64),
            ),
            (
                "scooter",
                ble_cbor::Value::Text(self.phone.session.scooter_id.clone()),
            ),
            (
                "peer",
                ble_cbor::Value::Text(self.phone.session.peer.clone()),
            ),
            ("mtu", ble_cbor::Value::U64(self.phone.session.mtu as u64)),
            (
                "max_fragment",
                ble_cbor::Value::U64(self.phone.session.max_fragment() as u64),
            ),
            (
                "t",
                ble_cbor::Value::U64((self.rtc.epoch_source)() as u64 * 1_000),
            ),
        ];
        if let Some(challenge) = self.phone.session.challenge {
            fields.push(("challenge", ble_cbor::Value::Bytes(challenge.to_vec())));
        }
        Ok(ble_cbor::map(fields))
    }

    fn ota_method(
        &mut self,
        method: u16,
        p: &ble_cbor::Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        // The entry point authorized this method (MANAGE, or VIEW for status).
        // Snapshot pre-install `ota` status before `ota.complete` queues
        // `update-from-file:` and switches the receiver to `Installing`, and
        // baseline map fields before a range session starts relaying them.
        if method == M_OTA_COMPLETE || method == M_OTA_RANGE_OPEN {
            self.snapshot_ota_seen(bus);
        }
        let now = self.lifecycle.now_ms;
        let result = {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                mux: &mut self.phone.mux,
                dbc: &mut self.update.dbc_handoff,
                now_ms: now,
                bulk_busy: self.phone.bulk.busy(),
            };
            match method {
                M_OTA_START => self.update.ota_tunnel.start(p, now, &mut host),
                M_OTA_COMPLETE => self.update.ota_tunnel.complete(p, now, &mut host),
                M_OTA_ABORT => self
                    .update
                    .ota_tunnel
                    .abort(p, now, &mut host)
                    .map(|_| ble_cbor::map([])),
                M_OTA_STATUS => Ok(self.update.ota_tunnel.status()),
                M_OTA_RANGE_OPEN => self.update.ota_tunnel.range_open(p, now, &mut host),
                M_OTA_RANGE_REQ => self
                    .update
                    .ota_tunnel
                    .range_req(p, now, &mut host)
                    .map(|_| ble_cbor::map([])),
                M_OTA_RANGE_END => self.update.ota_tunnel.range_end(p, now, &mut host),
                _ => Err(E_UNKNOWN_METHOD),
            }
        };
        self.flush_outbound(link);
        result
    }

    fn ltc_method(
        &mut self,
        p: &ble_cbor::Value,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        let action = p.text_field("action").ok_or(E_INVALID)?;
        let (subtype, value) = match action {
            "enable" => (S_LTC_SET, 1),
            "disable" => (S_LTC_SET, 0),
            "force-enable" => (S_LTC_FORCE_SET, 1),
            "force-disable" => (S_LTC_FORCE_SET, 0),
            "status" => (S_LTC_STATUS, 0),
            _ => return Err(E_INVALID),
        };
        self.bridge.ltc_pending = true;
        self.w_u16(link, T_LTC_CONTROL, subtype, value)
            .map_err(|_| E_UNAVAILABLE)?;
        Ok(ble_cbor::map([(
            "status",
            ble_cbor::Value::Text(self.bridge.ltc_status.clone()),
        )]))
    }

    fn time_method(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        let epoch_ms = p.u64_field("epoch_ms").ok_or(E_INVALID)?;
        let seconds = (epoch_ms / 1_000).to_string();
        let (epoch, seeded) = self.set_system_time_epoch(&seconds, link).map_err(|e| {
            log::warn!("system.time_set failed: {e}");
            E_INVALID
        })?;
        if seeded {
            Self::publish_clock_sync(bus, "ble", epoch);
        }
        Ok(ble_cbor::map([]))
    }

    fn dbc_method(
        &mut self,
        p: &ble_cbor::Value,
        bus: &mut Client,
        req_id: u32,
        link: &mut dyn NrfLink,
    ) -> Result<Option<ble_cbor::Value>, u16> {
        let action = p.text_field("action").ok_or(E_INVALID)?;
        let want_on = matches!(action, "on" | "on-wait");
        let status_value = |bus: &mut Client, mirror: Option<&StateMirror>| {
            dbc_power_state(bus, mirror)
                .map(|(power, _)| ble_cbor::Value::Text(power))
                .unwrap_or(ble_cbor::Value::Text("unknown".into()))
        };
        match action {
            "status" => Ok(Some(ble_cbor::map([(
                "status",
                status_value(bus, self.state_mirror()),
            )]))),
            "on" | "off" => {
                let item = format!("dashboard:{}", if want_on { "on" } else { "off" });
                self.bus_command(bus, "scooter:hardware", item.as_bytes())
                    .map_err(|_| E_UNAVAILABLE)?;
                Ok(Some(ble_cbor::map([(
                    "status",
                    status_value(bus, self.state_mirror()),
                )])))
            }
            "on-wait" | "off-wait" => {
                let item = format!("dashboard:{}", if want_on { "on" } else { "off" });
                self.bus_command(bus, "scooter:hardware", item.as_bytes())
                    .map_err(|_| E_UNAVAILABLE)?;
                self.bridge.dbc_wait = Some(DbcWait {
                    req_id,
                    on: want_on,
                    deadline_ms: self.lifecycle.now_ms + DBC_WAIT_TIMEOUT_MS,
                    next_poll_ms: self.lifecycle.now_ms,
                });
                let _ = link;
                Ok(None)
            }
            _ => Err(E_INVALID),
        }
    }

    /// `access.pairing_open`: MANAGE is the entry point's verdict already;
    /// the owner path is the second precondition and the crate owns that check.
    /// One `0xB9 [ttl_s]` frame leaves on the link. No state, no event, no
    /// confirmation — the RPC answers `{}` once the write succeeded.
    fn pairing_open(
        &mut self,
        p: &ble_cbor::Value,
        link: &mut dyn NrfLink,
    ) -> Result<ble_cbor::Value, u16> {
        scootie_access::authorize_owner_path(&self.phone.session.principal())?;
        let ttl = p
            .u64_field("ttl_s")
            .and_then(|v| u32::try_from(v).ok())
            .filter(|t| (1..=PAIRING_WINDOW_MAX_S).contains(t))
            .ok_or(E_INVALID)?;
        let frame = usock::try_encode_frame(T_BLE_PAIRING_WINDOW, &[ttl as u8])
            .map_err(|_| E_UNAVAILABLE)?;
        link.write(&frame).map_err(|_| E_UNAVAILABLE)?;
        Ok(ble_cbor::map([]))
    }

    /// Finish a deferred `system.dbc_power` wait.
    fn poll_dbc_response(&mut self, bus: &mut Client) {
        let Some(wait) = &self.bridge.dbc_wait else {
            return;
        };
        if self.lifecycle.now_ms < wait.next_poll_ms {
            return;
        }
        let (req_id, on, deadline_ms) = (wait.req_id, wait.on, wait.deadline_ms);
        let Some((power, ready)) = dbc_power_state(bus, self.state_mirror()) else {
            self.bridge.dbc_wait = None;
            self.send_ctrl_response(req_id, Err(E_UNAVAILABLE));
            return;
        };
        let reached = if on {
            power == "on" && ready == "true"
        } else {
            power == "off"
        };
        if !reached && self.lifecycle.now_ms < deadline_ms {
            if let Some(wait) = &mut self.bridge.dbc_wait {
                wait.next_poll_ms = self.lifecycle.now_ms + DBC_WAIT_POLL_INTERVAL_MS;
            }
            return;
        }
        self.bridge.dbc_wait = None;
        if reached {
            let status = ble_cbor::Value::Text(if on { "on" } else { "off" }.into());
            self.send_ctrl_response(req_id, Ok(ble_cbor::map([("status", status)])));
        } else {
            self.send_ctrl_response(req_id, Err(E_TIMEOUT));
        }
    }

    /// Monotonic effective wall time in seconds for share-grant operations.
    /// Advances by monotonic `self.lifecycle.now_ms` elapsed seconds even if
    /// `epoch_source()` stalls or jumps backwards, and never falls below
    /// `self.phone.shares.high_water_s()`.
    pub(super) fn effective_grant_now_s(&mut self) -> u64 {
        let wall_s = (self.rtc.epoch_source)().max(0) as u64;
        let floor_s = self.phone.shares.high_water_s();
        let now_ms = self.lifecycle.now_ms;
        let effective = match self.phone.grant_clock {
            Some((last_s, last_ms)) => {
                let elapsed_s = now_ms.saturating_sub(last_ms) / 1_000;
                let mono_s = last_s.saturating_add(elapsed_s);
                let candidate = wall_s.max(floor_s);
                if candidate > mono_s {
                    self.phone.grant_clock = Some((candidate, now_ms));
                    candidate
                } else {
                    let advanced_ms = last_ms.saturating_add(elapsed_s.saturating_mul(1_000));
                    self.phone.grant_clock = Some((mono_s, advanced_ms));
                    mono_s
                }
            }
            None => {
                let initial = wall_s.max(floor_s);
                self.phone.grant_clock = Some((initial, now_ms));
                initial
            }
        };
        self.phone.shares.observe_time(effective);
        effective
    }

    /// Clear every session-scoped thing at `DISCONNECTED`/`TX_DISABLED`/timeout.
    fn end_tunnel_session(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        {
            let mut host = TunnelHost {
                bus: &mut *bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
                mux: &mut self.phone.mux,
                dbc: &mut self.update.dbc_handoff,
                now_ms: self.lifecycle.now_ms,
                bulk_busy: false,
            };
            self.update.ota_tunnel.disconnect(&mut host);
        }
        self.phone.mux.on_disconnect();
        self.phone.session.reset();
        self.phone.telemetry.reset();
        self.phone.bulk.disconnect();
        self.bridge.dbc_wait = None;
        self.bridge.keycard_wait = None;
        if self.phone.bulk_inhibited {
            let _ = bus.set_remove("power:inhibits", "ble-files");
            self.phone.bulk_inhibited = false;
        }
        self.sync_map_dbc_hold(bus);
        let _ = link;
    }

    fn random32() -> Result<[u8; 32], u16> {
        let mut out = [0u8; 32];
        crate::rpc::fill_os_random(&mut out)?;
        Ok(out)
    }
}

/// Normalized dashboard power rail (`on`/`off`/`unknown`) and readiness state.
fn dbc_power_state(bus: &mut Client, mirror: Option<&StateMirror>) -> Option<(String, String)> {
    let vehicle = mirror_state_get(mirror, bus, StateKey::Vehicle).ok()?;
    let power = match vehicle
        .get("dashboard:power")
        .map(|v| v.to_string())
        .as_deref()
    {
        Some("on") => "on",
        Some("off") => "off",
        _ => "unknown",
    };
    let dashboard = mirror_state_get(mirror, bus, StateKey::Dashboard).ok()?;
    let ready = match dashboard.get("ready").map(|v| v.to_string()).as_deref() {
        Some("true") => "true",
        Some("false") => "false",
        _ => "unknown",
    };
    Some((power.to_string(), ready.to_string()))
}

/// The driver's result becomes the reply: `o=true` only for a real
/// success, the closest wire code for its `error:*`, and never a silent pass.
/// A phone removal additionally has to be visible as gone from the phone list
/// the driver publishes; `ok` alone does not prove which key went.
fn keycard_outcome(
    result: &str,
    error: &str,
    phone: Option<&str>,
    bus: &mut Client,
) -> Result<ble_cbor::Value, u16> {
    if !error.is_empty() || result.starts_with("error") {
        let code = if error.is_empty() { result } else { error };
        return Err(keycard_error_code(code));
    }
    if result != "ok" {
        return Err(E_INTERNAL);
    }
    let Some(fingerprint) = phone else {
        return Ok(ble_cbor::map([]));
    };
    // The driver's `ok` is not the answer by itself: the phone app is told a
    // removal only once `keycard.phone-keys` was read and positively lacks
    // this fingerprint. A read that failed proves nothing, and the old
    // `unwrap_or_default` turned an unreadable list into a vacuous "gone".
    let phones = bus.state_get(StateKey::Settings).map_err(|error| {
        log::warn!("keycard said ok but the phone-key list is unreadable: {error}");
        confirm_read_error_code(&error)
    })?;
    if phones
        .get("keycard.phone-keys")
        .map(|v| v.to_string())
        .unwrap_or_default()
        .split(',')
        .any(|item| item.trim().eq_ignore_ascii_case(fingerprint))
    {
        log::warn!("keycard said ok but {fingerprint} is still authorized");
        return Err(E_INTERNAL);
    }
    Ok(ble_cbor::map([]))
}

/// A settings read that cannot confirm a removal: a read that ran out of time
/// is a timeout, anything else is an unknown failure. Never `ok`.
fn confirm_read_error_code(error: &BusError) -> u16 {
    if error.is_timeout() {
        E_TIMEOUT
    } else {
        E_INTERNAL
    }
}

/// The driver's own error codes narrowed onto the wire error set; its prose
/// cannot cross, so the closest code is the reply.
fn keycard_error_code(code: &str) -> u16 {
    match code {
        "not-found" => E_NOT_FOUND,
        "already-authorized" | "already-registered" | "last-credential" => E_CONFLICT,
        // A command the driver does not know means the two wire names drifted.
        "unknown-command" => {
            log::warn!("keycard driver rejected a command this service sent");
            E_INTERNAL
        }
        "save-failed" => E_INTERNAL,
        _ => E_INVALID,
    }
}

#[cfg(test)]
mod confirm_read_tests {
    use super::*;

    #[test]
    fn a_confirm_read_that_ran_out_of_time_answers_timeout() {
        assert_eq!(confirm_read_error_code(&BusError::Timeout), E_TIMEOUT);
    }

    #[test]
    fn any_other_failed_confirm_read_answers_an_unknown_failure() {
        assert_eq!(
            confirm_read_error_code(&BusError::Broker("settings not ready".into())),
            E_INTERNAL
        );
        assert_eq!(
            confirm_read_error_code(&BusError::Disconnected(
                "broker closed the connection".into()
            )),
            E_INTERNAL
        );
    }
}
