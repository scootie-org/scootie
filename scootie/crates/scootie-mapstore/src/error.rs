//! Error type shared by the mapstore modules.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MapstoreError(pub String);

impl MapstoreError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for MapstoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MapstoreError {}

impl From<std::io::Error> for MapstoreError {
    fn from(err: std::io::Error) -> Self {
        Self(err.to_string())
    }
}

impl From<scootie_router_format::FormatError> for MapstoreError {
    fn from(err: scootie_router_format::FormatError) -> Self {
        Self(err.to_string())
    }
}

impl From<rusqlite::Error> for MapstoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self(format!("sqlite: {err}"))
    }
}

impl From<serde_json::Error> for MapstoreError {
    fn from(err: serde_json::Error) -> Self {
        Self(format!("json: {err}"))
    }
}

pub type Result<T, E = MapstoreError> = std::result::Result<T, E>;
