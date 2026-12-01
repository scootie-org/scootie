//! JSON wire values use the same parser and serializer as the other services.
//! Preserve insertion order because captured uplink frames are compared verbatim.

pub use serde_json::Value as Json;

/// The small builder used by protocol messages and dynamic state snapshots.
pub trait JsonObject {
    fn obj() -> Self;
    fn str(value: impl Into<String>) -> Self;
    fn set(self, key: &str, value: Json) -> Self;
}

impl JsonObject for Json {
    fn obj() -> Self {
        Json::Object(serde_json::Map::new())
    }

    fn str(value: impl Into<String>) -> Self {
        Json::String(value.into())
    }

    fn set(mut self, key: &str, value: Json) -> Self {
        if let Json::Object(fields) = &mut self {
            fields.insert(key.to_string(), value);
        }
        self
    }
}

pub fn parse(text: &str) -> Result<Json, String> {
    serde_json::from_str(text).map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "../tests/unit/json.rs"]
mod tests;
