//! The broker's settings capability.
//!
//! The broker owns the single global settings set, its schema, overlays, and
//! defaults, seeds it from `/data/settings.toml` at boot, and persists every
//! accepted write back to that file. The types, durability/credential flags,
//! overlays, and defaults all come from the generated schema
//! (`scootie/schema/settings.capnp`), so validation at the boundary and the
//! schema cannot drift apart.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use crate::is_canonical_uuid;
use crate::settings_capnp::{self, ScalarKind};

/// The broker RPC for applying/clearing named settings overlays.
pub const OVERLAY_METHOD: &str = "settings:overlay";
pub const OVERLAY_APPLY: &str = "apply:service";
pub const OVERLAY_CLEAR: &str = "clear:service";

/// Typed error returned by settings validation and TOML persistence helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    UnknownKey(String),
    ReadOnly(String),
    InvalidValue {
        key: String,
        detail: String,
    },
    Io {
        op: &'static str,
        path: String,
        detail: String,
    },
    TomlParse {
        path: String,
        detail: String,
    },
    TomlEncode(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey(key) => write!(f, "unknown settings key: {key}"),
            Self::ReadOnly(key) => write!(f, "settings key is read-only: {key}"),
            Self::InvalidValue { key, detail } => {
                if key.is_empty() {
                    f.write_str(detail)
                } else {
                    write!(f, "{key}: {detail}")
                }
            }
            Self::Io { op, path, detail } => write!(f, "{op} {path}: {detail}"),
            Self::TomlParse { path, detail } => write!(f, "parsing {path}: {detail}"),
            Self::TomlEncode(detail) => write!(f, "encoding TOML: {detail}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<SettingsError> for String {
    fn from(err: SettingsError) -> Self {
        err.to_string()
    }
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
    /// Must `fsync` to disk before becoming visible or acknowledged.
    pub durable: bool,
    /// Ownership credential key (implies durable + provisioned marker).
    pub credential: bool,
}

/// Schema-driven named settings overlay (e.g. `"service"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayDef {
    pub name: String,
    pub status_key: String,
    pub fields: Vec<(String, String)>,
}

impl OverlayDef {
    /// Return the forced value for `key` if this overlay governs it.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub struct Schema {
    defs: BTreeMap<String, Def>,
    sections: BTreeSet<String>,
    overlays: BTreeMap<String, OverlayDef>,
}

