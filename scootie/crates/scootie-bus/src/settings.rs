//! The broker's settings capability.
//!
//! The broker owns the single global settings set, its schema and defaults,
//! seeds it from `/data/settings.toml` at boot, and persists every accepted
//! write back to that file. The types and defaults come from the generated
//! schema (`scootie/schema/settings.capnp`), so validation at the boundary and
//! the schema cannot drift apart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::settings_capnp::{self, ScalarKind};

/// The broker RPC for applying/clearing the service-mode settings overlay.
pub const OVERLAY_METHOD: &str = "settings:overlay";
/// The read-only UI/keycard gate key the overlay owns internally.
pub const OVERLAY_STATUS: &str = "dashboard.service-mode-active";
/// Service-mode overlay fields: six keys captured before apply and restored on clear.
pub const OVERLAY_FIELDS: [(&str, &str); 6] = [
    ("scooter.auto-standby-seconds", "0"),
    ("pm.hibernation-timer", "0"),
    ("pm.default-state", "run"),
    ("alarm.enabled", "false"),
    ("scooter.usb0-policy", "always-on"),
    ("scooter.handlebar-unlocked", "true"),
];
pub const OVERLAY_APPLY: &str = "apply:service";
pub const OVERLAY_CLEAR: &str = "clear:service";

/// The forced value for one overlaid key, if it is in the overlay.
pub(crate) fn overlay_value(key: &str) -> Option<&'static str> {
    OVERLAY_FIELDS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Str,
    Int,
    Bool,
    Float,
}

#[derive(Clone, Debug)]
pub struct Def {
    pub kind: Kind,
    pub default: String,
    pub has_default: bool,
    /// Never read from or written to TOML.
    pub transient: bool,
    pub read_only: bool,
    pub values: Vec<String>,
    /// Optional numeric bounds (integers/floats in their own unit, durations
    /// in seconds).
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Requires an absolute URL when set.
    pub url: bool,
    /// Requires duration syntax (e.g. `10s`, `6h`), with bounds in seconds.
    pub duration: bool,
    /// Named custom string format validator (e.g. `"shortcut-items"`).
    pub format: String,
}

#[derive(Clone)]
pub struct Schema {
    defs: BTreeMap<String, Def>,
    sections: BTreeSet<String>,
}

impl Schema {
    /// Build from the generated schema const. Panics only on a corrupt
    /// generated constant, which a build error would have caught.
    pub fn load() -> Schema {
        let mut defs = BTreeMap::new();
        let mut sections = BTreeSet::new();
        let list = settings_capnp::DEFAULTS
            .get()
            .expect("settings schema const");
        for d in list.iter() {
            let key = d
                .get_key()
                .expect("key")
                .to_str()
                .expect("utf8")
                .to_string();
            let kind = match d.get_kind().expect("kind") {
                ScalarKind::Str => Kind::Str,
                ScalarKind::Integer => Kind::Int,
                ScalarKind::Boolean => Kind::Bool,
                ScalarKind::Floating => Kind::Float,
            };
            let values = d
                .get_values()
                .expect("values")
                .iter()
                .map(|v| v.expect("value").to_str().expect("utf8").to_string())
                .collect();
            if let Some(sec) = key.split('.').next() {
                sections.insert(sec.to_string());
            }
            defs.insert(
                key,
                Def {
                    kind,
                    default: d
                        .get_default_text()
                        .expect("default")
                        .to_str()
                        .expect("utf8")
                        .to_string(),
                    has_default: d.get_has_default(),
                    transient: d.get_transient(),
                    read_only: d.get_read_only(),
                    values,
                    min: d.get_has_min().then(|| d.get_min()),
                    max: d.get_has_max().then(|| d.get_max()),
                    url: d.get_url(),
                    duration: d.get_duration(),
                    format: d
                        .get_format()
                        .expect("format")
                        .to_str()
                        .expect("utf8")
                        .to_string(),
                },
            );
        }
        Schema { defs, sections }
    }

    pub fn defs(&self) -> &BTreeMap<String, Def> {
        &self.defs
    }

    pub fn get(&self, key: &str) -> Option<&Def> {
        self.defs.get(key)
    }

    pub fn sections(&self) -> &BTreeSet<String> {
        &self.sections
    }

