//! Framing: Cap'n Proto messages over a byte stream.
//!
//! Standard Cap'n Proto stream framing (segment table + data) via the capnp
//! crate's serializer — no bespoke length prefix to get wrong.

use capnp::message::{Builder, Reader, ReaderOptions};
use capnp::serialize;
use capnp::serialize::OwnedSegments;

use crate::bus_capnp::envelope;

/// Serialize a message built by `f` into bytes ready to write to the socket.
pub fn encode<F>(f: F) -> Vec<u8>
where
    F: FnOnce(envelope::Builder<'_>),
{
    let mut msg = Builder::new_default();
    f(msg.init_root::<envelope::Builder>());
    let mut out = Vec::new();
    if let Err(e) = serialize::write_message(&mut out, &msg) {
        log::error!("serialize envelope: {e}");
    }
    out
}

/// Cap traversal to 1M words (8 MiB) and nesting to 64 so a malformed or
/// malicious frame cannot exhaust the broker's 64 MiB memory cgroup.
pub const MAX_TRAVERSAL_WORDS: usize = 1024 * 1024;
pub const MAX_NESTING_LIMIT: i32 = 64;

pub fn reader_options() -> ReaderOptions {
    let mut opts = ReaderOptions::new();
    opts.traversal_limit_in_words(Some(MAX_TRAVERSAL_WORDS));
    opts.nesting_limit(MAX_NESTING_LIMIT);
    opts
}

/// Read one framed message. `Ok(None)` means the peer closed the stream cleanly.
pub fn read<R: std::io::Read>(stream: R) -> std::io::Result<Option<Reader<OwnedSegments>>> {
    serialize::try_read_message(stream, reader_options())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}
