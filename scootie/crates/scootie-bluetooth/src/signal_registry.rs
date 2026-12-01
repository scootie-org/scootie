//! Telemetry signal registry.
//!
//! `scootie/schema/ble-signals.toml` is the single source of truth for the
//! telemetry signal ids, their wire state keys, the type the app wants and the
//! emission rates. The file is compiled in and parsed at startup: a malformed
//! registry is a startup failure, never a runtime surprise, because every row
//! is a permanent wire contract.

use std::collections::HashMap;
use std::fmt;

/// The registry text, compiled in — the file and the binary cannot drift.
const REGISTRY_TOML: &str = include_str!("../../../schema/ble-signals.toml");

/// The rates a row may ask for (`0, 1, 2, 5, 10` Hz).
const RATES: [u8; 5] = [0, 1, 2, 5, 10];

/// The type the app wants; the service adapts the producer's stored value to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalType {
    Int,
    Bool,
    Float,
    Text,
    /// Wire value is the index into [`Signal::enum_values`]; unknown is 255.
    Enum,
}

/// One registry row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signal {
    pub id: u16,
    /// Wire state key (`schema/state-keys.capnp`), e.g. `battery:0`.
    pub key: String,
    /// Field inside that state hash, verbatim (a `:` stays a `:`).
    pub field: String,
    pub ty: SignalType,
    pub unit: String,
    /// `0` means "only on an explicit subscribe".
    pub default_hz: u8,
    pub max_hz: u8,
    /// Enum names in wire-index order; empty unless `ty == Enum`.
    pub enum_values: Vec<String>,
}

/// Why a registry document was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// Not valid TOML for the registry shape, or no rows at all.
    Parse(String),
    DuplicateId(u16),
    UnknownWireKey {
        id: u16,
        key: String,
    },
    UnknownType {
        id: u16,
        ty: String,
    },
    EnumValuesMissing(u16),
    EnumValuesOnNonEnum(u16),
    DefaultAboveMax {
        id: u16,
        default_hz: u8,
        max_hz: u8,
    },
    UnsupportedRate {
        id: u16,
        hz: u8,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::Parse(e) => write!(f, "signal registry: {e}"),
            RegistryError::DuplicateId(id) => write!(f, "signal registry: duplicate id {id:#06x}"),
            RegistryError::UnknownWireKey { id, key } => write!(
                f,
                "signal registry: id {id:#06x} names unknown wire state key {key:?}"
            ),
            RegistryError::UnknownType { id, ty } => {
                write!(f, "signal registry: id {id:#06x} has unknown type {ty:?}")
            }
            RegistryError::EnumValuesMissing(id) => write!(
                f,
                "signal registry: id {id:#06x} is an enum without enum values"
            ),
            RegistryError::EnumValuesOnNonEnum(id) => write!(
                f,
                "signal registry: id {id:#06x} carries enum values but is not an enum"
            ),
            RegistryError::DefaultAboveMax {
                id,
                default_hz,
                max_hz,
            } => write!(
                f,
                "signal registry: id {id:#06x} default_hz {default_hz} exceeds max_hz {max_hz}"
            ),
            RegistryError::UnsupportedRate { id, hz } => write!(
                f,
                "signal registry: id {id:#06x} asks for {hz} Hz (allowed: 0, 1, 2, 5, 10)"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// The parsed, validated registry.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    rows: Vec<Signal>,
    by_id: HashMap<u16, usize>,
}

impl Registry {
    /// Validate and index a registry document.
    pub fn parse(text: &str) -> Result<Registry, RegistryError> {
        let doc: Document = toml::from_str(text).map_err(|e| RegistryError::Parse(e.to_string()))?;
        if doc.signal.is_empty() {
            return Err(RegistryError::Parse("no [[signal]] rows".to_string()));
        }

        let mut rows: Vec<Signal> = Vec::with_capacity(doc.signal.len());
        let mut by_id: HashMap<u16, usize> = HashMap::with_capacity(doc.signal.len());
        for raw in doc.signal {
            let id = raw.id;
            if by_id.contains_key(&id) {
                return Err(RegistryError::DuplicateId(id));
            }
            let ty = match raw.ty.as_str() {
                "int" => SignalType::Int,
                "bool" => SignalType::Bool,
                "float" => SignalType::Float,
                "text" => SignalType::Text,
                "enum" => SignalType::Enum,
                other => {
                    return Err(RegistryError::UnknownType {
                        id,
                        ty: other.to_string(),
                    })
                }
            };
            let enum_values = match (ty, raw.enum_values) {
                (SignalType::Enum, Some(values)) if !values.is_empty() => values,
                (SignalType::Enum, _) => return Err(RegistryError::EnumValuesMissing(id)),
                (_, Some(_)) => return Err(RegistryError::EnumValuesOnNonEnum(id)),
                (_, None) => Vec::new(),
            };
            if scootie_bus::state_key_from_wire(&raw.key).is_none() {
                return Err(RegistryError::UnknownWireKey {
                    id,
                    key: raw.key,
                });
            }
            for hz in [raw.default_hz, raw.max_hz] {
                if !RATES.contains(&hz) {
                    return Err(RegistryError::UnsupportedRate { id, hz });
                }
            }
            if raw.default_hz > raw.max_hz {
                return Err(RegistryError::DefaultAboveMax {
                    id,
                    default_hz: raw.default_hz,
                    max_hz: raw.max_hz,
                });
            }
            by_id.insert(id, rows.len());
            rows.push(Signal {
                id,
                key: raw.key,
                field: raw.field,
                ty,
                unit: raw.unit,
                default_hz: raw.default_hz,
                max_hz: raw.max_hz,
                enum_values,
            });
        }
        Ok(Registry { rows, by_id })
    }

    /// Parse the compiled-in registry (`schema/ble-signals.toml`).
    pub fn load() -> Result<Registry, RegistryError> {
        Registry::parse(REGISTRY_TOML)
    }

    pub fn rows(&self) -> &[Signal] {
        &self.rows
    }

    pub fn get(&self, id: u16) -> Option<&Signal> {
        self.by_id.get(&id).map(|&i| &self.rows[i])
    }

    /// The default subscription installed at `session.hello`: `default_hz > 0`.
    pub fn defaults(&self) -> impl Iterator<Item = &Signal> + '_ {
        self.rows.iter().filter(|s| s.default_hz > 0)
    }
}

