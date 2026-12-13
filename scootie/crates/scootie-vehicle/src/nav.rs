//! Single-destination navigation and persistent saved locations.
//!
//! Navigation lives in the broker's `Navigation` state hash and resets on boot.
//! Saved locations live in the broker's `Settings` capability under
//! `dashboard.saved-locations.N.*`. `scootie-vehicle` hosts the five RPC
//! methods (`navigation.destination.{set,clear}` and
//! `settings:destinations.destination.{save,delete,touch}`), heals missing or
//! malformed saved-location UUIDs on startup, and publishes the initial empty
//! `Navigation` projection.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Invoke;
pub use scootie_bus::is_canonical_uuid as valid_uuid;
use scootie_bus::state_keys_capnp::StateKey;
use serde::{Deserialize, Serialize};

use crate::bus::Bus;

pub const NAV_CHANNEL: &str = "navigation";
pub const DEST_CHANNEL: &str = "settings:destinations";
const MAX_LOCATIONS: i64 = 30;
const SETTINGS_SHORTCUT_ITEMS: &str = "dashboard.shortcut-menu.items";
const RECORD_PREFIX: &str = "dashboard.saved-locations";

/// Every navigation and saved-location RPC method registered by `scootie-vehicle`.
pub const RPC_METHODS: &[&str] = &[
    "navigation.destination.set",
    "navigation.destination.clear",
    "settings:destinations.destination.save",
    "settings:destinations.destination.delete",
    "settings:destinations.destination.touch",
];

pub fn method(channel: &str, name: &str) -> String {
    format!("{channel}.{name}")
}

fn channel_method<'a>(method: &'a str, channel: &str) -> Option<&'a str> {
    method.strip_prefix(channel)?.strip_prefix('.')
}

pub fn is_navigation(method: &str) -> bool {
    channel_method(method, NAV_CHANNEL).is_some()
}

pub fn is_builtin(method: &str) -> bool {
    is_navigation(method) || channel_method(method, DEST_CHANNEL).is_some()
}

/// Startup hook run by `scootie-vehicle`: heal missing/invalid saved-location
/// UUIDs in `Settings`, publish the initial empty `Navigation` projection, and
/// register all navigation/destination RPC handlers with the broker.
pub fn startup(bus: &mut dyn Bus) {
    match bus.state_get_fresh(StateKey::Settings) {
        Ok(old) => {
            let mut next = old.clone();
            if heal_settings(&mut next) {
                let ops = diff_hash(&old, &next);
                if !ops.is_empty() {
                    if let Err(e) = bus.state_push(StateKey::Settings, &ops) {
                        log::warn!("nav: failed to persist healed saved-location UUIDs: {e}");
                    }
                }
            }
        }
        Err(e) => log::warn!("nav: failed to read settings for UUID healing: {e}"),
    }

    if let Err(e) = bus.state_push(StateKey::Navigation, &projection(None)) {
        log::warn!("nav: failed to publish initial empty navigation state: {e}");
    }

    for &rpc in RPC_METHODS {
        if let Err(e) = bus.rpc_register(rpc) {
            log::warn!("nav: failed to register RPC {rpc}: {e}");
        }
    }
}

/// Non-blockingly drain and serve all pending navigation/destination RPC
/// invocations routed to this connection.
pub fn drain_rpcs(bus: &mut dyn Bus) {
    loop {
        match bus.try_next_invoke() {
            Ok(Some(invoke)) => handle_invoke(bus, &invoke),
            Ok(None) => break,
            Err(e) => {
                log::debug!("nav: try_next_invoke stopped: {e}");
                break;
            }
        }
    }
}

