//! Pure role-based access control for the BLE tunnel.
//!
//! This crate is the only place in the tree that decides whether a method id is
//! permitted for a principal. It performs no I/O, has no clock and no session
//! type: the caller supplies the principal and (for a grant re-check) the time.
//! The single dependency is `scootie-bus`, and only for the opaque
//! [`scootie_bus::LocalToken`] seal.
//!
//! # The one entry point
//!
//! [`authorize`] answers in the frozen order of `schema/ble-mux.cddl` §1.6:
//!
//! 1. an id absent from [`METHOD_SCOPES`] is [`E_UNKNOWN_METHOD`] (`e=2`) —
//!    deny-by-default, and it never returns `Ok` for such an id;
//! 2. an id present but outside the principal's scopes is [`E_DENIED`] (`e=3`).
//!
//! # Local is sealed
//!
//! [`Principal`] is bond-free and lifetime-free. Its fields are private and it
//! is `#[non_exhaustive]`; `Path` is a private enum, so no `Path::Local` name
//! exists outside this crate. The only route to the local path is
//! [`Principal::local`], and its argument — [`scootie_bus::LocalToken`] — can
//! only be minted by a live local bus client (`scootie_bus::client::Client::connect`).
//! A remote principal, which never holds one, therefore cannot be mistaken for
//! local at any point in the tree.
//!
//! # Grant re-checks (§1.5)
//!
//! [`check_grant`] maps a grant's state to the wire code: expiry is
//! [`E_EXPIRED`] (`e=13`), revocation is [`E_DENIED`] (`e=3`). A revoked grant
//! demotes its session to the anonymous VIEW principal
//! ([`Principal::anonymous`]) and the service emits [`SESSION_REVOKED_EVENT`];
//! the crate owns the name so no caller re-spells it. Repeated failed redeems
//! are counted by [`FailureCounter`], whose `true` verdict ends the session.

/// An RPC error code (`ctrl-response` `"e"`), as defined by the CDDL.
pub type Code = u16;

/// Scope bits (§1.5). The wire values are frozen by `ble-mux.cddl`.
pub const SCOPE_VIEW: u16 = 0x0001;
pub const SCOPE_RIDE: u16 = 0x0002;
pub const SCOPE_CONTROL: u16 = 0x0004;
pub const SCOPE_MANAGE: u16 = 0x0008;
pub const SCOPE_DIAG: u16 = 0x0010;
pub const SCOPE_ALL: u16 = 0xFFFF;

/// An id absent from the method table. Answered *before* any authorization.
pub const E_UNKNOWN_METHOD: Code = 2;
/// A known method outside the principal's scopes.
pub const E_DENIED: Code = 3;
/// A grant re-check found the grant past its expiry.
pub const E_EXPIRED: Code = 13;

/// Failed redeems before the session ends (§1.5).
pub const MAX_REDEEM_FAILURES: u8 = 5;

/// The `ctrl-event` name emitted when a grant ends a session.
pub const SESSION_REVOKED_EVENT: &str = "session.revoked";

/// Who a principal is, for authorization purposes.
///
/// Distinct from the tunnel's on-wire role code serialization: `authorize` reads
/// the scope mask, which already encodes the role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Guest,
    Anonymous,
}

/// Where the principal came from.
///
/// Deliberately private: `Path::Local` must not be nameable outside this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    Owner,
    Share,
    Local,
}

/// The authority a request is made under.
///
/// Bond-free and lifetime-free (no bond id exists on a `Session`, so none is
/// carried here) and non-mintable outside this crate:
///
/// * fields are private and the struct is `#[non_exhaustive]` — no literal;
/// * `Path::Local` is unnameable — private enum;
/// * `Path::Local` is reachable only through [`Principal::local`], whose
///   argument only `scootie_bus::client::Client` can mint.
///
/// ```compile_fail
/// // Fields are private: no struct literal outside the crate.
/// let _ = scootie_access::Principal { path: todo!(), role: todo!(), scopes: 0 };
/// ```
///
/// ```compile_fail
/// // `Path` is private: the local variant has no name outside the crate.
/// let _ = scootie_access::Path::Local;
/// ```
///
/// ```compile_fail
/// // The seal itself has a private field: only a bus client can mint one.
/// let _ = scootie_bus::LocalToken { _private: () };
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Principal {
    path: Path,
    role: Role,
    scopes: u16,
}

