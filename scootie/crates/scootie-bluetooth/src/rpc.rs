//! The RPC table.
//!
//! One entry point, [`dispatch`], after the session's scope check. Methods that
//! need the service's own state machine (HELLO, OTA, time, LTC, DBC wait,
//! forget-bond) are intercepted by `service.rs` before this table runs.

use std::collections::BTreeMap;

use scootie_bus::broker::Val;
use scootie_bus::client::{BusError, Client};
use scootie_bus::settings::{Kind, Schema};
use scootie_bus::state_keys_capnp::StateKey;

const RPC_NAV_DEST_SET: &str = "navigation.destination.set";
const RPC_NAV_DEST_CLEAR: &str = "navigation.destination.clear";
const RPC_DEST_SAVE: &str = "settings:destinations.destination.save";
const RPC_DEST_DELETE: &str = "settings:destinations.destination.delete";

use crate::ble_cbor::Value;
use crate::bulk::Bulk;
use crate::consts::*;
use crate::mux::Session;
use crate::shares::GrantStore;
use crate::telemetry::Telemetry;

/// Everything a handler may touch. `service.rs` builds one per request.
pub struct RpcCtx<'a> {
    pub bus: &'a mut Client,
    pub session: &'a mut Session,
    pub telemetry: &'a mut Telemetry,
    pub shares: &'a mut GrantStore,
    pub bulk: &'a mut Bulk,
    pub scooter_id: String,
    pub now_ms: u64,
    pub now_s: u64,
    /// CTRL events (name, payload) the service emits after the response.
    pub events: &'a mut Vec<(String, Value)>,
    /// The session must end once the response has left.
    pub end_session: &'a mut bool,
    /// Who this request came from, copied from the latch in
    /// `Service::handle_frame`. Only vehicle-queue writes use it.
    pub origin: scootie_bus::Origin,
    /// Root-password file paths and SSH restart hook.
    pub root_password: &'a crate::root_password::RootPasswordPaths,
}

/// A guest's grant is re-checked on every scoped method. Revocation
/// answers `e=3`, expiry `e=13`; either way the session demotes to
/// anonymous/VIEW. `None` means the grant is still good (or absent).
///
/// The verdict is `scootie_access::check_grant`'s, not a local comparison: the
/// grant store only supplies the state.
pub fn recheck_grant(session: &mut Session, shares: &GrantStore, now_s: u64) -> Option<u16> {
    use scootie_access::GrantState;
    let id = session.grant?;
    // The store caps live grants at MAX_GRANTS (32), so this snapshot of the
    // one matching entry is bounded; `GrantStore` keeps the storage format.
    let state = match shares.list().into_iter().find(|g| g.id == id) {
        // Pruned (or never persisted) is treated as revoked.
        None => GrantState::Revoked,
        Some(g) if g.revoked => GrantState::Revoked,
        Some(g) => GrantState::Active {
            expires_at: g.expires_at,
        },
    };
    let effective_now_s = now_s.max(shares.high_water_s());
    let Err(code) = scootie_access::check_grant(state, effective_now_s) else {
        return None;
    };
    session.role = crate::mux::Role::Anonymous;
    session.scopes = 0;
    session.grant = None;
    Some(code)
}

/// One page of a paginated list.
pub fn page<T>(items: Vec<T>, cursor: Option<u32>) -> (Vec<T>, Option<u32>) {
    let start = cursor.unwrap_or(0) as usize;
    let total = items.len();
    let page: Vec<T> = items.into_iter().skip(start).take(PAGE_MAX).collect();
    // `next` appears only when more data exists — an exactly-full last
    // page carries no cursor.
    let consumed = start.saturating_add(page.len());
    let next = if consumed < total {
        Some(consumed as u32)
    } else {
        None
    };
    (page, next)
}

