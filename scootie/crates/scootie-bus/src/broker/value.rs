//! Typed state values, wire field codecs, and hash diffing helpers.

use std::collections::BTreeMap;

use crate::bus_capnp as cap;

/// A typed state value. `Absent` only ever appears in a delta — it means the
/// field was deleted.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Absent,
    Text(String),
    Int(i64),
    Bool(bool),
    Float(f64),
}

/// Text form of a typed value: text as-is, numbers and bools via their own
/// `Display`, and a deleted field as the empty string. Callers that need a
/// distinct rendering of `Absent` still map it themselves.
impl std::fmt::Display for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Val::Absent => Ok(()),
            Val::Text(s) => f.write_str(s),
            Val::Int(i) => write!(f, "{i}"),
            Val::Bool(b) => write!(f, "{b}"),
            Val::Float(x) => write!(f, "{x}"),
        }
    }
}

pub type Hash = BTreeMap<String, Val>;

/// `k` as an integer: a typed int, a decimal text value, or a bool (`1`/`0`).
pub fn field_u64(h: &Hash, k: &str) -> Option<u64> {
    match h.get(k) {
        Some(Val::Int(i)) => u64::try_from(*i).ok(),
        Some(Val::Text(t)) => t.parse::<u64>().ok(),
        Some(Val::Bool(b)) => Some(*b as u64),
        _ => None,
    }
}

/// `k` as a bool: a typed bool or the text values `true`/`false`.
pub fn field_bool(h: &Hash, k: &str) -> Option<bool> {
    match h.get(k) {
        Some(Val::Bool(b)) => Some(*b),
        Some(Val::Text(t)) => match t.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `k` as text: text as-is, an int or bool via its `Display`.
pub fn field_text(h: &Hash, k: &str) -> Option<String> {
    match h.get(k) {
        Some(Val::Text(t)) => Some(t.clone()),
        Some(Val::Int(i)) => Some(i.to_string()),
        Some(Val::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

pub(super) fn is_absent_or_empty(existing: Option<&Val>) -> bool {
    match existing {
        None => true,
        Some(Val::Text(s)) => s.is_empty(),
        Some(_) => false,
    }
}

/// The state ops that turn one settings hash into another; absent keys are
/// deleted. The destination provider works on a copy so a failed call cannot
/// leave a half-applied record.
pub(super) fn diff_hash(old: &Hash, new: &Hash) -> Vec<(String, Val)> {
    let mut ops = Vec::new();
    for (k, v) in new {
        if old.get(k) != Some(v) {
            ops.push((k.clone(), v.clone()));
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            ops.push((k.clone(), Val::Absent));
        }
    }
    ops
}

pub(super) fn text(t: capnp::Result<capnp::text::Reader<'_>>) -> String {
    t.map(|r| r.to_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

pub(super) fn bytes_of(d: &[u8]) -> Vec<u8> {
    d.to_vec()
}

pub(super) fn read_fields(
    l: capnp::Result<capnp::struct_list::Reader<'_, cap::field::Owned>>,
) -> Result<Vec<(String, Val)>, String> {
    let l = l.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for f in l.iter() {
        let name = f
            .get_name()
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?
            .to_string();
        let val = f.get_value().map(read_val).map_err(|e| e.to_string())?;
        out.push((name, val));
    }
    Ok(out)
}

fn read_val(v: cap::value::Reader<'_>) -> Val {
    match v.which() {
        Ok(cap::value::Which::Absent(())) => Val::Absent,
        Ok(cap::value::Which::Text(t)) => Val::Text(
            t.map(|r| r.to_str().unwrap_or_default().to_string())
                .unwrap_or_default(),
        ),
        Ok(cap::value::Which::Integer(i)) => Val::Int(i),
        Ok(cap::value::Which::Boolean(b)) => Val::Bool(b),
        Ok(cap::value::Which::Floating(f)) => Val::Float(f),
        Err(_) => Val::Absent,
    }
}

pub fn set_val(mut b: cap::value::Builder<'_>, v: &Val) {
    match v {
        Val::Absent => b.set_absent(()),
        Val::Text(s) => b.set_text(s.as_str()),
        Val::Int(i) => b.set_integer(*i),
        Val::Bool(x) => b.set_boolean(*x),
        Val::Float(f) => b.set_floating(*f),
    }
}

pub(super) fn fill_hash(h: cap::hash::Builder<'_>, hash: &Hash, gens: &BTreeMap<String, u64>) {
    let mut l = h.init_fields(hash.len() as u32);
    for (i, (name, v)) in hash.iter().enumerate() {
        let mut f = l.reborrow().get(i as u32);
        f.set_name(name.as_str());
        f.set_generation(gens.get(name).copied().unwrap_or(0));
        set_val(f.init_value(), v);
    }
}