impl Principal {
    /// The owner path: the bonded owner's own tunnel path.
    pub fn owner_path() -> Self {
        Principal { path: Path::Owner, role: Role::Owner, scopes: SCOPE_ALL }
    }

    /// The share path. `role` and `scopes` are the session's HELLO/redeem
    /// verdict; the caller cannot widen them here without holding MANAGE.
    pub fn share_path(role: Role, scopes: u16) -> Self {
        Principal { path: Path::Share, role, scopes }
    }

    /// An unauthenticated share-path session: zero scopes (only unscoped handshake/redeem
    /// methods are allowed), and also the demotion target when a grant is revoked or expires.
    pub fn anonymous() -> Self {
        Principal { path: Path::Share, role: Role::Anonymous, scopes: 0 }
    }

    /// A local bus client. The token is the proof; the local path resolves to
    /// every scope by construction.
    pub fn local(_token: scootie_bus::LocalToken) -> Self {
        Principal { path: Path::Local, role: Role::Owner, scopes: SCOPE_ALL }
    }

    pub fn is_local(&self) -> bool {
        self.path == Path::Local
    }

    /// Owner path or local. Share-path sessions are never owner path, whatever
    /// scopes they carry.
    fn is_owner_path(&self) -> bool {
        matches!(self.path, Path::Owner | Path::Local)
    }
}

/// A method id from the CDDL table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MethodId(pub u16);

/// The method table: `(id, name, minimum scope)` in id order — every
/// non-reserved row of `schema/ble-mux.cddl` §1.6, the single source of truth
/// for the tunnel's method ids. `scopes == 0` means "no scope required".
///
/// A test parses the CDDL file itself and fails on any drift.
pub const METHOD_SCOPES: &[(u16, &str, u16)] = &[
    (0x0001, "session.hello", 0),
    (0x0003, "session.capabilities", 0),
    (0x0010, "access.redeem", 0),
    (0x0011, "access.grant_create", SCOPE_MANAGE),
    (0x0012, "access.grant_list", SCOPE_MANAGE),
    (0x0013, "access.grant_revoke", SCOPE_MANAGE),
    (0x0014, "access.logout", 0),
    (0x0015, "access.pairing_open", SCOPE_MANAGE),
    (0x0100, "telemetry.subscribe", SCOPE_VIEW),
    (0x0101, "telemetry.unsubscribe", SCOPE_VIEW),
    (0x0102, "telemetry.snapshot", SCOPE_VIEW),
    (0x0200, "vehicle.lock", SCOPE_RIDE),
    (0x0201, "vehicle.unlock", SCOPE_RIDE),
    (0x0202, "vehicle.seatbox_open", SCOPE_RIDE),
    (0x0203, "vehicle.blinker", SCOPE_RIDE),
    (0x0204, "vehicle.alarm", SCOPE_RIDE),
    (0x0205, "vehicle.hibernate", SCOPE_CONTROL),
    (0x0206, "vehicle.wake", SCOPE_CONTROL),
    (0x0207, "vehicle.reboot", SCOPE_CONTROL),
    (0x0208, "vehicle.hard_reboot", SCOPE_CONTROL),
    (0x0209, "vehicle.hibernate_for", SCOPE_CONTROL),
    (0x020A, "vehicle.hibernate_cancel", SCOPE_CONTROL),
    (0x0300, "settings.get", SCOPE_VIEW),
    (0x0301, "settings.set", SCOPE_CONTROL),
    (0x0302, "settings.schema", SCOPE_VIEW),
    (0x0400, "navigation.destination_set", SCOPE_RIDE),
    (0x0401, "navigation.destination_clear", SCOPE_RIDE),
    (0x0402, "navigation.saved_list", SCOPE_VIEW),
    (0x0403, "navigation.saved_save", SCOPE_RIDE),
    (0x0404, "navigation.saved_delete", SCOPE_RIDE),
    (0x0500, "keycard.list", SCOPE_MANAGE),
    (0x0501, "keycard.add", SCOPE_MANAGE),
    (0x0502, "keycard.remove", SCOPE_MANAGE),
    (0x0505, "keycard.phone_list", SCOPE_MANAGE),
    (0x0506, "keycard.phone_remove", SCOPE_MANAGE),
    (0x0600, "files.list", SCOPE_MANAGE),
    (0x0601, "files.stat", SCOPE_MANAGE),
    (0x0602, "files.open_read", SCOPE_MANAGE),
    (0x0603, "files.open_write", SCOPE_MANAGE),
    (0x0604, "files.close", SCOPE_MANAGE),
    (0x0605, "files.abort", SCOPE_MANAGE),
    (0x0700, "ota.start", SCOPE_MANAGE),
    (0x0701, "ota.complete", SCOPE_MANAGE),
    (0x0702, "ota.abort", SCOPE_MANAGE),
    (0x0703, "ota.status", SCOPE_VIEW),
    (0x0704, "ota.range_open", SCOPE_MANAGE),
    (0x0705, "ota.range_req", SCOPE_MANAGE),
    (0x0706, "ota.range_end", SCOPE_MANAGE),
    (0x0800, "system.version", SCOPE_VIEW),
    (0x0801, "system.reset_info", SCOPE_DIAG),
    (0x0802, "system.time_set", SCOPE_CONTROL),
    (0x0804, "system.service_mode", SCOPE_CONTROL),
    (0x0805, "system.usb_mode", SCOPE_CONTROL),
    (0x0806, "system.ltc", SCOPE_CONTROL),
    (0x0807, "system.dbc_power", SCOPE_CONTROL),
    (0x0808, "system.forget_bond", SCOPE_MANAGE),
    (0x0809, "system.root_password_set", SCOPE_MANAGE),
];