/// Dispatch one method. The entry point (`handle_ctrl_request`) already
/// authorized the request, so this is not a second scope decision: the table
/// lookup answers `E_UNKNOWN_METHOD` again only as the crate-level guard for a
/// future call site.
pub fn dispatch(ctx: &mut RpcCtx, method: u16, p: &Value) -> Result<Value, u16> {
    let Some((_, _, scope)) = METHODS.iter().find(|(id, _, _)| *id == method) else {
        return Err(E_UNKNOWN_METHOD);
    };
    // Expiry and revocation are checked on every scoped method, not only
    // at redeem. The call that finds the grant gone demotes the session and
    // reports the reason; VIEW-scoped methods keep working.
    if ctx.session.grant.is_some() && !matches!(method, M_ACCESS_REDEEM | M_ACCESS_LOGOUT) {
        if let Some(code) = recheck_grant(ctx.session, ctx.shares, ctx.now_s) {
            ctx.telemetry.reset();
            ctx.events.push((
                scootie_access::SESSION_REVOKED_EVENT.to_string(),
                crate::ble_cbor::map([]),
            ));
            if *scope != 0 {
                return Err(code);
            }
        }
    }
    match method {
        M_SESSION_CAPABILITIES => capabilities(ctx),
        M_ACCESS_REDEEM => match redeem(ctx, p) {
            Ok(value) => {
                ctx.session.redeem_failures.reset();
                Ok(value)
            }
            Err(code) => {
                // The fifth failed redeem ends the session.
                if ctx.session.redeem_failures.record() {
                    *ctx.end_session = true;
                    Err(E_DENIED)
                } else {
                    Err(code)
                }
            }
        },
        M_ACCESS_GRANT_CREATE => grant_create(ctx, p),
        M_ACCESS_GRANT_LIST => grant_list(ctx, p),
        M_ACCESS_GRANT_REVOKE => grant_revoke(ctx, p),
        M_ACCESS_LOGOUT => {
            ctx.session.role = crate::mux::Role::Anonymous;
            ctx.session.scopes = 0;
            ctx.session.grant = None;
            ctx.telemetry.reset();
            Ok(crate::ble_cbor::map([]))
        }
        M_TELEMETRY_SUBSCRIBE => {
            ctx.telemetry.subscribe(p)?;
            ctx.telemetry.prime(ctx.bus);
            Ok(crate::ble_cbor::map([]))
        }
        M_TELEMETRY_UNSUBSCRIBE => {
            ctx.telemetry.unsubscribe();
            Ok(crate::ble_cbor::map([]))
        }
        M_TELEMETRY_SNAPSHOT => {
            ctx.telemetry.request_snapshot();
            Ok(crate::ble_cbor::map([]))
        }
        M_VEHICLE_LOCK => bus_command(ctx, Q_STATE, "lock"),
        M_VEHICLE_UNLOCK => bus_command(ctx, Q_STATE, "unlock"),
        M_VEHICLE_SEATBOX_OPEN => bus_command(ctx, Q_SEATBOX, "open"),
        M_VEHICLE_BLINKER => {
            let state = p.text_field("state").ok_or(E_INVALID)?;
            if !matches!(state, "left" | "right" | "both" | "off") {
                return Err(E_INVALID);
            }
            bus_command(ctx, Q_BLINKER, state)
        }
        M_VEHICLE_ALARM => {
            let action = p.text_field("action").ok_or(E_INVALID)?;
            if !matches!(
                action,
                "enable" | "disable" | "arm" | "disarm" | "start" | "stop"
            ) {
                return Err(E_INVALID);
            }
            let item = match p.u64_field("seconds") {
                Some(seconds) if action == "start" => format!("start:{seconds}"),
                _ => action.to_string(),
            };
            queue(ctx, Q_ALARM, &item)
        }
        M_VEHICLE_HIBERNATE => queue(ctx, Q_POWER, "hibernate"),
        M_VEHICLE_WAKE => queue(ctx, Q_POWER, "run"),
        M_VEHICLE_REBOOT => queue(ctx, Q_POWER, "reboot"),
        M_VEHICLE_HIBERNATE_FOR => {
            let seconds = p.u64_field("seconds").ok_or(E_INVALID)?;
            queue(ctx, Q_POWER, &format!("hibernate-for:{seconds}"))
        }
        M_VEHICLE_HIBERNATE_CANCEL => queue(ctx, Q_POWER, "hibernate-cancel"),
        M_SETTINGS_GET => settings_get(ctx, p),
        M_SETTINGS_SET => settings_set(ctx, p),
        M_SETTINGS_SCHEMA => settings_schema(ctx, p),
        M_NAV_DESTINATION_SET => nav_set(ctx, p),
        M_NAV_DESTINATION_CLEAR => nav_clear(ctx),
        M_NAV_SAVED_LIST => nav_saved_list(ctx, p),
        M_NAV_SAVED_SAVE => nav_saved_save(ctx, p),
        M_NAV_SAVED_DELETE => nav_saved_delete(ctx, p),
        // keycard.add/remove/phone_remove never reach here: `service.rs`
        // intercepts them so the reply can wait for the driver's result.
        M_KEYCARD_LIST => keycard_list(ctx, p),
        M_KEYCARD_PHONE_LIST => keycard_phone_list(ctx, p),
        M_FILES_LIST => ctx.bulk.list(p),
        M_FILES_STAT => ctx.bulk.stat(p),
        M_FILES_OPEN_READ => ctx.bulk.open_read(p),
        M_FILES_OPEN_WRITE => ctx.bulk.open_write(p),
        M_FILES_CLOSE => ctx.bulk.close(p.u32_field("session").ok_or(E_INVALID)?),
        M_FILES_ABORT => ctx
            .bulk
            .abort(p.u32_field("session").ok_or(E_INVALID)?)
            .map(|_| crate::ble_cbor::map([])),
        M_SYSTEM_VERSION => version(ctx),
        M_SYSTEM_RESET_INFO => reset_info(ctx),
        M_SYSTEM_SERVICE_MODE => service_mode(ctx, p),
        M_SYSTEM_FORGET_BOND => queue(ctx, Q_BLUETOOTH, "delete-bond"),
        M_SYSTEM_ROOT_PASSWORD_SET => root_password_set(ctx, p),
        M_HISTORY_STATUS => history_status(ctx),
        M_HISTORY_READ => history_read(ctx, p),
        M_HISTORY_ACK => history_ack(ctx, p),
        M_HISTORY_FLUSH => history_flush(ctx),
        _ => Err(E_UNKNOWN_METHOD),
    }
}

fn root_password_set(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    scootie_access::authorize_owner_path(&ctx.session.principal())?;
    let password = p.text_field("password").ok_or(E_INVALID)?;
    crate::root_password::validate_password(password).map_err(|_| E_INVALID)?;
    crate::root_password::set_root_password_with_paths(password, ctx.root_password).map_err(
        |e| {
            log::warn!("system.root_password_set failed: {e}");
            E_INTERNAL
        },
    )?;
    log::info!("system.root_password_set: MDB root password updated");
    Ok(crate::ble_cbor::map([]))
}

fn queue(ctx: &mut RpcCtx, queue: &str, item: &str) -> Result<Value, u16> {
    ctx.bus.queue_send(queue, item.as_bytes()).map_err(|e| {
        log::warn!("queue {queue} rejected {item:?}: {e}");
        E_UNAVAILABLE
    })?;
    Ok(crate::ble_cbor::map([]))
}

/// The vehicle-queue writer: the origin latched at `Service::handle_frame` is
/// attached so the consumer authorizes a BLE-originated command. Only
/// `Q_STATE`/`Q_SEATBOX`/`Q_BLINKER` use it — `Q_POWER`, `Q_BLUETOOTH` and
/// `Q_ALARM` are not vehicle queues and must keep their payload verbatim.
fn bus_command(ctx: &mut RpcCtx, queue: &str, item: &str) -> Result<Value, u16> {
    ctx.bus
        .queue_send_tagged(queue, ctx.origin, item.as_bytes())
        .map_err(|e| {
            log::warn!("queue {queue} rejected {item:?}: {e}");
            E_UNAVAILABLE
        })?;
    Ok(crate::ble_cbor::map([]))
}