impl Schema {
    /// Build from the generated schema constants without panicking.
    pub fn load() -> Schema {
        let mut defs = BTreeMap::new();
        let mut sections = BTreeSet::new();
        let mut overlays = BTreeMap::new();

        if let Ok(list) = settings_capnp::DEFAULTS.get() {
            for d in list.iter() {
                let Ok(key_r) = d.get_key() else { continue };
                let Ok(key) = key_r.to_str() else { continue };
                let kind = match d.get_kind() {
                    Ok(ScalarKind::Str) => Kind::Str,
                    Ok(ScalarKind::Integer) => Kind::Int,
                    Ok(ScalarKind::Boolean) => Kind::Bool,
                    Ok(ScalarKind::Floating) => Kind::Float,
                    Err(_) => continue,
                };
                let values = d
                    .get_values()
                    .map(|vl| {
                        vl.iter()
                            .filter_map(|v| v.ok().and_then(|t| t.to_str().ok()).map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(sec) = key.split('.').next() {
                    sections.insert(sec.to_string());
                }
                let default = d
                    .get_default_text()
                    .ok()
                    .and_then(|t| t.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let format = d
                    .get_format()
                    .ok()
                    .and_then(|t| t.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let credential = d.get_credential();
                let durable = d.get_durable() || credential;
                defs.insert(
                    key.to_string(),
                    Def {
                        kind,
                        default,
                        has_default: d.get_has_default(),
                        transient: d.get_transient(),
                        read_only: d.get_read_only(),
                        values,
                        min: d.get_has_min().then(|| d.get_min()),
                        max: d.get_has_max().then(|| d.get_max()),
                        url: d.get_url(),
                        duration: d.get_duration(),
                        format,
                        durable,
                        credential,
                    },
                );
            }
        }

        if let Ok(list) = settings_capnp::OVERLAYS.get() {
            for o in list.iter() {
                let Ok(name_r) = o.get_name() else { continue };
                let Ok(name) = name_r.to_str() else { continue };
                let Ok(status_r) = o.get_status_key() else {
                    continue;
                };
                let Ok(status_key) = status_r.to_str() else {
                    continue;
                };
                let mut fields = Vec::new();
                if let Ok(fl) = o.get_fields() {
                    for f in fl.iter() {
                        let Ok(k) = f.get_key().and_then(|t| Ok(t.to_str()?)) else {
                            continue;
                        };
                        let Ok(v) = f.get_value().and_then(|t| Ok(t.to_str()?)) else {
                            continue;
                        };
                        fields.push((k.to_string(), v.to_string()));
                    }
                }
                overlays.insert(
                    name.to_string(),
                    OverlayDef {
                        name: name.to_string(),
                        status_key: status_key.to_string(),
                        fields,
                    },
                );
            }
        }

        Schema {
            defs,
            sections,
            overlays,
        }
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

    pub fn overlay(&self, name: &str) -> Option<&OverlayDef> {
        self.overlays.get(name)
    }

    pub fn overlays(&self) -> &BTreeMap<String, OverlayDef> {
        &self.overlays
    }

    /// True when `key` requires synchronous disk durability before publishing
    /// or acknowledging.
    pub fn is_durable(&self, key: &str) -> bool {
        self.defs
            .get(key)
            .is_some_and(|d| d.durable || d.credential)
    }

    /// True when `key` stores ownership credentials.
    pub fn is_credential(&self, key: &str) -> bool {
        self.defs.get(key).is_some_and(|d| d.credential)
    }

    /// True when `key` is runtime-only and excluded from persisted TOML.
    pub fn is_transient(&self, key: &str) -> bool {
        self.defs.get(key).is_some_and(|d| d.transient)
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

    /// Validate that `key` is known and writable so a `Val::Absent` deletion
    /// can clear dynamic indexed records without running value-kind parsing on
    /// an empty string.
    pub fn validate_delete(&self, key: &str) -> Result<(), SettingsError> {
        let indexed;
        let def = match self.defs.get(key) {
            Some(d) => d,
            None => {
                indexed = indexed_record_def(key)
                    .ok_or_else(|| SettingsError::UnknownKey(key.to_string()))?;
                &indexed
            }
        };
        if def.read_only {
            return Err(SettingsError::ReadOnly(key.to_string()));
        }
        Ok(())
    }

    /// Reject an unknown key, a value that does not parse as its schema kind,
    /// an enum value outside `values`, or a read-only key at the boundary —
    /// never writing it to state or `/data/settings.toml`.
    pub fn validate(&self, key: &str, value: &str) -> Result<(), SettingsError> {
        // Indexed records (saved locations) are dynamic keys, not schema
        // entries: validate every `<family>.<index>.<field>` write against the
        // same field shape as slot 0.
        let indexed;
        let def = match self.defs.get(key) {
            Some(d) => d,
            None => {
                indexed = indexed_record_def(key)
                    .ok_or_else(|| SettingsError::UnknownKey(key.to_string()))?;
                &indexed
            }
        };
        if def.read_only {
            return Err(SettingsError::ReadOnly(key.to_string()));
        }
        match def.kind {
            Kind::Str => {}
            Kind::Int => {
                let n = value
                    .parse::<i64>()
                    .map_err(|_| SettingsError::InvalidValue {
                        key: key.to_string(),
                        detail: format!("not an integer: {value:?}"),
                    })?;
                check_bounds(key, def, n as f64)?;
            }
            Kind::Bool => {
                if value != "true" && value != "false" {
                    return Err(SettingsError::InvalidValue {
                        key: key.to_string(),
                        detail: format!("not a boolean: {value:?}"),
                    });
                }
            }
            Kind::Float => {
                let f = value
                    .parse::<f64>()
                    .map_err(|_| SettingsError::InvalidValue {
                        key: key.to_string(),
                        detail: format!("not a float: {value:?}"),
                    })?;
                if !f.is_finite() {
                    return Err(SettingsError::InvalidValue {
                        key: key.to_string(),
                        detail: format!("not a finite float: {value:?}"),
                    });
                }
                check_bounds(key, def, f)?;
            }
        }
        if def.duration {
            let secs = parse_duration_secs(value).ok_or_else(|| SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("not a duration: {value:?}"),
            })?;
            check_bounds(key, def, secs)?;
        }
        if def.url && !value.is_empty() && !is_absolute_url(value) {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("not an absolute URL: {value:?}"),
            });
        }
        if !def.values.is_empty() && !def.values.iter().any(|v| v == value) {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("value {value:?} is not allowed"),
            });
        }
        match def.format.as_str() {
            "" => {}
            "shortcut-items" => validate_shortcut_items(key, value)?,
            // Reject unknown format names rather than silently accepting them.
            other => {
                return Err(SettingsError::InvalidValue {
                    key: key.to_string(),
                    detail: format!("unsupported setting format {other:?}"),
                });
            }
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
        durable: false,
        credential: false,
    })
}

/// Client-side setting value validation used before issuing a bus write.
/// The broker's [`Schema::validate`] remains the enforcing second line.
pub fn client_value_error(def: &Def, value: &str) -> Option<String> {
    if def.format == "shortcut-items" && validate_shortcut_items("", value).is_err() {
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
    if def.url && !is_http_or_ws_url(value) {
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

/// Check for an absolute `http`/`https` or `ws`/`wss` URL with a non-empty authority.
fn is_http_or_ws_url(value: &str) -> bool {
    if value
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
        .or_else(|| value.strip_prefix("ws://"))
        .or_else(|| value.strip_prefix("wss://"))
    else {
        return false;
    };
    !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()
}

fn check_bounds(key: &str, def: &Def, value: f64) -> Result<(), SettingsError> {
    if !value.is_finite() {
        return Err(SettingsError::InvalidValue {
            key: key.to_string(),
            detail: format!("value {value} is not finite"),
        });
    }
    if let Some(min) = def.min {
        if value < min {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("value {value} is below minimum {min}"),
            });
        }
    }
    if let Some(max) = def.max {
        if value > max {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("value {value} is above maximum {max}"),
            });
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

/// Strict RFC 8259 parser for either JSON `null` or a JSON array of strings,
/// avoiding a `serde`/`serde_json` dependency in `scootie-bus`.
fn parse_json_string_array_or_null(input: &str) -> Result<Option<Vec<String>>, &'static str> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && matches!(bytes[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
    };

    skip_ws(&mut i);
    if bytes[i..].starts_with(b"null") {
        i += 4;
        skip_ws(&mut i);
        return if i == bytes.len() {
            Ok(None)
        } else {
            Err("trailing characters after null")
        };
    }
    if i >= bytes.len() || bytes[i] != b'[' {
        return Err("expected JSON array");
    }
    i += 1;
    skip_ws(&mut i);

    let mut out = Vec::new();
    if i < bytes.len() && bytes[i] == b']' {
        i += 1;
        skip_ws(&mut i);
        return if i == bytes.len() {
            Ok(Some(out))
        } else {
            Err("trailing characters after array")
        };
    }

    loop {
        skip_ws(&mut i);
        let s = parse_json_string(input, &mut i)?;
        out.push(s);
        skip_ws(&mut i);
        if i >= bytes.len() {
            return Err("unterminated JSON array");
        }
        match bytes[i] {
            b',' => i += 1,
            b']' => {
                i += 1;
                skip_ws(&mut i);
                return if i == bytes.len() {
                    Ok(Some(out))
                } else {
                    Err("trailing characters after array")
                };
            }
            _ => return Err("expected ',' or ']' in JSON array"),
        }
    }
}

fn parse_json_string(input: &str, idx: &mut usize) -> Result<String, &'static str> {
    let bytes = input.as_bytes();
    if *idx >= bytes.len() || bytes[*idx] != b'"' {
        return Err("expected JSON string");
    }
    *idx += 1;
    let mut out = String::new();
    while *idx < bytes.len() {
        let b = bytes[*idx];
        if b == b'"' {
            *idx += 1;
            return Ok(out);
        }
        if b == b'\\' {
            *idx += 1;
            if *idx >= bytes.len() {
                return Err("unterminated escape in JSON string");
            }
            match bytes[*idx] {
                b'"' => {
                    out.push('"');
                    *idx += 1;
                }
                b'\\' => {
                    out.push('\\');
                    *idx += 1;
                }
                b'/' => {
                    out.push('/');
                    *idx += 1;
                }
                b'b' => {
                    out.push('\u{0008}');
                    *idx += 1;
                }
                b'f' => {
                    out.push('\u{000c}');
                    *idx += 1;
                }
                b'n' => {
                    out.push('\n');
                    *idx += 1;
                }
                b'r' => {
                    out.push('\r');
                    *idx += 1;
                }
                b't' => {
                    out.push('\t');
                    *idx += 1;
                }
                b'u' => {
                    *idx += 1;
                    let code = parse_json_hex4(input, bytes, idx)?;
                    let ch = if (0xD800..=0xDBFF).contains(&code) {
                        if *idx + 2 > bytes.len() || bytes[*idx] != b'\\' || bytes[*idx + 1] != b'u'
                        {
                            return Err("lone high surrogate in unicode escape");
                        }
                        *idx += 2;
                        let low = parse_json_hex4(input, bytes, idx)?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return Err("invalid low surrogate in unicode escape");
                        }
                        let cp = 0x10000
                            + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                        char::from_u32(cp).ok_or("invalid unicode scalar")?
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        return Err("lone low surrogate in unicode escape");
                    } else {
                        char::from_u32(u32::from(code)).ok_or("invalid unicode scalar")?
                    };
                    out.push(ch);
                }
                _ => return Err("invalid escape sequence"),
            }
        } else if b < 0x20 {
            return Err("unescaped control character in JSON string");
        } else {
            let ch = input[*idx..].chars().next().ok_or("invalid utf8")?;
            out.push(ch);
            *idx += ch.len_utf8();
        }
    }
    Err("unterminated JSON string")
}

