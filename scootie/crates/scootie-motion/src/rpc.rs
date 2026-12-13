//! The `prepare-hibernation` RPC surface.
//!
//! Exposed as a single namespaced bus method so callers can arm the chip for
//! hibernation directly over the broker.

/// The bus method name for hibernation preparation.
pub const METHOD_PREPARE_HIBERNATION: &str = "motion.prepare-hibernation";

/// The only profile `prepare-hibernation` accepts.
pub const ARMED_HIBERNATION: &str = "armed-hibernation";

/// Extract the `profile` field from the request JSON.
pub fn parse_profile(req: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(req)
        .ok()
        .and_then(|v| v.get("profile")?.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// `PrepareHibernationResp` — `{programmed:<bool>, profile:"…"}`. `false`
/// indicates refusal when the chip is uninitialised or applying the profile
/// fails, distinguishing a chip refusal from a transport deadline.
pub fn prepare_hibernation_reply(profile: &str, programmed: bool) -> String {
    serde_json::json!({
        "programmed": programmed,
        "profile": profile,
    })
    .to_string()
}
