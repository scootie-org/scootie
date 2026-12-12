//! Handing a verified bundle to update-service.
//!
//! The receiver only knows this seam: an installer takes the staged path and
//! queues it. [`QueueInstaller`] is the bus-backed implementation — the same
//! `update-from-file:<path>` request update-service already consumes on
//! `scooter:update:<component>`.

use std::path::Path;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;

use super::types::{Component, RangeOpen, RangeReq};

/// Queues a completed, verified bundle for installation.
pub trait Installer {
    fn install(&mut self, component: Component, path: &Path) -> Result<(), String>;
}

/// Sends `update-from-file:<path>` to the component's update-service queue.
pub struct QueueInstaller<'a> {
    pub bus: &'a mut Client,
}

impl Installer for QueueInstaller<'_> {
    fn install(&mut self, component: Component, path: &Path) -> Result<(), String> {
        let queue = format!("scooter:update:{}", component.name());
        let request = format!("update-from-file:{}", path.display());
        self.bus
            .queue_send(&queue, request.as_bytes())
            .map_err(|e| e.to_string())
    }
}

// ------------------------------------------------------- range session
//
// The phone's RANGE_OPEN is a byte source for update-service's loopback range
// server. Two surfaces tell it so, both addressed per component like
// `update-from-file:` above:
//
// 1. `ota` status-hash fields (`range-*:<component>`), readable at any time,
//    cleared on RANGE_END — this is what the BLE backend queries for the
//    "open phone session" precedence.
// 2. A `scooter:update:<component>` request on the open/end/request edges, so
//    a waiting service wakes without polling. A request is never required for
//    correctness; the fields are.

/// `range-session:<c>`: `"open"` while a phone range session is live.
pub const F_RANGE_SESSION: &str = "range-session";
/// `range-tag:<c>`: the release tag the phone claims.
pub const F_RANGE_TAG: &str = "range-tag";
/// `range-image-size:<c>`: the image size the phone claims.
pub const F_RANGE_IMAGE_SIZE: &str = "range-image-size";
/// `range-zck-sha256:<c>`: lowercase hex of the zchunk header digest.
pub const F_RANGE_ZCK_SHA256: &str = "range-zck-sha256";
/// `range-max-in-flight:<c>`: ranges the phone may keep outstanding.
pub const F_RANGE_MAX_IN_FLIGHT: &str = "range-max-in-flight";

/// The `ota` fields announcing (or, with `None`, clearing) the session.
/// Field names follow the bus convention `name:component`.
pub fn range_capability_fields(
    component: Component,
    session: Option<&RangeOpen>,
) -> Vec<(String, Val)> {
    let c = component.name();
    let (state, tag, image_size, digest, in_flight) = match session {
        Some(open) => (
            "open".to_owned(),
            open.tag.clone(),
            open.image_size.to_string(),
            open.zck_sha256
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            super::types::MAX_RANGES_IN_FLIGHT.to_string(),
        ),
        None => (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
    };
    vec![
        (format!("{F_RANGE_SESSION}:{c}"), Val::Text(state)),
        (format!("{F_RANGE_TAG}:{c}"), Val::Text(tag)),
        (format!("{F_RANGE_IMAGE_SIZE}:{c}"), Val::Text(image_size)),
        (format!("{F_RANGE_ZCK_SHA256}:{c}"), Val::Text(digest)),
        (format!("{F_RANGE_MAX_IN_FLIGHT}:{c}"), Val::Text(in_flight)),
    ]
}

/// Request queued on `scooter:update:<component>` when a session opens.
pub fn range_open_request(tag: &str) -> String {
    format!("range-session:open:{tag}")
}

/// Request queued for each forwarded range.
pub fn range_req_request(request: &RangeReq) -> String {
    format!("range-req:{}:{}", request.offset, request.len)
}

/// Queue carrying the phone's range bytes to update-service, per component.
/// One item per `CH_OTA` range data frame: `[offset:u64 LE][payload]`, the absolute
/// image offset the frame carried, so the consumer writes in place. Separate
/// from the text-request queue above because the payload is binary.
///
/// Note: the queue is unbounded broker-side; the phone's announced window
/// (≤4 requests, ≤1 MiB each) plus the receiver's request clamping bound what
/// can be outstanding. A stalled consumer would need a bounded spool file.
pub fn range_data_queue(component: Component) -> String {
    format!("scooter:ota:{}:range", component.name())
}

/// Queue carrying update-service's range requests to bluetooth-service, per
/// component. Payload: `"range-req:<offset>:<len>"`.
pub fn range_req_queue(component: Component) -> String {
    format!("scooter:ota:{}:req", component.name())
}

/// Parse a `"range-req:<offset>:<len>"` request queued by update-service.
pub fn parse_range_req_request(payload: &str) -> Option<RangeReq> {
    let rest = payload.trim().strip_prefix("range-req:")?;
    let (offset, len) = rest.split_once(':')?;
    let offset = offset.parse::<u64>().ok()?;
    let len = len.parse::<u32>().ok()?;
    Some(RangeReq { offset, len })
}

/// Request queued when the session ends.
pub fn range_end_request() -> String {
    "range-session:end".to_owned()
}