/// Handle one routed RPC invocation and send its reply to the broker.
pub fn handle_invoke(bus: &mut dyn Bus, invoke: &Invoke) {
    let result: Result<Vec<u8>, String> = if is_navigation(&invoke.method) {
        navigation_call(&invoke.method, &invoke.payload).and_then(|fields| {
            bus.state_push(StateKey::Navigation, &fields)
                .map(|_| b"{}".to_vec())
                .map_err(|e| e.to_string())
        })
    } else if channel_method(&invoke.method, DEST_CHANNEL).is_some() {
        bus.state_get_fresh(StateKey::Settings)
            .map_err(|e| e.to_string())
            .and_then(|old| {
                let mut next = old.clone();
                let reply = destination_call(&mut next, &invoke.method, &invoke.payload)?;
                let ops = diff_hash(&old, &next);
                if !ops.is_empty() {
                    bus.state_push(StateKey::Settings, &ops)
                        .map_err(|e| e.to_string())?;
                }
                Ok(reply)
            })
    } else {
        Err(format!("unknown method: {}", invoke.method))
    };

    let reply_res = match result {
        Ok(payload) => bus.rpc_reply(invoke.call_id, &payload, ""),
        Err(err) => bus.rpc_reply(invoke.call_id, &[], &err),
    };
    if let Err(e) = reply_res {
        log::warn!(
            "nav: failed to reply to {} (call {}): {e}",
            invoke.method,
            invoke.call_id
        );
    }
}

/// Compute the minimal `(key, Val)` diff transforming `old` into `next`, using
/// [`Val::Absent`] for deleted keys.
fn diff_hash(old: &Hash, next: &Hash) -> Vec<(String, Val)> {
    let mut ops = Vec::new();
    for (k, v) in next {
        if old.get(k) != Some(v) {
            ops.push((k.clone(), v.clone()));
        }
    }
    for k in old.keys() {
        if !next.contains_key(k) {
            ops.push((k.clone(), Val::Absent));
        }
    }
    ops
}

#[derive(Debug, Deserialize)]
pub struct Destination {
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub label: String,
}

/// Validate before publishing any fields, so a malformed command leaves the
/// current destination untouched. Coordinates are required, never defaulted.
pub fn navigation_call(method: &str, payload: &[u8]) -> Result<Vec<(String, Val)>, String> {
    let destination = match channel_method(method, NAV_CHANNEL) {
        Some("destination.set") => {
            let d: Destination = decode(payload)?;
            if !d.lat.is_finite()
                || !d.lon.is_finite()
                || !(-90.0..=90.0).contains(&d.lat)
                || !(-180.0..=180.0).contains(&d.lon)
            {
                return Err("invalid destination coordinates".into());
            }
            Some(d)
        }
        Some("destination.clear") => {
            let _: EmptyResponse = decode(payload)?;
            None
        }
        _ => return Err(format!("unknown method: {method}")),
    };
    Ok(projection(destination.as_ref()))
}

pub fn projection(destination: Option<&Destination>) -> Vec<(String, Val)> {
    let values = match destination {
        Some(d) => [
            format!("{:.6},{:.6}", d.lat, d.lon),
            format!("{:.6}", d.lat),
            format!("{:.6}", d.lon),
            d.label.clone(),
            timestamp(),
        ],
        None => Default::default(),
    };
    [
        "destination",
        "latitude",
        "longitude",
        "address",
        "timestamp",
    ]
    .into_iter()
    .zip(values)
    .map(|(k, v)| (k.into(), Val::Text(v)))
    .collect()
}

// ------------------------------------------------------------ destinations --

#[derive(Debug, Deserialize)]
pub struct SaveRequest {
    #[serde(default)]
    pub id: Option<i64>,
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub label: String,
}