fn capabilities(ctx: &mut RpcCtx) -> Result<Value, u16> {
    let methods: Vec<Value> = METHODS
        .iter()
        .map(|(id, _, _)| Value::U64(*id as u64))
        .collect();
    let signals: Vec<Value> = ctx
        .telemetry
        .signal_ids()
        .into_iter()
        .map(|id| Value::U64(id as u64))
        .collect();
    Ok(crate::ble_cbor::map([
        ("methods", Value::Array(methods)),
        ("signals", Value::Array(signals)),
        ("max_file", Value::U64(crate::bulk::MAX_FILE_SIZE)),
        ("chunk", Value::U64(ctx.bulk.chunk() as u64)),
        (
            "max_fragment",
            Value::U64(ctx.session.max_fragment() as u64),
        ),
        ("grant_scopes", Value::U64(GRANT_SCOPES as u64)),
        ("telemetry", Value::Bool(ctx.session.telemetry_enabled())),
    ]))
}

fn redeem(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let id = p.bytes_field("id").ok_or(E_INVALID)?;
    let proof = p.bytes_field("proof").ok_or(E_INVALID)?;
    if id.len() != 8 || proof.len() != 32 {
        return Err(E_INVALID);
    }
    let Some(challenge) = ctx.session.challenge else {
        return Err(E_SESSION);
    };
    if ctx.now_ms.saturating_sub(ctx.session.hello_ms) > REDEEM_WINDOW_MS {
        return Err(E_EXPIRED);
    }
    let grant = ctx
        .shares
        .redeem(id, proof, &ctx.scooter_id, &challenge, ctx.now_s)
        .map_err(|e| e.0)?;
    ctx.session.role = crate::mux::Role::Guest;
    ctx.session.scopes = SCOPE_VIEW | grant.scope;
    ctx.session.grant = Some(grant.id);
    // Start telemetry only once the guest pass is authenticated.
    ctx.telemetry.install_defaults();
    let _ = ctx.telemetry.subscribe_bus(ctx.bus);
    ctx.telemetry.prime(ctx.bus);
    Ok(crate::ble_cbor::map([
        ("role", Value::Text("guest".into())),
        ("scopes", Value::U64((SCOPE_VIEW | grant.scope) as u64)),
        ("expires_at", Value::U64(grant.expires_at)),
    ]))
}

fn grant_create(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let scope = p.u16_field("scope").ok_or(E_INVALID)?;
    let ttl = p.u32_field("ttl_s").ok_or(E_INVALID)?;
    let label = p.text_field("label").ok_or(E_INVALID)?;
    let entropy = random_entropy()?;
    let grant = ctx
        .shares
        .create(scope, ttl, label, ctx.now_s, entropy)
        .map_err(|e| e.0)?;
    Ok(crate::ble_cbor::map([
        ("id", Value::Bytes(grant.id.to_vec())),
        ("secret", Value::Bytes(grant.secret.to_vec())),
        ("expires_at", Value::U64(grant.expires_at)),
        ("scope", Value::U64(grant.scope as u64)),
    ]))
}

fn grant_list(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let items: Vec<Value> = ctx
        .shares
        .list()
        .into_iter()
        .map(|g| {
            crate::ble_cbor::map([
                ("id", Value::Text(g.id_hex())),
                ("scope", Value::U64(g.scope as u64)),
                ("label", Value::Text(g.label)),
                ("expires_at", Value::U64(g.expires_at)),
                ("revoked", Value::Bool(g.revoked)),
            ])
        })
        .collect();
    let (page_items, next) = page(items, p.u32_field("cursor"));
    let mut out = vec![(Value::Text("grants".into()), Value::Array(page_items))];
    if let Some(next) = next {
        out.push((Value::Text("next".into()), Value::U64(next as u64)));
    }
    Ok(Value::Map(out))
}

fn grant_revoke(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let id = p.text_field("id").ok_or(E_INVALID)?;
    ctx.shares.revoke(id).map_err(|e| e.0)?;
    Ok(crate::ble_cbor::map([]))
}

fn settings_hash(ctx: &mut RpcCtx) -> Result<scootie_bus::broker::Hash, u16> {
    ctx.bus.state_get(StateKey::Settings).map_err(|e| {
        log::warn!("reading settings state from bus failed: {e}");
        E_UNAVAILABLE
    })
}

fn settings_get(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let Some(Value::Array(keys)) = p.get("keys") else {
        return Err(E_INVALID);
    };
    if keys.len() > SETTINGS_GET_MAX_KEYS {
        return Err(E_INVALID);
    }
    let hash = settings_hash(ctx)?;
    let mut out = Vec::new();
    for key in keys {
        let Some(key) = key.as_text() else {
            return Err(E_INVALID);
        };
        scootie_access::authorize_settings_read(&ctx.session.principal(), key)?;
        if let Some(value) = hash.get(key) {
            out.push((Value::Text(key.to_string()), Value::Text(value.to_string())));
        }
    }
    Ok(Value::Map(out))
}

fn settings_set(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let key = p.text_field("key").ok_or(E_INVALID)?;
    let value = p.text_field("value").ok_or(E_INVALID)?;
    scootie_access::authorize_settings_write(&ctx.session.principal(), key)?;
    ctx.bus
        .state_push(
            StateKey::Settings,
            &[(key.to_string(), Val::Text(value.to_string()))],
        )
        .map_err(|e| {
            log::warn!("settings.set {key} failed: {e}");
            match e {
                BusError::Broker(msg)
                    if msg.contains("not ready") || msg.contains("unavailable") =>
                {
                    E_UNAVAILABLE
                }
                BusError::Broker(_) => E_INVALID,
                _ => E_UNAVAILABLE,
            }
        })?;
    Ok(crate::ble_cbor::map([]))
}