    /// Defaults for every key that carries one. Transient keys hydrate into
    /// runtime state at boot and are excluded only on the persist path.
    pub fn defaults(&self) -> BTreeMap<String, String> {
        self.defs
            .iter()
            .filter(|(_, d)| d.has_default)
            .map(|(k, d)| (k.clone(), d.default.clone()))
            .collect()
    }

    /// Reject an unknown key, a value that does not parse as its schema kind,
    /// an enum value outside `values`, or a read-only key at the boundary —
    /// never writing it to state or `/data/settings.toml`.
    pub fn validate(&self, key: &str, value: &str) -> Result<(), String> {
        // Indexed records (saved locations) are dynamic keys, not schema
        // entries: validate every `<family>.<index>.<field>` write against the
        // same field shape as slot 0.
        let indexed;
        let def = match self.defs.get(key) {
            Some(d) => d,
            None => {
                indexed = indexed_record_def(key)
                    .ok_or_else(|| format!("unknown settings key: {key}"))?;
                &indexed
            }
        };
        if def.read_only {
            return Err(format!("settings key is read-only: {key}"));
        }
        match def.kind {
            Kind::Str => {}
            Kind::Int => {
                let n = value
                    .parse::<i64>()
                    .map_err(|_| format!("{key}: not an integer: {value:?}"))?;
                check_bounds(key, def, n as f64)?;
            }
            Kind::Bool => {
                if value != "true" && value != "false" {
                    return Err(format!("{key}: not a boolean: {value:?}"));
                }
            }
            Kind::Float => {
                let f = value
                    .parse::<f64>()
                    .map_err(|_| format!("{key}: not a float: {value:?}"))?;
                if !f.is_finite() {
                    return Err(format!("{key}: not a finite float: {value:?}"));
                }
                check_bounds(key, def, f)?;
            }
        }
        if def.duration {
            let secs = parse_duration_secs(value)
                .ok_or_else(|| format!("{key}: not a duration: {value:?}"))?;
            check_bounds(key, def, secs)?;
        }
        if def.url && !value.is_empty() && !is_absolute_url(value) {
            return Err(format!("{key}: not an absolute URL: {value:?}"));
        }
        if !def.values.is_empty() && !def.values.iter().any(|v| v == value) {
            return Err(format!("{key}: value {value:?} is not allowed"));
        }
        match def.format.as_str() {
            "" => {}
            "shortcut-items" => validate_shortcut_items(value)?,
            // Reject unknown format names rather than silently accepting them.
            other => return Err(format!("{key}: unsupported setting format {other:?}")),
        }
        Ok(())
    }
}