/// Keys that carry credentials, OTA trust roots, or service-owned internal
/// state: writing them over BLE requires `SCOPE_MANAGE` even though
/// `settings.set` itself is a `CONTROL` method.
pub fn settings_write_requires_manage(key: &str) -> bool {
    key.starts_with("keycard.")
        || key.starts_with("updates.")
        || key.starts_with("cellular.")
        || key.starts_with("internal.")
        || key == "dashboard.hop-on-combo"
        || key == "scooter.onboarding-completed"
}

/// Credential keys that must not be readable by a `VIEW`-only guest via
/// `settings.get` (consistent with `keycard.list` / `keycard.phone_list`
/// requiring `SCOPE_MANAGE`).
pub fn settings_read_requires_manage(key: &str) -> bool {
    key.starts_with("keycard.")
        || matches!(
            key,
            "cellular.password" | "cellular.sim-pin" | "dashboard.hop-on-combo"
        )
}

/// Round-trip for the CDDL table's scope column.
#[cfg(test)]
fn scope_from_cddl(token: &str) -> Option<u16> {
    Some(match token {
        "-" => 0,
        "VIEW" => SCOPE_VIEW,
        "RIDE" => SCOPE_RIDE,
        "CONTROL" => SCOPE_CONTROL,
        "MANAGE" => SCOPE_MANAGE,
        "DIAG" => SCOPE_DIAG,
        _ => return None,
    })
}

/// The only scope decision in the tree.
///
/// Unknown id is [`E_UNKNOWN_METHOD`] before any scope test; a known id outside
/// the principal's scopes is [`E_DENIED`]; a known row with scope `0` is `Ok`.
pub fn authorize(p: &Principal, m: MethodId) -> Result<(), Code> {
    let Some((_, _, scope)) = METHOD_SCOPES.iter().find(|(id, _, _)| *id == m.0) else {
        return Err(E_UNKNOWN_METHOD);
    };
    if *scope == 0 || p.scopes & scope == *scope {
        Ok(())
    } else {
        Err(E_DENIED)
    }
}