#[derive(Serialize)]
struct SaveResponse {
    id: i64,
    uuid: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct IdRequest {
    pub id: i64,
}

#[derive(Serialize, Deserialize)]
struct EmptyResponse {}

/// One destination call. The settings hash is mutated in place; the caller
/// applies the difference to the broker state (and persists it).
pub fn destination_call(
    settings: &mut Hash,
    method: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let name =
        channel_method(method, DEST_CHANNEL).ok_or_else(|| format!("unknown method: {method}"))?;
    let reply = match name {
        "destination.save" => {
            serde_json::to_vec(&save(settings, decode(payload)?)?).map_err(|e| e.to_string())?
        }
        "destination.delete" => {
            delete(settings, decode(payload)?)?;
            serde_json::to_vec(&EmptyResponse {}).map_err(|e| e.to_string())?
        }
        "destination.touch" => {
            touch(settings, decode(payload)?)?;
            serde_json::to_vec(&EmptyResponse {}).map_err(|e| e.to_string())?
        }
        other => return Err(format!("unknown method: {other}")),
    };
    Ok(reply)
}

fn save(settings: &mut Hash, req: SaveRequest) -> Result<SaveResponse, String> {
    if !req.latitude.is_finite()
        || !req.longitude.is_finite()
        || !(-90.0..=90.0).contains(&req.latitude)
        || !(-180.0..=180.0).contains(&req.longitude)
    {
        return Err("invalid destination coordinates".into());
    }
    let mut slot = -1;
    if let Some(id) = req.id {
        slot = id;
        if !(0..MAX_LOCATIONS).contains(&slot) {
            return Err(format!("location id {slot} out of range"));
        }
    }
    if slot < 0 {
        slot = first_free_slot(settings);
        if slot < 0 {
            return Err("all saved-location slots are full".to_string());
        }
    }
    let prefix = record_prefix(slot);
    let mut uuid = setting(settings, &format!("{prefix}.uuid"));
    if !valid_uuid(&uuid) {
        uuid = new_uuid()?;
    }
    let now = timestamp();
    let mut created_at = setting(settings, &format!("{prefix}.created-at"));
    if created_at.is_empty() {
        created_at = now.clone();
    }
    set_setting(
        settings,
        &format!("{prefix}.latitude"),
        format!("{:.7}", req.latitude),
    );
    set_setting(
        settings,
        &format!("{prefix}.longitude"),
        format!("{:.7}", req.longitude),
    );
    set_setting(settings, &format!("{prefix}.label"), req.label);
    set_setting(settings, &format!("{prefix}.uuid"), uuid.clone());
    set_setting(settings, &format!("{prefix}.created-at"), created_at);
    set_setting(settings, &format!("{prefix}.last-used-at"), now);
    Ok(SaveResponse { id: slot, uuid })
}

fn delete(settings: &mut Hash, req: IdRequest) -> Result<(), String> {
    if !(0..MAX_LOCATIONS).contains(&req.id) {
        return Err(format!("location id {} out of range", req.id));
    }
    let prefix = record_prefix(req.id);
    // Prune before mutating: a failing prune leaves the record retryable.
    let uuid = setting(settings, &format!("{prefix}.uuid"));
    if !uuid.is_empty() {
        prune_shortcut_item(settings, &uuid)?;
    }
    let fields: Vec<String> = settings
        .keys()
        .filter(|k| k.starts_with(&format!("{prefix}.")))
        .cloned()
        .collect();
    for field in fields {
        settings.remove(&field);
    }
    Ok(())
}

fn touch(settings: &mut Hash, req: IdRequest) -> Result<(), String> {
    if !(0..MAX_LOCATIONS).contains(&req.id) {
        return Err(format!("location id {} out of range", req.id));
    }
    let prefix = record_prefix(req.id);
    if setting(settings, &format!("{prefix}.latitude")).is_empty() {
        return Err(format!("location {} not found", req.id));
    }
    set_setting(settings, &format!("{prefix}.last-used-at"), timestamp());
    Ok(())
}

/// Drop every destination token for `uuid` from the shortcut-menu items list so
/// a deleted record cannot stay selectable.
fn prune_shortcut_item(settings: &mut Hash, uuid: &str) -> Result<(), String> {
    let raw = setting(settings, SETTINGS_SHORTCUT_ITEMS);
    if raw.is_empty() {
        return Ok(());
    }
    let Ok(items) = serde_json::from_str::<Vec<String>>(&raw) else {
        // An invalid list is repaired by schema validation, not here.
        return Ok(());
    };
    let kept: Vec<String> = items
        .iter()
        .filter(|item| {
            let parts: Vec<&str> = item.split(':').collect();
            !(parts.len() == 3 && parts[0] == "destination" && parts[1].eq_ignore_ascii_case(uuid))
        })
        .cloned()
        .collect();
    if kept.len() == items.len() {
        return Ok(());
    }
    let encoded =
        serde_json::to_string(&kept).map_err(|e| format!("encode shortcut items: {e}"))?;
    set_setting(settings, SETTINGS_SHORTCUT_ITEMS, encoded);
    Ok(())
}

/// The saved-location record prefix (`dashboard.saved-locations.N`) named by an
/// occupied record's latitude key. A record without coordinates is not a
/// record (`destination.HealUUIDs`).
fn occupied_record(key: &str) -> Option<&str> {
    let index = key
        .strip_prefix(RECORD_PREFIX)?
        .strip_prefix('.')?
        .strip_suffix(".latitude")?;
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(&key[..key.len() - ".latitude".len()])
}

/// `destination.HealUUIDs`: assign a UUID to every occupied saved-location
/// record hydrated without a valid one, leaving its other fields untouched.
/// Reports whether anything changed, so the caller persists the repair.
pub fn heal_uuids(settings: &mut Hash) -> bool {
    let records: Vec<String> = settings
        .keys()
        .filter_map(|key| occupied_record(key))
        .map(str::to_string)
        .collect();
    let mut healed = false;
    for record in records {
        let uuid_key = format!("{record}.uuid");
        if valid_uuid(&setting(settings, &uuid_key)) {
            continue;
        }
        match new_uuid() {
            Ok(uuid) => {
                set_setting(settings, &uuid_key, uuid);
                healed = true;
            }
            Err(e) => log::warn!("saved location identity repair failed: {e}"),
        }
    }
    healed
}

/// Startup repair for the saved-location records: heal missing/invalid UUIDs
/// only. `destination.delete` is the sole place the provider prunes shortcut
/// tokens, and it prunes only the deleted record's UUID.
pub fn heal_settings(settings: &mut Hash) -> bool {
    heal_uuids(settings)
}

fn first_free_slot(settings: &Hash) -> i64 {
    for i in 0..MAX_LOCATIONS {
        if setting(settings, &format!("{}.latitude", record_prefix(i))).is_empty() {
            return i;
        }
    }
    -1
}

fn record_prefix(id: i64) -> String {
    format!("{RECORD_PREFIX}.{id}")
}

// ------------------------------------------------------------------ shared --

fn decode<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T, String> {
    serde_json::from_slice(payload).map_err(|e| decode_error_text(&e))
}

/// Format a JSON decoder error with a `decode request: ` prefix and without
/// serde's line/column suffix.
fn decode_error_text(e: &serde_json::Error) -> String {
    if e.is_eof() {
        return "decode request: unexpected end of JSON input".to_string();
    }
    let text = e.to_string();
    let text = text.split(" at line ").next().unwrap_or(&text);
    format!("decode request: {text}")
}

fn setting(settings: &Hash, key: &str) -> String {
    settings.get(key).map(|v| v.to_string()).unwrap_or_default()
}

fn set_setting(settings: &mut Hash, key: &str, value: String) {
    settings.insert(key.to_string(), Val::Text(value));
}

/// Current UTC timestamp formatted as RFC 3339 at second resolution.
pub fn timestamp() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A random RFC 4122 version 4 UUID in canonical form (`destination.NewUUID`).
pub fn new_uuid() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("generate uuid: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../tests/unit/nav.rs"]
mod tests;
