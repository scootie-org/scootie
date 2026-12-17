//! Stable-keyed routing record format shared by the map generator and the DBC router.
//!
//! The on-disk base pack is a sorted record stream. Every record is addressed by
//! `(RecordKind, u64 key)` where the key is derived from OSM identifiers or
//! content, never from a dense tile-local sequence. Delta layers apply
//! `PUT`/`DELETE` operations on that key space and verify source/target roots.

pub mod codec;
mod delta;
pub mod flate;
pub mod geocoder_pack;
pub mod model;
pub mod pack;
mod pack2;
pub mod pack3;
pub mod patch;
pub mod row;
pub mod scootiemap;
mod stream;
pub mod tiles;

use std::fmt;

pub use codec::RawRecord;
pub use model::*;
pub use pack::*;
pub use tiles::*;

pub const FORMAT_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatError(pub String);

impl FormatError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FormatError {}

impl From<std::io::Error> for FormatError {
    fn from(err: std::io::Error) -> Self {
        Self(err.to_string())
    }
}