type IndexedFieldSpec = (&'static str, Kind, Option<(f64, f64)>);

/// The saved-location family and its per-field shape (bounds match slot 0).
const INDEXED_RECORDS: [(&str, &[IndexedFieldSpec]); 1] = [(
    "dashboard.saved-locations.",
    &[
        ("uuid", Kind::Str, None),
        ("label", Kind::Str, None),
        ("latitude", Kind::Float, Some((-90.0, 90.0))),
        ("longitude", Kind::Float, Some((-180.0, 180.0))),
        ("created-at", Kind::Str, None),
        ("last-used-at", Kind::Str, None),
    ],
)];

/// Resolve a dynamic `<family>.<numeric index>.<field>` key to its type/bounds.
fn indexed_record_def(key: &str) -> Option<Def> {
    let (fields, rest) = INDEXED_RECORDS
        .iter()
        .find_map(|(prefix, fields)| key.strip_prefix(prefix).map(|rest| (*fields, rest)))?;
    let (index, field) = rest.split_once('.')?;
    // Indexed record slots must be ASCII digits only.
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (_, kind, bounds) = fields.iter().find(|(name, _, _)| *name == field)?;
    Some(Def {
        kind: *kind,
        default: String::new(),
        has_default: false,
        transient: false,
        read_only: false,
        values: Vec::new(),
        min: bounds.map(|b| b.0),
        max: bounds.map(|b| b.1),
        url: false,
        duration: false,
        format: String::new(),
    })
}

/// Client-side setting value validation used before issuing a bus write.
/// The broker's [`Schema::validate`] remains the enforcing second line.
pub fn client_value_error(def: &Def, value: &str) -> Option<String> {
    if def.format == "shortcut-items" && validate_shortcut_items(value).is_err() {
        return Some("invalid shortcut items".to_string());
    }
    match def.kind {
        Kind::Bool => {
            if value != "true" && value != "false" {
                return Some("invalid bool".to_string());
            }
        }
        Kind::Int => {
            let Ok(n) = value.parse::<i64>() else {
                return Some("invalid int".to_string());
            };
            if out_of_bounds(def, n as f64) {
                return Some("out of range".to_string());
            }
        }
        Kind::Float => {
            let Ok(n) = value.parse::<f64>() else {
                return Some("invalid float".to_string());
            };
            if !n.is_finite() {
                return Some("invalid float".to_string());
            }
            if out_of_bounds(def, n) {
                return Some("out of range".to_string());
            }
        }
        Kind::Str => {}
    }
    if !def.values.is_empty() && !def.values.iter().any(|v| v == value) {
        return Some("invalid enum".to_string());
    }
    if def.url && !is_http_url(value) {
        return Some("invalid url".to_string());
    }
    if def.duration && parse_duration_secs(value).is_none() {
        return Some("invalid duration".to_string());
    }
    None
}

fn out_of_bounds(def: &Def, value: f64) -> bool {
    !value.is_finite()
        || def.min.is_some_and(|min| value < min)
        || def.max.is_some_and(|max| value > max)
}

/// Check for an absolute `http`/`https` URL with a non-empty authority.
fn is_http_url(value: &str) -> bool {
    if value
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    else {
        return false;
    };
    !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()
}

fn check_bounds(key: &str, def: &Def, value: f64) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!("{key}: value {value} is not finite"));
    }
    if let Some(min) = def.min {
        if value < min {
            return Err(format!("{key}: value {value} is below minimum {min}"));
        }
    }
    if let Some(max) = def.max {
        if value > max {
            return Err(format!("{key}: value {value} is above maximum {max}"));
        }
    }
    Ok(())
}

/// Parse a duration string (`ns`, `us`, `ms`, `s`, `m`, `h`) into seconds.
/// No overflow detection beyond f64 — bounds still reject an out-of-range result.
fn parse_duration_secs(value: &str) -> Option<f64> {
    let b = value.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        neg = b[i] == b'-';
        i += 1;
    }
    if i == b.len() {
        return None;
    }
    if &value[i..] == "0" {
        return Some(0.0);
    }
    let mut total = 0.0;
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
        let num: f64 = std::str::from_utf8(&b[start..i]).ok()?.parse().ok()?;
        let unit_start = i;
        while i < b.len() && b[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult = match &value[unit_start..i] {
            "ns" => 1e-9,
            "us" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += num * mult;
        any = true;
    }
    any.then_some(if neg { -total } else { total })
}

/// An absolute URI: `scheme ":" rest`, non-empty, no whitespace or control
/// bytes.
fn is_absolute_url(value: &str) -> bool {
    if value
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
        && !rest.is_empty()
}

// --------------------------------------------------- custom string formats --

const MAX_SHORTCUT_ITEMS: usize = 64;
const SHORTCUT_ACTIONS: [&str; 7] = [
    "view",
    "theme",
    "debug-overlay",
    "motion-debug",
    "route-overview",
    "skip-stop",
    "stop-navigation",
];