/// Owner path only: `Path::Owner` or `Path::Local`. A share-path session is
/// denied even when it carries [`SCOPE_ALL`].
pub fn authorize_owner_path(p: &Principal) -> Result<(), Code> {
    if p.is_owner_path() {
        Ok(())
    } else {
        Err(E_DENIED)
    }
}

/// A grant's state as the grant store reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantState {
    None,
    Active { expires_at: u64 },
    Revoked,
}

/// Grant re-check (§1.5): revocation wins over expiry, and an active grant is
/// valid through its expiry second.
pub fn check_grant(state: GrantState, now_s: u64) -> Result<(), Code> {
    match state {
        GrantState::None => Ok(()),
        GrantState::Active { expires_at } if now_s <= expires_at => Ok(()),
        GrantState::Active { .. } => Err(E_EXPIRED),
        GrantState::Revoked => Err(E_DENIED),
    }
}

/// Per-session failed-redeem ledger. `record()` returns `true` once the limit
/// is reached — the caller ends the session on that verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureCounter {
    limit: u8,
    failures: u8,
}

impl FailureCounter {
    pub const fn new(limit: u8) -> Self {
        FailureCounter { limit, failures: 0 }
    }

    /// Count one failure; `true` means the session must end.
    pub fn record(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.failures >= self.limit
    }

    /// Failures recorded so far.
    pub fn failures(&self) -> u8 {
        self.failures
    }

    /// A fresh session (or a successful redeem) starts over.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CDDL table, parsed exactly as it is written: `id | method | scope |
    /// request | response`. Same algorithm as
    /// `scootie-bluetooth/src/rpc.rs::schema_doc_matches_rpc_table`, extended to
    /// the scope column so a wrong scope fails, not only a wrong id.
    fn cddl_table() -> Vec<(u16, String, u16)> {
        let cddl = include_str!("../../../schema/ble-mux.cddl");
        let mut table = Vec::new();
        for line in cddl.lines() {
            let line = line.trim_start_matches(';').trim();
            let Some((id, rest)) = line.split_once(" | ") else {
                continue;
            };
            let Ok(id) = u16::from_str_radix(id.trim().trim_start_matches("0x"), 16) else {
                continue;
            };
            let mut fields = rest.split('|').map(str::trim);
            let name = fields.next().unwrap_or("");
            if name.is_empty() || name.contains("reserved") {
                continue;
            }
            let scope = fields
                .next()
                .and_then(scope_from_cddl)
                .unwrap_or_else(|| panic!("unparsable scope column for {id:#06x}: {line}"));
            table.push((id, name.to_string(), scope));
        }
        table
    }

    #[test]
    fn method_table_matches_cddl() {
        let cddl = cddl_table();
        assert!(cddl.len() > 50, "parsed {} method rows", cddl.len());
        let ours: Vec<(u16, String, u16)> =
            METHOD_SCOPES.iter().map(|(id, n, s)| (*id, n.to_string(), *s)).collect();
        assert_eq!(ours, cddl, "METHOD_SCOPES drifted from schema/ble-mux.cddl");
        assert!(METHOD_SCOPES.windows(2).all(|w| w[0].0 < w[1].0), "table is not in id order");
    }

    #[test]
    fn pre_dispatch_methods_are_in_the_table() {
        // These three are intercepted before `rpc::dispatch`; the table is what
        // denies an anonymous session them (CONTROL, not "unlisted").
        for (id, name) in [
            (0x0806u16, "system.ltc"),
            (0x0802, "system.time_set"),
            (0x0807, "system.dbc_power"),
        ] {
            let row = METHOD_SCOPES.iter().find(|(m, _, _)| *m == id).expect("listed");
            assert_eq!(row.1, name);
            assert_eq!(row.2, SCOPE_CONTROL);
            assert_eq!(authorize(&Principal::anonymous(), MethodId(id)), Err(E_DENIED));
        }
    }

