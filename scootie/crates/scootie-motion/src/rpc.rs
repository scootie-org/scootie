//! The `prepare-hibernation` RPC surface.
//!
//! Exposed as a single namespaced bus method so callers can arm the chip for
//! hibernation directly over the broker.

/// The bus method name for hibernation preparation.
pub const METHOD_PREPARE_HIBERNATION: &str = "motion.prepare-hibernation";

/// The only profile `prepare-hibernation` accepts.
pub const ARMED_HIBERNATION: &str = "armed-hibernation";

/// Extract the `profile` field from the request JSON. Hand-rolled (the record
/// and the wire are dependency-free): the request is a flat object with one
/// quoted string.
pub fn parse_profile(req: &[u8]) -> String {
    let text = String::from_utf8_lossy(req);
    let Some(at) = text.find("\"profile\"") else {
        return String::new();
    };
    let rest = &text[at + "\"profile\"".len()..];
    let Some(open) = rest.find('"') else {
        return String::new();
    };
    let rest = &rest[open + 1..];
    let Some(close) = rest.find('"') else {
        return String::new();
    };
    rest[..close].to_string()
}

/// `PrepareHibernationResp` — `{programmed:<bool>, profile:"…"}`. `false`
/// indicates refusal when the chip is uninitialised or applying the profile
/// fails, distinguishing a chip refusal from a transport deadline.
pub fn prepare_hibernation_reply(profile: &str, programmed: bool) -> String {
    format!("{{\"programmed\":{programmed},\"profile\":\"{profile}\"}}")
}