/// `dashboard.shortcut-menu.items`: a JSON array of action ids and
/// `destination:<uuid>:<icon>` tokens, deduplicated on action id / uuid.
fn validate_shortcut_items(value: &str) -> Result<(), String> {
    let items: Option<Vec<String>> = serde_json::from_str(value)
        .map_err(|e| format!("shortcut items must be a JSON array of strings: {e}"))?;
    let items = items.unwrap_or_default();
    if items.len() > MAX_SHORTCUT_ITEMS {
        return Err(format!(
            "shortcut items has {} entries, max is {MAX_SHORTCUT_ITEMS}",
            items.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for item in &items {
        let identity = shortcut_item_identity(item)?;
        if !seen.insert(identity.clone()) {
            return Err(format!("duplicate shortcut item {identity:?}"));
        }
    }
    Ok(())
}

fn shortcut_item_identity(item: &str) -> Result<String, String> {
    if item.is_empty() {
        return Err("empty shortcut item".to_string());
    }
    if let Some(rest) = item.strip_prefix("destination:") {
        let (uuid, icon) = rest.split_once(':').ok_or_else(|| {
            format!("destination shortcut {item:?} must be destination:<uuid>:<icon>")
        })?;
        if icon.is_empty() || icon.contains(':') {
            return Err(format!(
                "destination shortcut {item:?} must be destination:<uuid>:<icon>"
            ));
        }
        if !is_canonical_uuid(uuid) {
            return Err(format!(
                "destination shortcut {item:?} has a malformed uuid"
            ));
        }
        if !matches!(icon, "home" | "work" | "favorite" | "place") {
            return Err(format!("unknown destination icon {icon:?}"));
        }
        return Ok(format!("destination:{}", uuid.to_ascii_lowercase()));
    }
    if SHORTCUT_ACTIONS.contains(&item) {
        Ok(item.to_string())
    } else {
        Err(format!("unknown shortcut item {item:?}"))
    }
}

fn is_canonical_uuid(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Read `/data/settings.toml` and flatten it to dotted keys.
///
/// An absent file, empty file, or empty section returns no overrides so the
/// state is seeded purely from schema defaults. Unknown top-level sections are
/// ignored.
pub fn load_overrides(path: &Path, schema: &Schema) -> Result<BTreeMap<String, String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let root: toml::map::Map<String, toml::Value> =
        toml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    let mut out = BTreeMap::new();
    for (section, val) in &root {
        if !schema.sections().contains(section) {
            continue;
        }
        flatten(section, val, &mut out);
    }
    Ok(out)
}

fn flatten(prefix: &str, v: &toml::Value, out: &mut BTreeMap<String, String>) {
    match v {
        toml::Value::Table(t) => {
            for (k, val) in t {
                flatten(&format!("{prefix}.{k}"), val, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), scalar_to_string(other));
        }
    }
}

fn scalar_to_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(d) => d.to_string(),
        // Arrays are only reachable for keys the schema does not mark transient;
        // revision 1 has one such key and no scenario reads it. Carried as TOML
        // text rather than a second JSON codec — a named ceiling.
        other => format!("{other:?}"),
    }
}

/// Write the settings state back to `/data/settings.toml`, atomically
/// (temp file + fsync + rename + directory fsync). Credential/checkpoint
/// acknowledgments must survive power loss, not merely a process restart.
///
/// Values are rendered in their schema kind (bare ints/bools, quoted strings)
/// so a rewritten file keeps the shape a hand-written one has. Transient keys
/// are excluded from TOML persistence.
pub fn save(state: &BTreeMap<String, String>, schema: &Schema, path: &Path) -> Result<(), String> {
    let mut root = toml::map::Map::new();
    for (key, value) in state {
        let indexed;
        let def = match schema.get(key) {
            Some(d) if !d.transient => d,
            Some(_) => continue,
            // Indexed records are persisted even though they have no schema row.
            None => match indexed_record_def(key) {
                Some(d) => {
                    indexed = d;
                    &indexed
                }
                None => continue,
            },
        };
        let segs: Vec<&str> = key.split('.').collect();
        if segs.len() < 2 {
            continue;
        }
        let typed = match def.kind {
            Kind::Int => match value.parse::<i64>() {
                Ok(i) => toml::Value::Integer(i),
                Err(_) => continue,
            },
            Kind::Bool => toml::Value::Boolean(value == "true"),
            // Persist floats as their formatted string so fixed precision
            // survives a restart; the schema still validates the text on load.
            Kind::Float => toml::Value::String(value.clone()),
            Kind::Str => toml::Value::String(value.clone()),
        };
        insert_nested(&mut root, &segs, typed);
    }
    let text = toml::to_string(&root).map_err(|e| format!("encoding TOML: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::File::open(&tmp)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("syncing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("renaming into {}: {e}", path.display()))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("syncing {}: {e}", dir.display()))?;
    Ok(())
}

fn insert_nested(
    root: &mut toml::map::Map<String, toml::Value>,
    segs: &[&str],
    value: toml::Value,
) {
    if segs.len() == 1 {
        root.insert(segs[0].to_string(), value);
        return;
    }
    let entry = root
        .entry(segs[0].to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    if let toml::Value::Table(t) = entry {
        insert_nested(t, &segs[1..], value);
    }
}

#[cfg(test)]
#[path = "../tests/unit/settings.rs"]
mod tests;