fn parse_json_hex4(input: &str, bytes: &[u8], idx: &mut usize) -> Result<u16, &'static str> {
    let end = (*idx).checked_add(4).ok_or("invalid unicode escape")?;
    if end > bytes.len() {
        return Err("truncated unicode escape");
    }
    if !bytes[*idx..end].iter().all(u8::is_ascii_hexdigit) {
        return Err("invalid hex escape");
    }
    let hex = &input[*idx..end];
    let code = u16::from_str_radix(hex, 16).map_err(|_| "invalid hex escape")?;
    *idx = end;
    Ok(code)
}

/// `dashboard.shortcut-menu.items`: a JSON array of action ids and
/// `destination:<uuid>:<icon>` tokens, deduplicated on action id / uuid.
fn validate_shortcut_items(key: &str, value: &str) -> Result<(), SettingsError> {
    let items =
        parse_json_string_array_or_null(value).map_err(|e| SettingsError::InvalidValue {
            key: key.to_string(),
            detail: format!("shortcut items must be a JSON array of strings: {e}"),
        })?;
    let items = items.unwrap_or_default();
    if items.len() > MAX_SHORTCUT_ITEMS {
        return Err(SettingsError::InvalidValue {
            key: key.to_string(),
            detail: format!(
                "shortcut items has {} entries, max is {MAX_SHORTCUT_ITEMS}",
                items.len()
            ),
        });
    }
    let mut seen = BTreeSet::new();
    for item in &items {
        let identity = shortcut_item_identity(key, item)?;
        if !seen.insert(identity.clone()) {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("duplicate shortcut item {identity:?}"),
            });
        }
    }
    Ok(())
}