    #[test]
    fn unknown_id_is_e2_and_never_ok() {
        // For every principal shape, an absent id is e=2 — never `Ok`.
        let principals = [
            Principal::anonymous(),
            Principal::owner_path(),
            Principal::share_path(Role::Owner, SCOPE_ALL),
            Principal::share_path(Role::Guest, SCOPE_ALL),
            Principal::share_path(Role::Anonymous, SCOPE_ALL),
        ];
        for p in principals {
            assert_eq!(authorize(&p, MethodId(0x7FFF)), Err(E_UNKNOWN_METHOD));
            assert_eq!(authorize(&p, MethodId(0x0000)), Err(E_UNKNOWN_METHOD));
            assert_eq!(authorize(&p, MethodId(0x0205 + 0x0100)), Err(E_UNKNOWN_METHOD));
        }
        // The pair that distinguishes the two codes: same principal, known
        // MANAGE row => e=3, absent id => e=2.
        let anon = Principal::anonymous();
        let manage = METHOD_SCOPES.iter().find(|(_, _, s)| *s == SCOPE_MANAGE).unwrap().0;
        assert_eq!(authorize(&anon, MethodId(manage)), Err(E_DENIED));
        assert_eq!(authorize(&anon, MethodId(0x7FFF)), Err(E_UNKNOWN_METHOD));
    }

    #[test]
    fn scope_ladder() {
        let rows = |scope: u16| METHOD_SCOPES.iter().filter(move |(_, _, s)| *s == scope);
        // Unauthenticated anonymous share-path peers hold zero scopes: even VIEW rows
        // (telemetry, settings.get, navigation.saved_list) are denied until redeemed.
        let anon = Principal::anonymous();
        for scoped in [SCOPE_VIEW, SCOPE_RIDE, SCOPE_CONTROL, SCOPE_MANAGE, SCOPE_DIAG] {
            for (id, name, _) in rows(scoped) {
                assert_eq!(
                    authorize(&anon, MethodId(*id)),
                    Err(E_DENIED),
                    "Anonymous must be denied {name} ({id:#06x})"
                );
            }
        }

        // A redeemed guest with VIEW|RIDE: telemetry and ride rows pass, nothing more.
        let guest = Principal::share_path(Role::Guest, SCOPE_VIEW | SCOPE_RIDE);
        for (id, _, s) in METHOD_SCOPES {
            match *s {
                SCOPE_VIEW | SCOPE_RIDE | 0 => assert_eq!(authorize(&guest, MethodId(*id)), Ok(())),
                _ => assert_eq!(authorize(&guest, MethodId(*id)), Err(E_DENIED)),
            }
        }
        for (id, name, _) in rows(SCOPE_MANAGE) {
            assert_eq!(
                authorize(&guest, MethodId(*id)),
                Err(E_DENIED),
                "guest must be denied every MANAGE row, {name} ({id:#06x})"
            );
        }
        // RIDE does not imply CONTROL, and CONTROL does not imply RIDE.
        let control_only = Principal::share_path(Role::Guest, SCOPE_CONTROL);
        let ride_row = METHOD_SCOPES.iter().find(|(_, _, s)| *s == SCOPE_RIDE).unwrap().0;
        let control_row = METHOD_SCOPES.iter().find(|(_, _, s)| *s == SCOPE_CONTROL).unwrap().0;
        assert_eq!(authorize(&control_only, MethodId(ride_row)), Err(E_DENIED));
        assert_eq!(authorize(&control_only, MethodId(control_row)), Ok(()));
        let dis_principal = Principal::share_path(Role::Guest, SCOPE_DIAG);
        let diag_row = METHOD_SCOPES.iter().find(|(_, _, s)| *s == SCOPE_DIAG).unwrap().0;
        assert_eq!(authorize(&dis_principal, MethodId(diag_row)), Ok(()));
        assert_eq!(authorize(&dis_principal, MethodId(control_row)), Err(E_DENIED));

        // The owner path holds every scope.
        for (id, _, _) in METHOD_SCOPES {
            assert_eq!(authorize(&Principal::owner_path(), MethodId(*id)), Ok(()));
        }
    }

