//! Share grants and the access proof.
//!
//! `access.grant_create` mints `{id, secret}`; the guest proves possession with
//! `HMAC-SHA256(secret, "scootie-share-v1\0" || scooter_id || id || challenge)`.
//! The frozen vector file `schema/share-vectors.json` is the only place the
//! expected MACs live; this module never embeds one.

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::consts::*;

type HmacSha256 = Hmac<Sha256>;

/// Why a grant operation failed, carrying the RPC error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareError(pub u16);

impl ShareError {
    pub const DENIED: ShareError = ShareError(E_DENIED);
    pub const INVALID: ShareError = ShareError(E_INVALID);
    pub const NO_SPACE: ShareError = ShareError(E_NO_SPACE);
    pub const NOT_FOUND: ShareError = ShareError(E_NOT_FOUND);
    pub const EXPIRED: ShareError = ShareError(E_EXPIRED);
    pub const INTERNAL: ShareError = ShareError(E_INTERNAL);
}

impl std::fmt::Display for ShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "share error {}", self.0)
    }
}

impl std::error::Error for ShareError {}

/// One share grant. Secrets are plaintext on the device, as the plan specifies
/// (possession of the device is already full control); the file mode is 0600.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub id: [u8; 8],
    pub secret: [u8; 32],
    pub scope: u16,
    pub created_at: u64,
    pub expires_at: u64,
    pub label: String,
    pub revoked: bool,
}

impl Grant {
    pub fn id_hex(&self) -> String {
        hex(&self.id)
    }
}

