//! Pure zero-dependency role-based access control for the BLE tunnel.
//!
//! This crate is the only place in the tree that decides whether a method id is
//! permitted for a principal. It performs no I/O, has no clock, no dependencies,
//! and no session type: the caller supplies the principal and (for a grant
//! re-check) the time.
//!
//! # The one entry point
//!
//! [`authorize`] answers in the frozen order of `schema/ble-mux.cddl`:
//!
//! 1. an id absent from [`METHOD_SCOPES`] is [`E_UNKNOWN_METHOD`] (`e=2`) —
//!    deny-by-default, and it never returns `Ok` for such an id;
//! 2. an id present but outside the principal's scopes is [`E_DENIED`] (`e=3`).
//!
//! # Paths
//!
//! [`Principal`] is bond-free and lifetime-free. Its fields are private and
//! constructed exclusively via [`Principal::local`], [`Principal::owner_path`],
//! [`Principal::share_path`], or [`Principal::anonymous`].
//!
//! # Grant re-checks
//!
//! [`check_grant`] maps a grant's state to the wire code: expiry is
//! [`E_EXPIRED`] (`e=13`), revocation is [`E_DENIED`] (`e=3`). A revoked grant
//! demotes its session to the anonymous principal ([`Principal::anonymous`])
//! and the service emits [`SESSION_REVOKED_EVENT`]; the crate owns the name so
//! no caller re-spells it. Repeated failed redeems are counted by
//! [`FailureCounter`], whose `true` verdict ends the session.

/// An RPC error code (`ctrl-response` `"e"`), as defined by the CDDL.
pub type Code = u16;

/// Scope bits. The wire values are frozen by `ble-mux.cddl`.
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

/// Failed redeems before the session ends.
pub const MAX_REDEEM_FAILURES: u8 = 5;

/// The `ctrl-event` name emitted when a grant ends a session.
pub const SESSION_REVOKED_EVENT: &str = "session.revoked";

/// Where the principal came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    Owner,
    Share,
    Local,
}

/// The authority a request is made under.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Principal {
    path: Path,
    scopes: u16,
}

impl Principal {
    /// The owner path: the bonded owner's own tunnel path.
    pub fn owner_path() -> Self {
        Principal {
            path: Path::Owner,
            scopes: SCOPE_ALL,
        }
    }

    /// The share path. `scopes` is the session's HELLO/redeem verdict; the
    /// caller cannot widen it here without holding MANAGE.
    pub fn share_path(scopes: u16) -> Self {
        Principal {
            path: Path::Share,
            scopes,
        }
    }

    /// An unauthenticated share-path session: zero scopes (only unscoped handshake/redeem
    /// methods are allowed), and also the demotion target when a grant is revoked or expires.
    pub fn anonymous() -> Self {
        Principal {
            path: Path::Share,
            scopes: 0,
        }
    }