fn settings_schema(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let _ = ctx;
    let schema = Schema::load();
    let entries: Vec<Value> = schema
        .defs()
        .iter()
        .map(|(key, def)| {
            let kind = match def.kind {
                Kind::Str => "string",
                Kind::Int => "integer",
                Kind::Bool => "boolean",
                Kind::Float => "float",
            };
            let mut fields = vec![
                (Value::Text("key".into()), Value::Text(key.clone())),
                (Value::Text("kind".into()), Value::Text(kind.into())),
                (Value::Text("read_only".into()), Value::Bool(def.read_only)),
            ];
            if !def.values.is_empty() {
                fields.push((
                    Value::Text("enum".into()),
                    Value::Array(def.values.iter().cloned().map(Value::Text).collect()),
                ));
            }
            Value::Map(fields)
        })
        .collect();
    let (items, next) = page(entries, p.u32_field("cursor"));
    let mut out = vec![(Value::Text("keys".into()), Value::Array(items))];
    if let Some(next) = next {
        out.push((Value::Text("next".into()), Value::U64(next as u64)));
    }
    Ok(Value::Map(out))
}

fn nav_set(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let lat = p.f64_field("lat").ok_or(E_INVALID)?;
    let lon = p.f64_field("lon").ok_or(E_INVALID)?;
    let label = p.text_field("label").unwrap_or("");
    let body = serde_json::json!({ "lat": lat, "lon": lon, "label": label });
    ctx.bus
        .rpc_call(
            RPC_NAV_DEST_SET,
            &serde_json::to_vec(&body).map_err(|_| E_INTERNAL)?,
            5_000,
        )
        .map_err(|e| {
            log::warn!("{RPC_NAV_DEST_SET} failed: {e}");
            match e {
                BusError::Broker(msg)
                    if msg.contains("no handler") || msg.contains("not ready") =>
                {
                    E_UNAVAILABLE
                }
                BusError::Broker(_) => E_INVALID,
                _ => E_UNAVAILABLE,
            }
        })?;
    Ok(crate::ble_cbor::map([]))
}

fn nav_clear(ctx: &mut RpcCtx) -> Result<Value, u16> {
    ctx.bus
        .rpc_call(RPC_NAV_DEST_CLEAR, b"{}", 5_000)
        .map_err(|_| E_UNAVAILABLE)?;
    Ok(crate::ble_cbor::map([]))
}

fn saved_locations(ctx: &mut RpcCtx) -> Result<Vec<Value>, u16> {
    let hash = settings_hash(ctx)?;
    let mut items = Vec::new();
    for slot in 0..30 {
        let prefix = format!("dashboard.saved-locations.{slot}");
        let get = |field: &str| {
            hash.get(&format!("{prefix}.{field}"))
                .map(|v| v.to_string())
                .unwrap_or_default()
        };
        let latitude = get("latitude");
        if latitude.is_empty() {
            continue;
        }
        items.push(crate::ble_cbor::map([
            ("id", Value::Text(get("uuid"))),
            ("lat", Value::Float(latitude.parse().unwrap_or(0.0))),
            ("lon", Value::Float(get("longitude").parse().unwrap_or(0.0))),
            ("label", Value::Text(get("label"))),
        ]));
    }
    Ok(items)
}

fn nav_saved_list(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let (items, next) = page(saved_locations(ctx)?, p.u32_field("cursor"));
    let mut out = vec![(Value::Text("items".into()), Value::Array(items))];
    if let Some(next) = next {
        out.push((Value::Text("next".into()), Value::U64(next as u64)));
    }
    Ok(Value::Map(out))
}

/// Call the `settings:destinations` RPC on the bus.
fn destination_rpc(
    ctx: &mut RpcCtx,
    method: &str,
    body: serde_json::Value,
) -> Result<Vec<u8>, u16> {
    let payload = serde_json::to_vec(&body).map_err(|_| E_INTERNAL)?;
    ctx.bus.rpc_call(method, &payload, 5_000).map_err(|e| {
        log::warn!("{method} failed: {e}");
        match e {
            BusError::Broker(msg) if msg.contains("full") => E_NO_SPACE,
            BusError::Broker(_) => E_INVALID,
            _ => E_UNAVAILABLE,
        }
    })
}

fn nav_saved_save(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let lat = p.f64_field("lat").ok_or(E_INVALID)?;
    let lon = p.f64_field("lon").ok_or(E_INVALID)?;
    let label = p.text_field("label").unwrap_or("");
    let reply = destination_rpc(
        ctx,
        RPC_DEST_SAVE,
        serde_json::json!({ "latitude": lat, "longitude": lon, "label": label }),
    )?;
    let parsed: serde_json::Value = serde_json::from_slice(&reply).map_err(|_| E_INTERNAL)?;
    let uuid = parsed["uuid"].as_str().unwrap_or("").to_string();
    Ok(crate::ble_cbor::map([("id", Value::Text(uuid))]))
}

fn nav_saved_delete(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let id = p.text_field("id").ok_or(E_INVALID)?;
    // Resolve the UUID to its slot.
    let hash = settings_hash(ctx)?;
    let mut slot = None;
    for candidate in 0..30 {
        let key = format!("dashboard.saved-locations.{candidate}.uuid");
        if hash.get(&key).map(|v| v.to_string()).as_deref() == Some(id) {
            slot = Some(candidate);
        }
    }
    let Some(slot) = slot else {
        return Err(E_NOT_FOUND);
    };
    destination_rpc(ctx, RPC_DEST_DELETE, serde_json::json!({ "id": slot }))?;
    Ok(crate::ble_cbor::map([]))
}