    #[test]
    fn owner_path_is_local_or_owner() {
        assert!(Principal::owner_path().is_owner_path());
        assert_eq!(authorize_owner_path(&Principal::owner_path()), Ok(()));
        // Owner *role* on the share path, holding every scope, is still not
        // owner path.
        let share = Principal::share_path(Role::Owner, SCOPE_ALL);
        assert!(!share.is_owner_path());
        assert_eq!(authorize_owner_path(&share), Err(E_DENIED));
        assert_eq!(authorize_owner_path(&Principal::anonymous()), Err(E_DENIED));
    }

    #[test]
    fn remote_principal_is_never_local() {
        // `Path::Local` has no constructor reachable from a session: every
        // remote shape — including one claiming owner role and all scopes —
        // stays non-local and non-owner-path.
        for role in [Role::Owner, Role::Guest, Role::Anonymous] {
            for scopes in [0, SCOPE_VIEW, SCOPE_RIDE, SCOPE_VIEW | SCOPE_RIDE, SCOPE_ALL] {
                let remote = Principal::share_path(role, scopes);
                assert!(!remote.is_local(), "{role:?} {scopes:#06x} must not be local");
                assert!(!remote.is_owner_path(), "{role:?} {scopes:#06x} must not be owner path");
                assert_eq!(authorize_owner_path(&remote), Err(E_DENIED));
            }
        }
        assert!(!Principal::anonymous().is_local());
        assert!(!Principal::owner_path().is_local());
        // Local resolves to all scopes by construction (no token can be minted
        // in a unit test, so the scopes invariant is asserted on the shape).
        for (id, _, _) in METHOD_SCOPES {
            // `owner_path` shares the invariant local is built with.
            assert_eq!(authorize(&Principal::owner_path(), MethodId(*id)), Ok(()));
        }
    }

    #[test]
    fn grant_expiry_and_revocation() {
        let now = 1_000;
        assert_eq!(check_grant(GrantState::None, now), Ok(()));
        assert_eq!(check_grant(GrantState::Active { expires_at: now }, now), Ok(()));
        assert_eq!(check_grant(GrantState::Active { expires_at: now + 1 }, now), Ok(()));
        assert_eq!(check_grant(GrantState::Active { expires_at: now - 1 }, now), Err(E_EXPIRED));
        assert_eq!(check_grant(GrantState::Revoked, now), Err(E_DENIED));
    }

    #[test]
    fn revocation_demotes_to_unscoped_anonymous() {
        // The demotion target: zero scopes on the share path — only unscoped
        // handshake/redeem/logout rows pass; VIEW and all other scopes are denied.
        let demoted = Principal::anonymous();
        assert_eq!(demoted.path, Path::Share);
        assert_eq!(demoted.role, Role::Anonymous);
        assert_eq!(demoted.scopes, 0);
        for (id, _, scope) in METHOD_SCOPES {
            let want = if *scope == 0 { Ok(()) } else { Err(E_DENIED) };
            assert_eq!(authorize(&demoted, MethodId(*id)), want, "id {id:#06x}");
        }
        assert_eq!(SESSION_REVOKED_EVENT, "session.revoked");
    }

    #[test]
    fn five_failures_end_session() {
        let mut counter = FailureCounter::new(MAX_REDEEM_FAILURES);
        for i in 1..MAX_REDEEM_FAILURES {
            assert!(!counter.record(), "failure {i} must not end the session");
        }
        assert!(counter.record(), "the fifth failure ends the session");
        counter.reset();
        assert_eq!(counter.failures(), 0);
        assert!(!counter.record(), "a reset counter starts over");
    }

    #[test]
    fn unscoped_rows_are_ok_for_everyone() {
        for (id, _, _) in METHOD_SCOPES.iter().filter(|(_, _, s)| *s == 0) {
            for p in [
                Principal::anonymous(),
                Principal::share_path(Role::Guest, 0),
                Principal::share_path(Role::Anonymous, 0),
            ] {
                assert_eq!(authorize(&p, MethodId(*id)), Ok(()));
            }
        }
    }
}