    /// A local bus client: every scope by construction.
    pub fn local() -> Self {
        Principal {
            path: Path::Local,
            scopes: SCOPE_ALL,
        }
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
/// non-reserved row of the method table in `schema/ble-mux.cddl`, the single source of truth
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
    (0x0209, "vehicle.hibernate_for", SCOPE_CONTROL),
    (0x020A, "vehicle.hibernate_cancel", SCOPE_CONTROL),
    (0x0300, "settings.get", SCOPE_VIEW),
    (0x0301, "settings.set", SCOPE_CONTROL),
    (0x0302, "settings.schema", SCOPE_VIEW),
    (0x0400, "navigation.destination_set", SCOPE_RIDE),
    (0x0401, "navigation.destination_clear", SCOPE_RIDE),
    (0x0402, "navigation.saved_list", SCOPE_MANAGE),
    (0x0403, "navigation.saved_save", SCOPE_MANAGE),
    (0x0404, "navigation.saved_delete", SCOPE_MANAGE),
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
    (0x0802, "system.time_set", SCOPE_MANAGE),
    (0x0804, "system.service_mode", SCOPE_MANAGE),
    (0x0806, "system.ltc", SCOPE_CONTROL),
    (0x0807, "system.dbc_power", SCOPE_CONTROL),
    (0x0808, "system.forget_bond", SCOPE_MANAGE),
    (0x0809, "system.root_password_set", SCOPE_MANAGE),
    (0x0900, "history.status", SCOPE_MANAGE),
    (0x0901, "history.read", SCOPE_MANAGE),
    (0x0902, "history.ack", SCOPE_MANAGE),
    (0x0903, "history.flush", SCOPE_MANAGE),
];

/// Minimum BLE scope required to read a settings key via `settings.get`.
///
/// Fail-closed allowlist: only explicitly listed rider-facing preferences and
/// status keys are readable with `SCOPE_VIEW`. Everything else — including
/// `dashboard.saved-locations.*`, `dashboard.hop-on-combo`, `keycard.*`,
/// `cellular.*`, `cloud.*`, `updates.*`, `pm.*`, `engine-ecu.*`, battery/USB
/// safety keys, `internal.*`, and any unknown/future key — requires `SCOPE_MANAGE`.
pub fn settings_read_scope(key: &str) -> u16 {
    match key {
        "dashboard.theme"
        | "dashboard.backlight-mode"
        | "dashboard.road-display"
        | "dashboard.map.view-mode"
        | "dashboard.shortcut-menu.items"
        | "dashboard.service-mode-active"
        | "trip.counter-reset"
        | "alarm.enabled"
        | "scooter.onboarding-completed"
        | "scooter.enable-horn"
        | "scooter.horn-when-seatbox-open"
        | "scooter.dbc-blinker-led"
        | "scooter.open-seatbox-on-unlock"
        | "scooter.auto-standby-seconds"
        | "scooter.lock-on-bluetooth-disconnect-seconds"
        | "scooter.brake-hibernation" => SCOPE_VIEW,
        _ => SCOPE_MANAGE,
    }
}

/// Minimum BLE scope required to write a settings key via `settings.set`.
///
/// Fail-closed allowlist: only explicitly listed UI/trip preferences are
/// writable with `SCOPE_CONTROL`. Everything else — including alarm, vehicle
/// safety, power, ECU, battery, USB, saved locations, credentials, cloud,
/// OTA, and any unknown/future key — requires `SCOPE_MANAGE`.
pub fn settings_write_scope(key: &str) -> u16 {
    match key {
        "dashboard.theme"
        | "dashboard.backlight-mode"
        | "dashboard.road-display"
        | "dashboard.map.view-mode"
        | "dashboard.shortcut-menu.items"
        | "trip.counter-reset" => SCOPE_CONTROL,
        _ => SCOPE_MANAGE,
    }
}

fn authorize_setting(p: &Principal, key: &str, required: u16) -> Result<(), Code> {
    // Cloud provisioning credentials are local/owner only: even a forged
    // share-path session carrying SCOPE_ALL must never read or write them.
    if key.starts_with("cloud.") && !p.is_owner_path() {
        return Err(E_DENIED);
    }
    if required == 0 || p.scopes & required == required {
        Ok(())
    } else {
        Err(E_DENIED)
    }
}

/// Authorize `settings.get` for one key under the session's principal.
pub fn authorize_settings_read(p: &Principal, key: &str) -> Result<(), Code> {
    authorize_setting(p, key, settings_read_scope(key))
}

/// Authorize `settings.set` for one key under the session's principal.
pub fn authorize_settings_write(p: &Principal, key: &str) -> Result<(), Code> {
    authorize_setting(p, key, settings_write_scope(key))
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

/// Grant re-check: revocation wins over expiry, and an active grant is
/// valid strictly before its expiry second (`now_s < expires_at`).
pub fn check_grant(state: GrantState, now_s: u64) -> Result<(), Code> {
    match state {
        GrantState::None => Ok(()),
        GrantState::Active { expires_at } if now_s < expires_at => Ok(()),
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
        let ours: Vec<(u16, String, u16)> = METHOD_SCOPES
            .iter()
            .map(|(id, n, s)| (*id, n.to_string(), *s))
            .collect();
        assert_eq!(ours, cddl, "METHOD_SCOPES drifted from schema/ble-mux.cddl");
        assert!(
            METHOD_SCOPES.windows(2).all(|w| w[0].0 < w[1].0),
            "table is not in id order"
        );
    }

    #[test]
    fn pre_dispatch_methods_are_in_the_table() {
        // These three are intercepted before `rpc::dispatch`; the table is what
        // denies an anonymous session them (configured scope, not "unlisted").
        for (id, name, expected_scope) in [
            (0x0806u16, "system.ltc", SCOPE_CONTROL),
            (0x0802, "system.time_set", SCOPE_MANAGE),
            (0x0807, "system.dbc_power", SCOPE_CONTROL),
        ] {
            let row = METHOD_SCOPES
                .iter()
                .find(|(m, _, _)| *m == id)
                .expect("listed");
            assert_eq!(row.1, name);
            assert_eq!(row.2, expected_scope);
            assert_eq!(
                authorize(&Principal::anonymous(), MethodId(id)),
                Err(E_DENIED)
            );
        }
    }

    #[test]
    fn unknown_id_is_e2_and_never_ok() {
        // For every principal shape, an absent id is e=2 — never `Ok`.
        let principals = [
            Principal::anonymous(),
            Principal::owner_path(),
            Principal::local(),
            Principal::share_path(SCOPE_ALL),
            Principal::share_path(0),
        ];
        for p in principals {
            assert_eq!(authorize(&p, MethodId(0x7FFF)), Err(E_UNKNOWN_METHOD));
            assert_eq!(authorize(&p, MethodId(0x0000)), Err(E_UNKNOWN_METHOD));
            assert_eq!(
                authorize(&p, MethodId(0x0205 + 0x0100)),
                Err(E_UNKNOWN_METHOD)
            );
        }
        // The pair that distinguishes the two codes: same principal, known
        // MANAGE row => e=3, absent id => e=2.
        let anon = Principal::anonymous();
        let manage = METHOD_SCOPES
            .iter()
            .find(|(_, _, s)| *s == SCOPE_MANAGE)
            .unwrap()
            .0;
        assert_eq!(authorize(&anon, MethodId(manage)), Err(E_DENIED));
        assert_eq!(authorize(&anon, MethodId(0x7FFF)), Err(E_UNKNOWN_METHOD));
    }

    #[test]
    fn scope_ladder() {
        let rows = |scope: u16| METHOD_SCOPES.iter().filter(move |(_, _, s)| *s == scope);
        // Unauthenticated anonymous share-path peers hold zero scopes: even VIEW rows
        // (telemetry, settings.get, system.version) are denied until redeemed.
        let anon = Principal::anonymous();
        for scoped in [
            SCOPE_VIEW,
            SCOPE_RIDE,
            SCOPE_CONTROL,
            SCOPE_MANAGE,
            SCOPE_DIAG,
        ] {
            for (id, name, _) in rows(scoped) {
                assert_eq!(
                    authorize(&anon, MethodId(*id)),
                    Err(E_DENIED),
                    "Anonymous must be denied {name} ({id:#06x})"
                );
            }
        }

        // A redeemed guest with VIEW|RIDE: telemetry and ride rows pass, nothing more.
        let guest = Principal::share_path(SCOPE_VIEW | SCOPE_RIDE);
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
        let control_only = Principal::share_path(SCOPE_CONTROL);
        let ride_row = METHOD_SCOPES
            .iter()
            .find(|(_, _, s)| *s == SCOPE_RIDE)
            .unwrap()
            .0;
        let control_row = METHOD_SCOPES
            .iter()
            .find(|(_, _, s)| *s == SCOPE_CONTROL)
            .unwrap()
            .0;
        assert_eq!(authorize(&control_only, MethodId(ride_row)), Err(E_DENIED));
        assert_eq!(authorize(&control_only, MethodId(control_row)), Ok(()));
        let dis_principal = Principal::share_path(SCOPE_DIAG);
        let diag_row = METHOD_SCOPES
            .iter()
            .find(|(_, _, s)| *s == SCOPE_DIAG)
            .unwrap()
            .0;
        assert_eq!(authorize(&dis_principal, MethodId(diag_row)), Ok(()));
        assert_eq!(
            authorize(&dis_principal, MethodId(control_row)),
            Err(E_DENIED)
        );

        // The owner path holds every scope.
        for (id, _, _) in METHOD_SCOPES {
            assert_eq!(authorize(&Principal::owner_path(), MethodId(*id)), Ok(()));
        }
    }

    #[test]
    fn owner_path_is_local_or_owner() {
        assert!(Principal::owner_path().is_owner_path());
        assert!(Principal::local().is_owner_path());
        assert!(Principal::local().is_local());
        assert_eq!(authorize_owner_path(&Principal::owner_path()), Ok(()));
        assert_eq!(authorize_owner_path(&Principal::local()), Ok(()));
        // Share path holding every scope is still not owner path.
        let share = Principal::share_path(SCOPE_ALL);
        assert!(!share.is_owner_path());
        assert_eq!(authorize_owner_path(&share), Err(E_DENIED));
        assert_eq!(authorize_owner_path(&Principal::anonymous()), Err(E_DENIED));
    }

    #[test]
    fn remote_principal_is_never_local() {
        for scopes in [
            0,
            SCOPE_VIEW,
            SCOPE_RIDE,
            SCOPE_VIEW | SCOPE_RIDE,
            SCOPE_ALL,
        ] {
            let remote = Principal::share_path(scopes);
            assert!(!remote.is_local(), "{scopes:#06x} must not be local");
            assert!(
                !remote.is_owner_path(),
                "{scopes:#06x} must not be owner path"
            );
            assert_eq!(authorize_owner_path(&remote), Err(E_DENIED));
        }
        assert!(!Principal::anonymous().is_local());
        assert!(!Principal::owner_path().is_local());
        for (id, _, _) in METHOD_SCOPES {
            assert_eq!(authorize(&Principal::local(), MethodId(*id)), Ok(()));
            assert_eq!(authorize(&Principal::owner_path(), MethodId(*id)), Ok(()));
        }
    }

    #[test]
    fn grant_expiry_and_revocation() {
        let now = 1_000;
        assert_eq!(check_grant(GrantState::None, now), Ok(()));
        assert_eq!(
            check_grant(GrantState::Active { expires_at: now }, now),
            Err(E_EXPIRED)
        );
        assert_eq!(
            check_grant(
                GrantState::Active {
                    expires_at: now + 1
                },
                now
            ),
            Ok(())
        );
        assert_eq!(
            check_grant(
                GrantState::Active {
                    expires_at: now - 1
                },
                now
            ),
            Err(E_EXPIRED)
        );
        assert_eq!(check_grant(GrantState::Revoked, now), Err(E_DENIED));
    }

    #[test]
    fn revocation_demotes_to_unscoped_anonymous() {
        // The demotion target: zero scopes on the share path — only unscoped
        // handshake/redeem/logout rows pass; VIEW and all other scopes are denied.
        let demoted = Principal::anonymous();
        assert_eq!(demoted.path, Path::Share);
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
            for p in [Principal::anonymous(), Principal::share_path(0)] {
                assert_eq!(authorize(&p, MethodId(*id)), Ok(()));
            }
        }
    }

    #[test]
    fn guests_cannot_read_or_write_cloud_settings() {
        const CLOUD_KEYS: &[&str] = &[
            "cloud.enabled",
            "cloud.identifier",
            "cloud.server-url",
            "cloud.token",
        ];
        for key in CLOUD_KEYS {
            assert_eq!(settings_read_scope(key), SCOPE_MANAGE, "{key}");
            assert_eq!(settings_write_scope(key), SCOPE_MANAGE, "{key}");
        }
        // RIDE|CONTROL guests, anonymous peers, and even a share-path session
        // carrying every scope bit are denied cloud.* reads and writes.
        for guest in [
            Principal::share_path(SCOPE_RIDE | SCOPE_CONTROL),
            Principal::share_path(SCOPE_ALL),
            Principal::anonymous(),
        ] {
            for key in CLOUD_KEYS {
                assert_eq!(
                    authorize_settings_read(&guest, key),
                    Err(E_DENIED),
                    "guest read {key}"
                );
                assert_eq!(
                    authorize_settings_write(&guest, key),
                    Err(E_DENIED),
                    "guest write {key}"
                );
            }
        }
        // Owner and local paths still manage cloud provisioning.
        for owner in [Principal::owner_path(), Principal::local()] {
            for key in CLOUD_KEYS {
                assert_eq!(authorize_settings_read(&owner, key), Ok(()), "{key}");
                assert_eq!(authorize_settings_write(&owner, key), Ok(()), "{key}");
            }
        }
        // Non-cloud CONTROL preferences remain writable by a guest.
        let guest = Principal::share_path(SCOPE_VIEW | SCOPE_RIDE | SCOPE_CONTROL);
        assert_eq!(authorize_settings_write(&guest, "dashboard.theme"), Ok(()));
        assert_eq!(authorize_settings_read(&guest, "dashboard.theme"), Ok(()));
    }

    #[test]
    fn navigation_saved_methods_require_manage() {
        let guest = Principal::share_path(SCOPE_VIEW | SCOPE_RIDE | SCOPE_CONTROL);
        for (id, name) in [
            (0x0402u16, "navigation.saved_list"),
            (0x0403, "navigation.saved_save"),
            (0x0404, "navigation.saved_delete"),
            (0x0802, "system.time_set"),
            (0x0804, "system.service_mode"),
        ] {
            let row = METHOD_SCOPES
                .iter()
                .find(|(m, _, _)| *m == id)
                .expect("listed");
            assert_eq!(row.1, name);
            assert_eq!(row.2, SCOPE_MANAGE);
            assert_eq!(authorize(&guest, MethodId(id)), Err(E_DENIED));
            assert_eq!(authorize(&Principal::owner_path(), MethodId(id)), Ok(()));
        }
    }

    /// Every static key in `settings.capnp` MUST be explicitly classified here.
    /// Adding a new key to `settings.capnp` fails this test until an explicit
    /// RBAC decision is recorded, while `settings_read_scope`/`settings_write_scope`
    /// fail closed to `SCOPE_MANAGE` for any unclassified or dynamic key.
    #[test]
    fn settings_schema_completeness_and_fail_closed_allowlists() {
        use std::collections::BTreeMap;

        const CLASSIFIED: &[(&str, u16, u16)] = &[
            // Alarm
            ("alarm.duration", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.enabled", SCOPE_VIEW, SCOPE_MANAGE),
            ("alarm.hairtrigger", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.hairtrigger-duration", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.honk", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.l1-cooldown", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.seatbox-trigger", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.trigger.handlebar", SCOPE_MANAGE, SCOPE_MANAGE),
            ("alarm.trigger.motion", SCOPE_MANAGE, SCOPE_MANAGE),
            // Cellular
            ("cellular.apn", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cellular.auth", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cellular.password", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cellular.sim-pin", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cellular.username", SCOPE_MANAGE, SCOPE_MANAGE),
            // Cloud provisioning
            ("cloud.enabled", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cloud.identifier", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cloud.server-url", SCOPE_MANAGE, SCOPE_MANAGE),
            ("cloud.token", SCOPE_MANAGE, SCOPE_MANAGE),
            // Dashboard
            ("dashboard.backlight-mode", SCOPE_VIEW, SCOPE_CONTROL),
            ("dashboard.hop-on-combo", SCOPE_MANAGE, SCOPE_MANAGE),
            ("dashboard.map.view-mode", SCOPE_VIEW, SCOPE_CONTROL),
            ("dashboard.road-display", SCOPE_VIEW, SCOPE_CONTROL),
            (
                "dashboard.saved-locations.0.created-at",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "dashboard.saved-locations.0.label",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "dashboard.saved-locations.0.last-used-at",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "dashboard.saved-locations.0.latitude",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "dashboard.saved-locations.0.longitude",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "dashboard.saved-locations.0.uuid",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            ("dashboard.service-mode-active", SCOPE_VIEW, SCOPE_MANAGE),
            ("dashboard.shortcut-menu.items", SCOPE_VIEW, SCOPE_CONTROL),
            ("dashboard.theme", SCOPE_VIEW, SCOPE_CONTROL),
            // Engine ECU
            ("engine-ecu.boost", SCOPE_MANAGE, SCOPE_MANAGE),
            ("engine-ecu.kers", SCOPE_MANAGE, SCOPE_MANAGE),
            ("engine-ecu.kers-power", SCOPE_MANAGE, SCOPE_MANAGE),
            ("engine-ecu.kers-power-dual", SCOPE_MANAGE, SCOPE_MANAGE),
            // Internal
            ("internal.trip-counter", SCOPE_MANAGE, SCOPE_MANAGE),
            // Keycard
            ("keycard.authorized", SCOPE_MANAGE, SCOPE_MANAGE),
            ("keycard.labels", SCOPE_MANAGE, SCOPE_MANAGE),
            ("keycard.masters", SCOPE_MANAGE, SCOPE_MANAGE),
            ("keycard.phone-keys", SCOPE_MANAGE, SCOPE_MANAGE),
            // Power manager
            ("pm.default-state", SCOPE_MANAGE, SCOPE_MANAGE),
            ("pm.hibernation-timer", SCOPE_MANAGE, SCOPE_MANAGE),
            (
                "pm.last-ditch-hibernate-enabled",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            ("pm.scheduled-hibernate-cron", SCOPE_MANAGE, SCOPE_MANAGE),
            (
                "pm.scheduled-hibernate-duration",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            ("pm.scheduled-hibernate-enabled", SCOPE_MANAGE, SCOPE_MANAGE),
            ("pm.suspend-when-online", SCOPE_MANAGE, SCOPE_MANAGE),
            ("pm.wake-timer-ack-timeout", SCOPE_MANAGE, SCOPE_MANAGE),
            ("pm.wake-timer-max-seconds", SCOPE_MANAGE, SCOPE_MANAGE),
            // Scooter
            ("scooter.auto-standby-seconds", SCOPE_VIEW, SCOPE_MANAGE),
            (
                "scooter.battery-aux-low-keep-active-enter-mv",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "scooter.battery-aux-low-keep-active-exit-mv",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            (
                "scooter.battery-keep-active-on-seatbox-open",
                SCOPE_MANAGE,
                SCOPE_MANAGE,
            ),
            ("scooter.brake-hibernation", SCOPE_VIEW, SCOPE_MANAGE),
            ("scooter.dbc-blinker-led", SCOPE_VIEW, SCOPE_MANAGE),
            ("scooter.dual-battery", SCOPE_MANAGE, SCOPE_MANAGE),
            ("scooter.enable-horn", SCOPE_VIEW, SCOPE_MANAGE),
            ("scooter.handlebar-unlocked", SCOPE_MANAGE, SCOPE_MANAGE),
            ("scooter.horn-when-seatbox-open", SCOPE_VIEW, SCOPE_MANAGE),
            (
                "scooter.lock-on-bluetooth-disconnect-seconds",
                SCOPE_VIEW,
                SCOPE_MANAGE,
            ),
            ("scooter.max-voltage-delta", SCOPE_MANAGE, SCOPE_MANAGE),
            ("scooter.onboarding-completed", SCOPE_VIEW, SCOPE_MANAGE),
            ("scooter.open-seatbox-on-unlock", SCOPE_VIEW, SCOPE_MANAGE),
            ("scooter.usb0-policy", SCOPE_MANAGE, SCOPE_MANAGE),
            // Trip
            ("trip.counter-reset", SCOPE_VIEW, SCOPE_CONTROL),
            // Updates
            ("updates.dbc.channel", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.dbc.check-interval", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.dbc.dry-run", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.dbc.last-check-time", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.dbc.releases-url", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.mdb.channel", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.mdb.check-interval", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.mdb.dry-run", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.mdb.last-check-time", SCOPE_MANAGE, SCOPE_MANAGE),
            ("updates.mdb.releases-url", SCOPE_MANAGE, SCOPE_MANAGE),
        ];

        let mut classified = BTreeMap::new();
        for &(key, read_scope, write_scope) in CLASSIFIED {
            assert!(
                classified.insert(key, (read_scope, write_scope)).is_none(),
                "duplicate key in CLASSIFIED table: {key}"
            );
        }

        use std::collections::BTreeSet;

        let capnp = include_str!("../../../schema/settings.capnp");
        let mut schema_keys = BTreeSet::new();
        let mut in_settings = false;
        for line in capnp.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("const defaults ") {
                in_settings = true;
                continue;
            }
            if !in_settings {
                continue;
            }
            if trimmed == "];" {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("(key = \"") {
                if let Some((key, _)) = rest.split_once('"') {
                    assert!(
                        schema_keys.insert(key),
                        "duplicate key in settings.capnp: {key}"
                    );
                }
            }
        }
        assert!(
            schema_keys.len() >= 65,
            "parsed only {} keys from settings.capnp",
            schema_keys.len()
        );
        for key in &schema_keys {
            assert!(
                classified.contains_key(*key),
                "settings.capnp key {key:?} is missing from RBAC CLASSIFIED table"
            );
        }
        for key in classified.keys() {
            assert!(
                schema_keys.contains(*key),
                "stale key {key:?} in RBAC CLASSIFIED table is absent from settings.capnp"
            );
        }

        for (&key, &(want_read, want_write)) in &classified {
            assert_eq!(
                settings_read_scope(key),
                want_read,
                "settings_read_scope mismatch for {key}"
            );
            assert_eq!(
                settings_write_scope(key),
                want_write,
                "settings_write_scope mismatch for {key}"
            );
        }

        // Dynamic indexed keys and unknown keys always fail closed to SCOPE_MANAGE.
        for dynamic_or_unknown in [
            "dashboard.saved-locations.1.label",
            "dashboard.saved-locations.29.latitude",
            "future.unclassified-key",
            "",
        ] {
            assert_eq!(
                settings_read_scope(dynamic_or_unknown),
                SCOPE_MANAGE,
                "read must fail closed for {dynamic_or_unknown:?}"
            );
            assert_eq!(
                settings_write_scope(dynamic_or_unknown),
                SCOPE_MANAGE,
                "write must fail closed for {dynamic_or_unknown:?}"
            );
        }
    }
}