fn keycard_setting(ctx: &mut RpcCtx, key: &str) -> Result<Vec<String>, u16> {
    let hash = settings_hash(ctx)?;
    Ok(hash
        .get(key)
        .map(|v| {
            v.to_string()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default())
}

fn keycard_labels(ctx: &mut RpcCtx) -> Value {
    let entries = settings_hash(ctx)
        .ok()
        .and_then(|hash| hash.get("keycard.labels").map(|value| value.to_string()))
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| match value {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .map(|map| {
            map.into_iter()
                .filter_map(|(uid, value)| {
                    let label = value.as_str()?.trim().to_string();
                    if label.is_empty() {
                        return None;
                    }
                    Some((
                        Value::Text(uid.trim().to_ascii_uppercase()),
                        Value::Text(label),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Value::Map(entries)
}

fn keycard_list(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let cards = keycard_setting(ctx, "keycard.authorized")?;
    let masters = keycard_setting(ctx, "keycard.masters")?;
    let phones = keycard_setting(ctx, "keycard.phone-keys")?;
    // One combined page keeps the whole response at <= PAGE_MAX entries
    // instead of paginating each list independently.
    let mut entries: Vec<(Field, Value)> = Vec::new();
    entries.extend(cards.into_iter().map(|v| (Field::Cards, Value::Text(v))));
    entries.extend(phones.into_iter().map(|v| (Field::Phones, Value::Text(v))));
    entries.extend(masters.into_iter().map(|v| (Field::Master, Value::Text(v))));
    let (page_items, next) = page(entries, p.u32_field("cursor"));
    let mut buckets: BTreeMap<Field, Vec<Value>> = BTreeMap::new();
    for (field, value) in page_items {
        buckets.entry(field).or_default().push(value);
    }
    let mut out = vec![
        (
            Value::Text("cards".into()),
            Value::Array(buckets.remove(&Field::Cards).unwrap_or_default()),
        ),
        (
            Value::Text("phones".into()),
            Value::Array(buckets.remove(&Field::Phones).unwrap_or_default()),
        ),
        (
            Value::Text("master".into()),
            Value::Array(buckets.remove(&Field::Master).unwrap_or_default()),
        ),
        (Value::Text("labels".into()), keycard_labels(ctx)),
    ];
    if let Some(next) = next {
        out.push((Value::Text("next".into()), Value::U64(next as u64)));
    }
    Ok(Value::Map(out))
}

/// Which response array a keycard entry belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Cards,
    Phones,
    Master,
}

fn keycard_phone_list(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let phones = keycard_setting(ctx, "keycard.phone-keys")?;
    let (items, next) = page(
        phones.into_iter().map(Value::Text).collect(),
        p.u32_field("cursor"),
    );
    let mut out = vec![(Value::Text("phones".into()), Value::Array(items))];
    if let Some(next) = next {
        out.push((Value::Text("next".into()), Value::U64(next as u64)));
    }
    Ok(Value::Map(out))
}

const RPC_HISTORY_STATUS: &str = "history.status";
const RPC_HISTORY_READ: &str = "history.read";
const RPC_HISTORY_ACK: &str = "history.ack";
const RPC_HISTORY_FLUSH: &str = "history.flush";
const HISTORY_RPC_TIMEOUT_MS: u64 = 2_000;
const HISTORY_READ_LIMIT_MAX: u16 = 28;
const HISTORY_RECORD_LEN: usize = 55;

fn history_call(ctx: &mut RpcCtx, method: &str, payload: &[u8]) -> Result<Vec<u8>, u16> {
    ctx.bus
        .rpc_call(method, payload, HISTORY_RPC_TIMEOUT_MS)
        .map_err(|e| {
            log::debug!("{method} unavailable: {e}");
            E_UNAVAILABLE
        })
}

fn read_u64_le(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn history_status(ctx: &mut RpcCtx) -> Result<Value, u16> {
    let reply = history_call(ctx, RPC_HISTORY_STATUS, &[])?;
    if reply.len() != 32 {
        return Err(E_INTERNAL);
    }
    Ok(crate::ble_cbor::map([
        (
            "oldest",
            Value::U64(read_u64_le(&reply, 0).ok_or(E_INTERNAL)?),
        ),
        (
            "head",
            Value::U64(read_u64_le(&reply, 8).ok_or(E_INTERNAL)?),
        ),
        (
            "cloud_ack",
            Value::U64(read_u64_le(&reply, 16).ok_or(E_INTERNAL)?),
        ),
        (
            "phone_ack",
            Value::U64(read_u64_le(&reply, 24).ok_or(E_INTERNAL)?),
        ),
    ]))
}

fn history_read(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let cursor = p.u64_field("cursor").ok_or(E_INVALID)?;
    let limit = p.u16_field("limit").ok_or(E_INVALID)?;
    if limit > HISTORY_READ_LIMIT_MAX {
        return Err(E_INVALID);
    }
    let mut request = Vec::with_capacity(10);
    request.extend_from_slice(&cursor.to_le_bytes());
    request.extend_from_slice(&limit.to_le_bytes());
    let reply = history_call(ctx, RPC_HISTORY_READ, &request)?;
    if reply.len() < 33 {
        return Err(E_INTERNAL);
    }
    let gap = match reply[0] {
        0 => false,
        1 => true,
        _ => return Err(E_INTERNAL),
    };
    let records = &reply[33..];
    if records.len() % HISTORY_RECORD_LEN != 0 {
        return Err(E_INTERNAL);
    }
    Ok(crate::ble_cbor::map([
        ("gap", Value::Bool(gap)),
        (
            "cursor",
            Value::U64(read_u64_le(&reply, 1).ok_or(E_INTERNAL)?),
        ),
        (
            "next",
            Value::U64(read_u64_le(&reply, 9).ok_or(E_INTERNAL)?),
        ),
        (
            "head",
            Value::U64(read_u64_le(&reply, 17).ok_or(E_INTERNAL)?),
        ),
        (
            "oldest",
            Value::U64(read_u64_le(&reply, 25).ok_or(E_INTERNAL)?),
        ),
        ("records", Value::Bytes(records.to_vec())),
    ]))
}

fn history_ack(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let cursor = p.u64_field("cursor").ok_or(E_INVALID)?;
    history_call(ctx, RPC_HISTORY_ACK, &cursor.to_le_bytes())?;
    Ok(crate::ble_cbor::map([]))
}

fn history_flush(ctx: &mut RpcCtx) -> Result<Value, u16> {
    history_call(ctx, RPC_HISTORY_FLUSH, &[])?;
    Ok(crate::ble_cbor::map([]))
}

fn version(ctx: &mut RpcCtx) -> Result<Value, u16> {
    let system = ctx.bus.state_get(StateKey::System).map_err(|e| {
        log::warn!("reading system state from bus failed: {e}");
        E_UNAVAILABLE
    })?;
    let field = |hash: &scootie_bus::broker::Hash, key: &str| {
        hash.get(key).map(|v| v.to_string()).unwrap_or_default()
    };
    let mdb_hash = ctx.bus.state_get(StateKey::VersionMdb).map_err(|e| {
        log::warn!("reading mdb version state from bus failed: {e}");
        E_UNAVAILABLE
    })?;
    let mdb = Some(field(&mdb_hash, "version_id"))
        .filter(|s| !s.is_empty())
        .or_else(|| Some(field(&system, "mdb-version")).filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let dbc_hash = ctx.bus.state_get(StateKey::VersionDbc).map_err(|e| {
        log::warn!("reading dbc version state from bus failed: {e}");
        E_UNAVAILABLE
    })?;
    let dbc = field(&dbc_hash, "version_id");
    let ota_hash = ctx.bus.state_get(StateKey::Ota).map_err(|e| {
        log::warn!("reading ota state from bus failed: {e}");
        E_UNAVAILABLE
    })?;
    let dbc_installed = field(&ota_hash, "installed-version:dbc");
    Ok(crate::ble_cbor::map([
        ("nrf", Value::Text(field(&system, "nrf-fw-version"))),
        ("mdb", Value::Text(mdb)),
        ("dbc", Value::Text(dbc)),
        ("dbcInstalled", Value::Text(dbc_installed)),
        ("mapVersion", Value::Text(field(&system, "map-version"))),
        ("mapRegion", Value::Text(field(&system, "map-region"))),
        ("mapRoot", Value::Text(field(&system, "map-root"))),
        ("proto", Value::U64(PROTO_VERSION as u64)),
    ]))
}

fn reset_info(ctx: &mut RpcCtx) -> Result<Value, u16> {
    let hash = ctx.bus.state_get(StateKey::PowerManager).map_err(|e| {
        log::warn!("reading power-manager state from bus failed: {e}");
        E_UNAVAILABLE
    })?;
    let num = |key: &str| -> u64 {
        hash.get(key)
            .and_then(|v| v.to_string().parse::<u64>().ok())
            .unwrap_or(0)
    };
    Ok(crate::ble_cbor::map([
        ("reason", Value::U64(num("nrf-reset-reason"))),
        ("count", Value::U64(num("nrf-reset-count"))),
    ]))
}

fn service_mode(ctx: &mut RpcCtx, p: &Value) -> Result<Value, u16> {
    let enabled = p.bool_field("enabled").ok_or(E_INVALID)?;
    let request = if enabled {
        "apply:service"
    } else {
        "clear:service"
    };
    ctx.bus
        .rpc_call(
            scootie_bus::settings::OVERLAY_METHOD,
            request.as_bytes(),
            2_000,
        )
        .map_err(|_| E_UNAVAILABLE)?;
    Ok(crate::ble_cbor::map([]))
}

/// Fill `out` with cryptographic OS randomness via `getrandom(2)` (retrying
/// `EINTR`), falling back to `/dev/urandom` only when the kernel returns
/// `ENOSYS`. Fails closed with `Err(E_INTERNAL)` — never falls back to a
/// predictable PRNG.
pub(crate) fn fill_os_random(out: &mut [u8]) -> Result<(), u16> {
    use std::io::Read;
    let mut filled = 0;
    let mut use_urandom = false;
    while filled < out.len() {
        let dst = &mut out[filled..];
        // SAFETY: `dst` is a valid mutable slice of `dst.len()` bytes.
        let n = unsafe { libc::getrandom(dst.as_mut_ptr().cast(), dst.len(), 0) };
        if n > 0 {
            filled += n as usize;
            continue;
        }
        if n == 0 {
            log::error!("OS random source (getrandom) returned 0 bytes");
            return Err(E_INTERNAL);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ENOSYS) => {
                use_urandom = true;
                break;
            }
            _ => {
                log::error!("OS random source (getrandom) failed: {err}");
                return Err(E_INTERNAL);
            }
        }
    }
    if use_urandom {
        let mut f = std::fs::File::open("/dev/urandom").map_err(|e| {
            log::error!("OS random source (/dev/urandom open) failed: {e}");
            E_INTERNAL
        })?;
        f.read_exact(out).map_err(|e| {
            log::error!("OS random source (/dev/urandom read) failed: {e}");
            E_INTERNAL
        })?;
    }
    Ok(())
}

pub(crate) fn random_entropy() -> Result<[u8; 40], u16> {
    let mut out = [0u8; 40];
    fill_os_random(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_caps_at_32_and_reports_next() {
        let items: Vec<u32> = (0..100).collect();
        let (first, next) = page(items.clone(), None);
        assert_eq!(first.len(), 32);
        assert_eq!(next, Some(32));
        let (second, next) = page(items.clone(), next);
        assert_eq!(second.first(), Some(&32));
        assert_eq!(next, Some(64));
        let (third, next) = page(items.clone(), next);
        assert_eq!(third.len(), 32);
        assert_eq!(next, Some(96));
        let (last, next) = page(items, next);
        assert_eq!(last.len(), 4);
        assert_eq!(next, None);
    }

    #[test]
    fn next_is_absent_on_an_exactly_full_page() {
        let exactly: Vec<u32> = (0..32).collect();
        let (first, next) = page(exactly, None);
        assert_eq!(first.len(), 32);
        assert_eq!(next, None, "32 items is the whole set");
        let extra: Vec<u32> = (0..33).collect();
        let (first, next) = page(extra.clone(), None);
        assert_eq!(first.len(), 32);
        assert_eq!(next, Some(32), "33 items leave one behind");
        let (last, next) = page(extra, next);
        assert_eq!(last, vec![32]);
        assert_eq!(next, None);
    }

    #[test]
    fn schema_doc_matches_rpc_table() {
        // Every method id in the CDDL table has exactly one consts entry.
        let cddl = include_str!("../../../schema/ble-mux.cddl");
        let mut table = Vec::new();
        for line in cddl.lines() {
            let line = line.trim_start_matches(';').trim();
            let Some((id, rest)) = line.split_once(" | ") else {
                continue;
            };
            let Ok(id) = u16::from_str_radix(id.trim_start_matches("0x"), 16) else {
                continue;
            };
            let name = rest.split('|').next().unwrap_or("").trim();
            if name.contains("reserved") || name.is_empty() {
                continue;
            }
            table.push((id, name.to_string()));
        }
        assert!(table.len() > 50, "parsed {} method rows", table.len());
        let parsed = table.len();
        for (id, name) in table {
            let found = METHODS.iter().find(|(m, _, _)| *m == id);
            assert_eq!(
                found.map(|(_, n, _)| *n),
                Some(name.as_str()),
                "id {id:#06x}"
            );
        }
        assert_eq!(
            METHODS.len(),
            parsed,
            "every non-reserved method is in consts.rs"
        );
    }

    #[test]
    fn scope_check_denies_before_any_handler_runs() {
        // An unauthenticated share session holds zero scopes: neither VIEW nor RIDE.
        let session = crate::mux::Session::new(PATH_SHARE, "id", 247);
        assert!(!session.has_scope(SCOPE_VIEW));
        assert!(!session.has_scope(SCOPE_RIDE));
        let scope = METHODS
            .iter()
            .find(|(id, _, _)| *id == M_VEHICLE_UNLOCK)
            .map(|(_, _, scope)| *scope)
            .unwrap();
        assert_eq!(scope, SCOPE_RIDE);
    }

    #[test]
    fn random_entropy_returns_os_random_bytes() {
        let a = random_entropy().expect("OS RNG should succeed");
        let b = random_entropy().expect("OS RNG should succeed");
        assert_ne!(a, b, "two 40-byte OS random draws must not collide");
    }

    #[test]
    fn bus_errors_return_unavailable_instead_of_empty_or_not_found() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-rpc-buserr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(scootie_bus::broker::Broker::new(
            Schema::load(),
            dir.join("settings.toml"),
        ));
        broker.seed_settings().unwrap();
        let stop = scootie_bus::StopHandle::new().unwrap();
        let stop_srv = stop.clone();
        let srv_handle = std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve_listeners(broker, Some(listener), None, stop_srv);
        });

        let mut bus = Client::connect(&socket).unwrap();
        // Shut down the broker and unlink its socket so reconnect also fails.
        stop.stop();
        let _ = srv_handle.join();
        let _ = std::fs::remove_file(&socket);

        let mut session = crate::mux::Session::new(PATH_OWNER, "scooter", 247);
        session.role = crate::mux::Role::Owner;
        session.scopes = SCOPE_ALL;
        let mut telemetry = Telemetry::new().unwrap();
        let mut shares = GrantStore::load(dir.join("grants.json"), 1_000).unwrap();
        let mut bulk = Bulk::new(vec![], crate::mux::DEFAULT_MAX_FRAGMENT);
        let mut events = Vec::new();
        let mut end_session = false;
        let root_password = crate::root_password::RootPasswordPaths::default();

        let mut call = |method: u16, params: Value| {
            let mut ctx = RpcCtx {
                bus: &mut bus,
                session: &mut session,
                telemetry: &mut telemetry,
                shares: &mut shares,
                bulk: &mut bulk,
                scooter_id: "scooter".into(),
                now_ms: 0,
                now_s: 1_000,
                events: &mut events,
                end_session: &mut end_session,
                origin: scootie_bus::Origin::Local,
                root_password: &root_password,
            };
            dispatch(&mut ctx, method, &params)
        };

        assert_eq!(
            call(
                M_SETTINGS_GET,
                crate::ble_cbor::map([(
                    "keys",
                    Value::Array(vec![Value::Text("dashboard.theme".into())]),
                )]),
            ),
            Err(E_UNAVAILABLE),
            "settings.get must propagate bus error as E_UNAVAILABLE"
        );
        assert_eq!(
            call(M_NAV_SAVED_LIST, crate::ble_cbor::map([])),
            Err(E_UNAVAILABLE),
            "navigation.saved_list must propagate bus error as E_UNAVAILABLE"
        );
        assert_eq!(
            call(
                M_NAV_SAVED_DELETE,
                crate::ble_cbor::map([("id", Value::Text("some-uuid".into()))]),
            ),
            Err(E_UNAVAILABLE),
            "navigation.saved_delete must return E_UNAVAILABLE (not false E_NOT_FOUND) on bus error"
        );
        assert_eq!(
            call(M_KEYCARD_LIST, crate::ble_cbor::map([])),
            Err(E_UNAVAILABLE),
            "keycard.list must propagate bus error as E_UNAVAILABLE"
        );
        assert_eq!(
            call(M_KEYCARD_PHONE_LIST, crate::ble_cbor::map([])),
            Err(E_UNAVAILABLE),
            "keycard.phone_list must propagate bus error as E_UNAVAILABLE"
        );
        assert_eq!(
            call(M_SYSTEM_VERSION, crate::ble_cbor::map([])),
            Err(E_UNAVAILABLE),
            "system.version must propagate bus error as E_UNAVAILABLE"
        );
        assert_eq!(
            call(M_SYSTEM_RESET_INFO, crate::ble_cbor::map([])),
            Err(E_UNAVAILABLE),
            "system.reset_info must propagate bus error as E_UNAVAILABLE"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_reports_installed_map_metadata_from_system_state() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-rpc-version-map-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(scootie_bus::broker::Broker::new(
            Schema::load(),
            dir.join("settings.toml"),
        ));
        broker.seed_settings().unwrap();
        let stop = scootie_bus::StopHandle::new().unwrap();
        let stop_srv = stop.clone();
        let srv_handle = std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve_listeners(broker, Some(listener), None, stop_srv);
        });

        let mut bus = Client::connect(&socket).unwrap();
        bus.state_push(
            StateKey::System,
            &[("nrf-fw-version".to_string(), Val::Text("v2.8.0".into()))],
        )
        .unwrap();
        let mut session = crate::mux::Session::new(PATH_OWNER, "scooter", 247);
        session.role = crate::mux::Role::Owner;
        session.scopes = SCOPE_ALL;
        let mut telemetry = Telemetry::new().unwrap();
        let mut shares = GrantStore::load(dir.join("grants.json"), 1_000).unwrap();
        let mut bulk = Bulk::new(vec![], crate::mux::DEFAULT_MAX_FRAGMENT);
        let mut events = Vec::new();
        let mut end_session = false;
        let root_password = crate::root_password::RootPasswordPaths::default();
        let mut call = |bus: &mut Client| {
            let mut ctx = RpcCtx {
                bus,
                session: &mut session,
                telemetry: &mut telemetry,
                shares: &mut shares,
                bulk: &mut bulk,
                scooter_id: "scooter".into(),
                now_ms: 0,
                now_s: 1_000,
                events: &mut events,
                end_session: &mut end_session,
                origin: scootie_bus::Origin::Local,
                root_password: &root_password,
            };
            dispatch(&mut ctx, M_SYSTEM_VERSION, &crate::ble_cbor::map([]))
        };

        let missing = call(&mut bus).unwrap();
        assert_eq!(missing.text_field("nrf"), Some("v2.8.0"));
        assert_eq!(missing.text_field("mapVersion"), Some(""));
        assert_eq!(missing.text_field("mapRegion"), Some(""));
        assert_eq!(missing.text_field("mapRoot"), Some(""));
        assert_eq!(missing.text_field("dbcInstalled"), Some(""));

        bus.state_push(
            StateKey::System,
            &[
                ("map-version".to_string(), Val::Text("2026.12.01".into())),
                ("map-region".to_string(), Val::Text("bb".into())),
                ("map-root".to_string(), Val::Text("abc123".into())),
            ],
        )
        .unwrap();
        bus.state_push(
            StateKey::Ota,
            &[(
                "installed-version:dbc".to_string(),
                Val::Text("v1.4.0".into()),
            )],
        )
        .unwrap();
        let present = call(&mut bus).unwrap();
        assert_eq!(present.text_field("mapVersion"), Some("2026.12.01"));
        assert_eq!(present.text_field("mapRegion"), Some("bb"));
        assert_eq!(present.text_field("mapRoot"), Some("abc123"));
        assert_eq!(present.text_field("dbcInstalled"), Some("v1.4.0"));

        stop.stop();
        let _ = srv_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_set_maps_validation_errors_to_invalid_and_not_ready_to_unavailable() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-rpc-settings-err-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(scootie_bus::broker::Broker::new(
            Schema::load(),
            dir.join("settings.toml"),
        ));
        let broker_seed = Arc::clone(&broker);
        let stop = scootie_bus::StopHandle::new().unwrap();
        let stop_srv = stop.clone();
        let srv_handle = std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve_listeners(broker, Some(listener), None, stop_srv);
        });

        let mut bus = Client::connect(&socket).unwrap();
        let mut session = crate::mux::Session::new(PATH_OWNER, "scooter", 247);
        session.role = crate::mux::Role::Owner;
        session.scopes = SCOPE_ALL;
        let mut telemetry = Telemetry::new().unwrap();
        let mut shares = GrantStore::load(dir.join("grants.json"), 1_000).unwrap();
        let mut bulk = Bulk::new(vec![], crate::mux::DEFAULT_MAX_FRAGMENT);
        let mut events = Vec::new();
        let mut end_session = false;
        let root_password = crate::root_password::RootPasswordPaths::default();

        let mut call_set = |key: &str, value: &str| {
            let mut ctx = RpcCtx {
                bus: &mut bus,
                session: &mut session,
                telemetry: &mut telemetry,
                shares: &mut shares,
                bulk: &mut bulk,
                scooter_id: "scooter".into(),
                now_ms: 0,
                now_s: 1_000,
                events: &mut events,
                end_session: &mut end_session,
                origin: scootie_bus::Origin::Local,
                root_password: &root_password,
            };
            dispatch(
                &mut ctx,
                M_SETTINGS_SET,
                &crate::ble_cbor::map([
                    ("key", Value::Text(key.into())),
                    ("value", Value::Text(value.into())),
                ]),
            )
        };

        // Before settings are seeded, broker returns "settings not ready" -> E_UNAVAILABLE.
        assert_eq!(
            call_set("dashboard.theme", "dark"),
            Err(E_UNAVAILABLE),
            "unseeded settings store must report E_UNAVAILABLE"
        );

        // Once seeded, a schema validation rejection must report E_INVALID.
        broker_seed.seed_settings().unwrap();
        assert_eq!(
            call_set("dashboard.theme", "definitely-not-a-valid-theme"),
            Err(E_INVALID),
            "schema validation rejection must report E_INVALID"
        );

        // Shut down broker -> transport failure must report E_UNAVAILABLE.
        stop.stop();
        let _ = srv_handle.join();
        let _ = std::fs::remove_file(&socket);
        assert_eq!(
            call_set("dashboard.theme", "dark"),
            Err(E_UNAVAILABLE),
            "transport error must report E_UNAVAILABLE"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