/// The TOML document: `[[signal]]` array-of-tables.
#[derive(serde::Deserialize)]
struct Document {
    signal: Vec<RawSignal>,
}

/// One `[[signal]]` table as written in the file.
#[derive(serde::Deserialize)]
struct RawSignal {
    id: u16,
    key: String,
    field: String,
    #[serde(rename = "type")]
    ty: String,
    unit: String,
    default_hz: u8,
    max_hz: u8,
    #[serde(rename = "enum")]
    enum_values: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One valid row, the template every rejection test perturbs.
    const ONE: &str = r#"
[[signal]]
id = 0x0001
key = "vehicle"
field = "state"
type = "text"
unit = ""
default_hz = 1
max_hz = 1
"#;

    #[test]
    fn registry_loads_all_79_rows() {
        let reg = Registry::load().expect("the compiled-in registry must load");
        assert_eq!(reg.rows().len(), 79);
    }

    #[test]
    fn registry_ids_are_unique() {
        let reg = Registry::load().unwrap();
        let mut ids: Vec<u16> = reg.rows().iter().map(|r| r.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total);
    }

    #[test]
    fn registry_lookup_by_id() {
        let reg = Registry::load().unwrap();
        let rpm = reg.get(0x0203).unwrap();
        assert_eq!((rpm.key.as_str(), rpm.field.as_str()), ("engine-ecu", "rpm"));
        assert_eq!(rpm.ty, SignalType::Int);
        assert_eq!((rpm.default_hz, rpm.max_hz), (2, 10));
        assert_eq!(reg.get(0x0708).unwrap().ty, SignalType::Float);
        assert_eq!(reg.get(0x0303).unwrap().ty, SignalType::Bool);
        let seatbox = reg.get(0x0102).unwrap();
        assert_eq!(seatbox.ty, SignalType::Enum);
        assert_eq!(seatbox.enum_values, ["closed", "open"]);
        assert!(reg.get(0x0A05).is_none(), "reserved ota ids stay absent");
    }

    #[test]
    fn registry_defaults_exclude_zero_default_hz() {
        let reg = Registry::load().unwrap();
        assert!(reg.defaults().all(|s| s.default_hz > 0));
        assert_eq!(
            reg.defaults().count(),
            reg.rows().iter().filter(|s| s.default_hz > 0).count()
        );
        assert!(reg.defaults().all(|s| s.id != 0x020A));
    }

    #[test]
    fn registry_rejects_duplicate_id() {
        let err = Registry::parse(&format!("{ONE}{ONE}")).unwrap_err();
        assert!(matches!(err, RegistryError::DuplicateId(1)), "{err:?}");
    }

    #[test]
    fn registry_rejects_unknown_wire_key() {
        let text = ONE.replace(r#"key = "vehicle""#, r#"key = "not-a-state-key""#);
        let err = Registry::parse(&text).unwrap_err();
        assert!(
            matches!(err, RegistryError::UnknownWireKey { id: 1, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn registry_accepts_hash_suffixed_wire_key() {
        let text = ONE.replace(r#"key = "vehicle""#, r#"key = "battery:0""#);
        assert!(Registry::parse(&text).is_ok());
    }

    #[test]
    fn registry_rejects_enum_without_values() {
        let text = ONE.replace(r#"type = "text""#, r#"type = "enum""#);
        let err = Registry::parse(&text).unwrap_err();
        assert!(
            matches!(err, RegistryError::EnumValuesMissing(1)),
            "{err:?}"
        );
        let empty = format!("{text}enum = []\n");
        assert!(matches!(
            Registry::parse(&empty).unwrap_err(),
            RegistryError::EnumValuesMissing(1)
        ));
    }

    #[test]
    fn registry_rejects_enum_on_non_enum() {
        let text = format!("{ONE}enum = [\"off\", \"on\"]\n");
        let err = Registry::parse(&text).unwrap_err();
        assert!(
            matches!(err, RegistryError::EnumValuesOnNonEnum(1)),
            "{err:?}"
        );
    }

    #[test]
    fn registry_rejects_default_hz_above_max_hz() {
        let text = ONE.replace("default_hz = 1", "default_hz = 5");
        let err = Registry::parse(&text).unwrap_err();
        assert!(
            matches!(err, RegistryError::DefaultAboveMax { id: 1, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn registry_rejects_hz_outside_allowed_set() {
        for (from, to) in [
            ("default_hz = 1", "default_hz = 3"),
            ("max_hz = 1", "max_hz = 7"),
        ] {
            let text = ONE.replace(from, to);
            let err = Registry::parse(&text).unwrap_err();
            assert!(
                matches!(err, RegistryError::UnsupportedRate { id: 1, .. }),
                "{from} -> {to}: {err:?}"
            );
        }
    }

    #[test]
    fn registry_rejects_unknown_type() {
        let text = ONE.replace(r#"type = "text""#, r#"type = "string""#);
        let err = Registry::parse(&text).unwrap_err();
        assert!(
            matches!(err, RegistryError::UnknownType { id: 1, .. }),
            "{err:?}"
        );
    }
}