fn shortcut_item_identity(key: &str, item: &str) -> Result<String, SettingsError> {
    if item.is_empty() {
        return Err(SettingsError::InvalidValue {
            key: key.to_string(),
            detail: "empty shortcut item".to_string(),
        });
    }
    if let Some(rest) = item.strip_prefix("destination:") {
        let (uuid, icon) = rest
            .split_once(':')
            .ok_or_else(|| SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("destination shortcut {item:?} must be destination:<uuid>:<icon>"),
            })?;
        if icon.is_empty() || icon.contains(':') {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("destination shortcut {item:?} must be destination:<uuid>:<icon>"),
            });
        }
        if !is_canonical_uuid(uuid) {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("destination shortcut {item:?} has a malformed uuid"),
            });
        }
        if !matches!(icon, "home" | "work" | "favorite" | "place") {
            return Err(SettingsError::InvalidValue {
                key: key.to_string(),
                detail: format!("unknown destination icon {icon:?}"),
            });
        }
        return Ok(format!("destination:{}", uuid.to_ascii_lowercase()));
    }
    if SHORTCUT_ACTIONS.contains(&item) {
        Ok(item.to_string())
    } else {
        Err(SettingsError::InvalidValue {
            key: key.to_string(),
            detail: format!("unknown shortcut item {item:?}"),
        })
    }
}

/// Read `/data/settings.toml` and flatten it to dotted keys.
///
/// An absent file, empty file, or empty section returns no overrides so the
/// state is seeded purely from schema defaults. Unknown top-level sections are
/// ignored.
pub fn load_overrides(
    path: &Path,
    schema: &Schema,
) -> Result<BTreeMap<String, String>, SettingsError> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => {
            return Err(SettingsError::Io {
                op: "reading",
                path: path.display().to_string(),
                detail: e.to_string(),
            });
        }
    };
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let root: toml::map::Map<String, toml::Value> =
        toml::from_str(&text).map_err(|e| SettingsError::TomlParse {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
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
pub fn save(
    state: &BTreeMap<String, String>,
    schema: &Schema,
    path: &Path,
) -> Result<(), SettingsError> {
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
    let text = toml::to_string(&root).map_err(|e| SettingsError::TomlEncode(e.to_string()))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| SettingsError::Io {
            op: "creating",
            path: dir.display().to_string(),
            detail: e.to_string(),
        })?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|e| SettingsError::Io {
        op: "writing",
        path: tmp.display().to_string(),
        detail: e.to_string(),
    })?;
    std::fs::File::open(&tmp)
        .and_then(|file| file.sync_all())
        .map_err(|e| SettingsError::Io {
            op: "syncing",
            path: tmp.display().to_string(),
            detail: e.to_string(),
        })?;
    std::fs::rename(&tmp, path).map_err(|e| SettingsError::Io {
        op: "renaming into",
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|e| SettingsError::Io {
            op: "syncing",
            path: dir.display().to_string(),
            detail: e.to_string(),
        })?;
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