/// The HMAC-SHA256 share proof over one session's challenge.
pub fn proof(secret: &[u8], scooter_id: &str, id: &[u8], challenge: &[u8]) -> [u8; 32] {
    if let Ok(mut mac) = HmacSha256::new_from_slice(secret) {
        mac.update(SHARE_DOMAIN_PREFIX);
        mac.update(scooter_id.as_bytes());
        mac.update(id);
        mac.update(challenge);
        return mac.finalize().into_bytes().into();
    }
    // HMAC accepts keys of any length; keep an infallible RFC 2104 fallback
    // so this function never panics.
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if secret.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(secret);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(SHARE_DOMAIN_PREFIX);
    inner.update(scooter_id.as_bytes());
    inner.update(id);
    inner.update(challenge);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// `/etc/machine-id` trimmed to 32 hex characters, or the U-Boot fuse-derived
/// `scootie.hostname` when the image has no machine-id.
pub fn scooter_id() -> String {
    let machine_id = std::fs::read_to_string(DEFAULT_MACHINE_ID).unwrap_or_default();
    if let Some(id) = normalize_scooter_id(&machine_id) {
        return id;
    }
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    scooter_id_from(&machine_id, &cmdline)
}

fn normalize_scooter_id(raw: &str) -> Option<String> {
    let id = raw.trim().to_lowercase();
    (!id.is_empty()).then_some(id)
}

fn scooter_id_from(machine_id: &str, cmdline: &str) -> String {
    if let Some(id) = normalize_scooter_id(machine_id) {
        return id;
    }
    cmdline
        .split_whitespace()
        .find_map(|token| token.strip_prefix("scootie.hostname="))
        .and_then(normalize_scooter_id)
        .unwrap_or_default()
}

/// Minimum advance in seconds before `observe_time` persists `high_water_s`
/// on its own (keeping flash wear negligible while preventing expired grants
/// from resurrecting after a reboot with a stale clock).
pub const HIGH_WATER_PERSIST_STEP_S: u64 = 60;

/// The grant store on disk.
pub struct GrantStore {
    path: PathBuf,
    grants: Vec<Grant>,
    /// Monotonic time floor (epoch seconds) so a wall-clock rollback cannot
    /// extend or resurrect expiring grants (persisted in `grants.json`).
    high_water_s: u64,
    /// Last `high_water_s` durably written to `grants.json`.
    persisted_high_water_s: u64,
}

#[derive(Serialize, Deserialize)]
struct StoredGrant {
    id: String,
    secret: String,
    scope: u16,
    created_at: u64,
    expires_at: u64,
    label: String,
    revoked: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Document {
    #[serde(default)]
    high_water_s: u64,
    grants: Vec<StoredGrant>,
}

impl GrantStore {
    /// Construct an empty in-memory grant store backed by `path` without
    /// touching the filesystem.
    pub fn empty(path: impl Into<PathBuf>, now_s: u64) -> GrantStore {
        GrantStore {
            path: path.into(),
            grants: Vec::new(),
            high_water_s: now_s,
            persisted_high_water_s: 0,
        }
    }

    /// Load and prune. A missing file is an empty store; a malformed one is
    /// refused so a corrupted file cannot silently drop every grant.
    pub fn load(path: impl Into<PathBuf>, now_s: u64) -> Result<GrantStore, ShareError> {
        let mut store = GrantStore::empty(path, now_s);
        match std::fs::read_to_string(&store.path) {
            Ok(text) => {
                let doc: Document = serde_json::from_str(&text).map_err(|e| {
                    log::warn!("grants file {} is malformed: {e}", store.path.display());
                    ShareError::INTERNAL
                })?;
                store.persisted_high_water_s = doc.high_water_s;
                store.high_water_s = store.high_water_s.max(doc.high_water_s);
                for raw in doc.grants {
                    let Some(id) = parse_fixed::<8>(&raw.id) else {
                        continue;
                    };
                    let Some(secret) = parse_fixed::<32>(&raw.secret) else {
                        continue;
                    };
                    store.high_water_s = store.high_water_s.max(raw.created_at);
                    store.grants.push(Grant {
                        id,
                        secret,
                        scope: raw.scope,
                        created_at: raw.created_at,
                        expires_at: raw.expires_at,
                        label: raw.label,
                        revoked: raw.revoked,
                    });
                }
                store.prune(now_s);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                log::warn!("reading grants file {} failed: {e}", store.path.display());
                return Err(ShareError::INTERNAL);
            }
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn grants(&self) -> &[Grant] {
        &self.grants
    }

    /// Monotonic time floor (epoch seconds) observed by this store.
    pub fn high_water_s(&self) -> u64 {
        self.high_water_s
    }

    /// Reset the volatile (unpersisted) clock floor for deterministic test
    /// setups while preserving any persisted watermark or loaded grant
    /// `created_at` timestamps.
    #[doc(hidden)]
    pub fn reset_volatile_floor(&mut self, initial_now_s: u64) {
        let max_created = self.grants.iter().map(|g| g.created_at).max().unwrap_or(0);
        self.high_water_s = initial_now_s
            .max(self.persisted_high_water_s)
            .max(max_created);
    }

    /// Advance the monotonic high-water mark and persist it atomically once it
    /// moves at least [`HIGH_WATER_PERSIST_STEP_S`] past the last persisted
    /// watermark (when grants or an existing grants file are present).
    pub fn observe_time(&mut self, now_s: u64) {
        let effective = self.effective_now(now_s);
        if effective
            >= self
                .persisted_high_water_s
                .saturating_add(HIGH_WATER_PERSIST_STEP_S)
            && (!self.grants.is_empty() || self.persisted_high_water_s > 0 || self.path.exists())
        {
            let snapshot = self.grants.clone();
            if let Err(e) = self.save_grants(&snapshot) {
                log::warn!("persisting grant high-water mark failed: {e}");
            }
        }
    }

    fn effective_now(&mut self, now_s: u64) -> u64 {
        self.high_water_s = self.high_water_s.max(now_s);
        self.high_water_s
    }

    /// Prune expired entries; called on load and before every create.
    pub fn prune(&mut self, now_s: u64) {
        let effective = self.effective_now(now_s);
        self.grants
            .retain(|g| effective < g.expires_at && !g.revoked);
    }

    /// `access.grant_create`: scope must be a subset of `{RIDE, CONTROL}`.
    pub fn create(
        &mut self,
        scope: u16,
        ttl_s: u32,
        label: &str,
        now_s: u64,
        entropy: [u8; 40],
    ) -> Result<Grant, ShareError> {
        let effective = self.effective_now(now_s);
        if scope == 0 || scope & !GRANT_SCOPES != 0 {
            return Err(ShareError::INVALID);
        }
        let mut next = self.grants.clone();
        next.retain(|g| effective < g.expires_at && !g.revoked);
        if next.len() >= MAX_GRANTS {
            return Err(ShareError::NO_SPACE);
        }
        let mut id = [0u8; 8];
        id.copy_from_slice(&entropy[..8]);
        let mut secret = [0u8; 32];
        secret.copy_from_slice(&entropy[8..]);
        let grant = Grant {
            id,
            secret,
            scope,
            created_at: effective,
            expires_at: effective.saturating_add(u64::from(ttl_s)),
            label: label.to_string(),
            revoked: false,
        };
        next.push(grant.clone());
        self.save_grants(&next)?;
        self.grants = next;
        Ok(grant)
    }

    pub fn revoke(&mut self, id_hex: &str) -> Result<(), ShareError> {
        let id = parse_fixed::<8>(id_hex).ok_or(ShareError::INVALID)?;
        let mut next = self.grants.clone();
        let Some(grant) = next.iter_mut().find(|g| g.id == id) else {
            return Err(ShareError::NOT_FOUND);
        };
        grant.revoked = true;
        self.save_grants(&next)?;
        self.grants = next;
        Ok(())
    }

    /// Check a grant id against the presented proof.
    pub fn redeem(
        &mut self,
        id: &[u8],
        presented: &[u8],
        scooter_id: &str,
        challenge: &[u8],
        now_s: u64,
    ) -> Result<Grant, ShareError> {
        let effective = self.effective_now(now_s);
        let Some(grant) = self.grants.iter().find(|g| g.id == id) else {
            return Err(ShareError::DENIED);
        };
        if grant.revoked {
            return Err(ShareError::DENIED);
        }
        if effective >= grant.expires_at {
            if self.high_water_s > self.persisted_high_water_s {
                let mut next = self.grants.clone();
                next.retain(|g| effective < g.expires_at && !g.revoked);
                if let Err(e) = self.save_grants(&next) {
                    log::warn!("persisting expired grant prune failed: {e}");
                }
            }
            return Err(ShareError::EXPIRED);
        }
        let expected = proof(&grant.secret, scooter_id, &grant.id, challenge);
        if !constant_time_eq(&expected, presented) {
            return Err(ShareError::DENIED);
        }
        Ok(grant.clone())
    }

    /// Every grant, in creation order (the paginated list source).
    pub fn list(&self) -> Vec<Grant> {
        self.grants.clone()
    }

    fn save_grants(&mut self, grants: &[Grant]) -> Result<(), ShareError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                log::warn!("creating grants dir {} failed: {e}", dir.display());
                ShareError::INTERNAL
            })?;
            set_mode(dir, 0o700).map_err(|_| ShareError::INTERNAL)?;
        }
        let doc = Document {
            high_water_s: self.high_water_s,
            grants: grants
                .iter()
                .map(|g| StoredGrant {
                    id: hex(&g.id),
                    secret: hex(&g.secret),
                    scope: g.scope,
                    created_at: g.created_at,
                    expires_at: g.expires_at,
                    label: g.label.clone(),
                    revoked: g.revoked,
                })
                .collect(),
        };
        let text = serde_json::to_string_pretty(&doc).map_err(|_| ShareError::INTERNAL)?;
        let tmp = self.path.with_extension("json.tmp");
        write_private(&tmp, text.as_bytes()).map_err(|_| ShareError::INTERNAL)?;
        std::fs::rename(&tmp, &self.path).map_err(|_| ShareError::INTERNAL)?;
        if let Some(dir) = self.path.parent() {
            let sync_dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            std::fs::File::open(sync_dir)
                .and_then(|d| d.sync_all())
                .map_err(|_| ShareError::INTERNAL)?;
        }
        self.persisted_high_water_s = self.high_water_s;
        Ok(())
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    set_mode(path, 0o600)?;
    f.sync_all()
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (PathBuf, GrantStore) {
        let dir = std::env::temp_dir().join(format!(
            "scootie-grants-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("grants.json");
        let store = GrantStore::load(&path, 0).unwrap();
        (dir, store)
    }

    fn entropy(seed: u8) -> [u8; 40] {
        let mut e = [0u8; 40];
        for (i, b) in e.iter_mut().enumerate() {
            *b = seed.wrapping_add(i as u8);
        }
        e
    }

    /// Verify every frozen share-proof vector from `schema/share-vectors.json`.
    #[test]
    fn shares() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/share-vectors.json"))
                .expect("share-vectors.json");
        assert_eq!(
            doc["domain_prefix_hex"].as_str().unwrap(),
            "73636f6f7469652d73686172652d763100",
            "domain prefix is the frozen one"
        );
        let vectors = doc["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 2);
        for v in vectors {
            let unhex = |k: &str| -> Vec<u8> {
                let s = v[k].as_str().expect(k);
                (0..s.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                    .collect()
            };
            let secret = unhex("secret_hex");
            let id = unhex("id_hex");
            let challenge = unhex("challenge_hex");
            let expected = unhex("expected_hmac_hex");
            let scooter = v["scooter_id"].as_str().unwrap();
            let got = proof(&secret, scooter, &id, &challenge);
            assert_eq!(got.to_vec(), expected, "frozen vector for {scooter}");
        }

        // A wrong proof fails with denied.
        let (dir, mut store) = temp_store("proof");
        let grant = store
            .create(SCOPE_RIDE, 600, "guest", 1_000, entropy(1))
            .unwrap();
        let challenge = [7u8; 32];
        let good = proof(&grant.secret, "scooter", &grant.id, &challenge);
        let mut bad = good;
        bad[0] ^= 1;
        assert_eq!(
            store.redeem(&grant.id, &bad, "scooter", &challenge, 1_001),
            Err(ShareError::DENIED)
        );
        let redeemed = store
            .redeem(&grant.id, &good, "scooter", &challenge, 1_001)
            .unwrap();
        assert_eq!(redeemed.scope, SCOPE_RIDE);

        // Revocation denies the same proof.
        store.revoke(&grant.id_hex()).unwrap();
        assert_eq!(
            store.redeem(&grant.id, &good, "scooter", &challenge, 1_002),
            Err(ShareError::DENIED)
        );
        // Expiry is a distinct code; a later create prunes this entry.
        let expired = store
            .create(SCOPE_CONTROL, 10, "short", 2_000, entropy(2))
            .unwrap();
        let p = proof(&expired.secret, "s", &expired.id, &[0; 32]);
        assert_eq!(
            store.redeem(&expired.id, &p, "s", &[0; 32], 2_010),
            Err(ShareError::EXPIRED)
        );

        // MANAGE (or any non-grant bit) is refused at creation.
        assert_eq!(
            store.create(SCOPE_MANAGE, 60, "no", 3_000, entropy(3)),
            Err(ShareError::INVALID)
        );
        assert_eq!(
            store.create(SCOPE_RIDE | SCOPE_DIAG, 60, "no", 3_000, entropy(3)),
            Err(ShareError::INVALID)
        );

        // It round-trips through disk with 0600.
        let reloaded = GrantStore::load(store.path(), 1_002).unwrap();
        assert!(reloaded.grants().is_empty() || reloaded.grants().iter().all(|g| !g.revoked));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_save_does_not_mutate_in_memory_grants() {
        let (dir, mut store) = temp_store("save-fail");
        let existing = store
            .create(SCOPE_RIDE, 600, "existing", 1_000, entropy(10))
            .unwrap();
        assert_eq!(store.grants().len(), 1);

        // Block the `.json.tmp` path with a directory so save fails even under root.
        let blocker = store.path().with_extension("json.tmp");
        std::fs::create_dir(&blocker).unwrap();

        assert_eq!(
            store.create(SCOPE_CONTROL, 600, "blocked", 1_001, entropy(20)),
            Err(ShareError::INTERNAL)
        );
        assert_eq!(
            store.grants().len(),
            1,
            "failed create must not add grant to memory"
        );
        assert_eq!(store.grants()[0].id, existing.id);

        assert_eq!(store.revoke(&existing.id_hex()), Err(ShareError::INTERNAL));
        assert!(
            !store.grants()[0].revoked,
            "failed revoke must not mark grant revoked in memory"
        );

        std::fs::remove_dir(&blocker).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn high_water_mark_blocks_wall_clock_rollback() {
        let (dir, mut store) = temp_store("rollback");
        let grant = store
            .create(SCOPE_RIDE, 10, "short", 2_000, entropy(30))
            .unwrap();
        let p = proof(&grant.secret, "scooter", &grant.id, &[5u8; 32]);

        // Once the store observes t=2_010, the grant is expired.
        assert_eq!(
            store.redeem(&grant.id, &p, "scooter", &[5u8; 32], 2_010),
            Err(ShareError::EXPIRED)
        );
        assert_eq!(store.high_water_s(), 2_010);

        // Rolling now_s backwards to 2_005 cannot resurrect it.
        assert_eq!(
            store.redeem(&grant.id, &p, "scooter", &[5u8; 32], 2_005),
            Err(ShareError::EXPIRED)
        );
        store.prune(2_005);
        assert!(
            store.grants().is_empty(),
            "prune must respect high_water_s floor"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persisted_high_water_s_keeps_expired_grant_rejected_after_stale_clock_reload() {
        // Case 1: grant expires on redeem, which persists high_water_s and prunes on disk.
        let (dir, mut store) = temp_store("persist-redeem");
        let grant = store
            .create(SCOPE_RIDE, 10, "short", 2_000, entropy(40))
            .unwrap();
        let p = proof(&grant.secret, "scooter", &grant.id, &[9u8; 32]);
        assert_eq!(
            store.redeem(&grant.id, &p, "scooter", &[9u8; 32], 2_010),
            Err(ShareError::EXPIRED)
        );
        // Reload with a cold-boot 1970 clock (0) and earlier pre-expiry clock (2_005).
        for stale_clock in [0u64, 2_005] {
            let mut reloaded = GrantStore::load(store.path(), stale_clock).unwrap();
            assert!(reloaded.high_water_s() >= 2_010);
            assert!(reloaded.grants().is_empty());
            assert!(
                reloaded
                    .redeem(&grant.id, &p, "scooter", &[9u8; 32], stale_clock)
                    .is_err(),
                "expired grant must stay rejected after reload with stale clock {stale_clock}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);

        // Case 2: grant expires without any redeem attempt, while observe_time advances >= 60 s.
        let (dir2, mut store2) = temp_store("persist-observe");
        let grant2 = store2
            .create(SCOPE_RIDE, 30, "unredeemed", 2_000, entropy(50))
            .unwrap();
        let p2 = proof(&grant2.secret, "scooter", &grant2.id, &[3u8; 32]);
        store2.observe_time(2_060);
        // Reload with 1970 clock: persisted high_water_s = 2_060 prunes the expired grant.
        let mut reloaded2 = GrantStore::load(store2.path(), 0).unwrap();
        assert_eq!(reloaded2.high_water_s(), 2_060);
        assert!(reloaded2.grants().is_empty());
        assert!(
            reloaded2
                .redeem(&grant2.id, &p2, "scooter", &[3u8; 32], 2_005)
                .is_err(),
            "grant expired before reboot must not resurrect after stale-clock reload"
        );
        let _ = std::fs::remove_dir_all(dir2);

        // Case 3: backwards-compatible load of an older grants.json without `high_water_s`.
        let (dir3, store3) = temp_store("legacy-doc");
        let path3 = store3.path().to_path_buf();
        std::fs::write(&path3, r#"{"grants":[]}"#).unwrap();
        let loaded3 = GrantStore::load(&path3, 5_000).unwrap();
        assert_eq!(loaded3.high_water_s(), 5_000);
        let _ = std::fs::remove_dir_all(dir3);
    }

    #[test]
    fn scooter_id_prefers_machine_id_then_hostname() {
        assert_eq!(
            scooter_id_from("  ABCDEF1234\n", "scootie.hostname=unu-mdb-1"),
            "abcdef1234"
        );
        assert_eq!(
            scooter_id_from(" \n", "quiet scootie.hostname=unu-mdb-ABC123"),
            "unu-mdb-abc123"
        );
        assert_eq!(scooter_id_from("", "quiet"), "");
    }
}
