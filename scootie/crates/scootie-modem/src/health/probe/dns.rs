//! DNS wire format for the reachability probe.
//!
//! Builds a DNS A query for the resolver-first reachability check.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::net::SocketAddr;

/// Name probed by the permissive liveness query. RFC 6761 reserves
/// `.invalid`, so a resolver never fabricates an answer.
pub const PROBE_NAME: &str = "connectivity-probe.invalid";

pub const TYPE_A: u16 = 1;

/// A fresh transaction id per query. The probe only needs to correlate its own
/// response; ids are not a security boundary here.
pub fn new_id() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Assembles a standard recursive query (`buildDNSQueryType`).
pub fn build_query(id: u16, name: &str, qtype: u16) -> Result<Vec<u8>, String> {
    let mut msg = Vec::with_capacity(32 + name.len());
    msg.extend_from_slice(&id.to_be_bytes());
    msg.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    msg.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    msg.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    msg.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    msg.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("invalid dns label {label:?}"));
        }
        msg.push(label.len() as u8);
        msg.extend_from_slice(label.as_bytes());
    }
    msg.push(0); // root
    msg.extend_from_slice(&qtype.to_be_bytes());
    msg.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    Ok(msg)
}

/// Appends `:53` unless the entry already carries a port (`withDefaultPort`).
pub fn with_default_port(addr: &str) -> String {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return sa.to_string();
    }
    match addr.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, 53).to_string(),
        Err(_) => format!("{addr}:53"),
    }
}

#[cfg(test)]
/// Golden A response, id 0x1234, QR set, one IN A answer with a compressed
/// owner name (pointer to the question at offset 12).
pub(crate) const GOLDEN_A_RESPONSE: [u8; 60] = [
    0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x12, 0x63, 0x6f,
    0x6e, 0x6e, 0x65, 0x63, 0x74, 0x69, 0x76, 0x69, 0x74, 0x79, 0x2d, 0x70, 0x72, 0x6f, 0x62,
    0x65, 0x07, 0x69, 0x6e, 0x76, 0x61, 0x6c, 0x69, 0x64, 0x00, 0x00, 0x01, 0x00, 0x01, 0xc0,
    0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x04, 0x5d, 0xb8, 0xd8, 0x22,
];

#[cfg(test)]
#[path = "../../../tests/unit/health/probe/dns.rs"]
mod tests;
