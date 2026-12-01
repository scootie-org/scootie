//! The card store — the in-memory view of the two credential lists stored in
//! the broker's settings capability.
//!
//! The two lists live in the settings keys `keycard.masters` and
//! `keycard.authorized`, held, change-notified and write-on-change persisted by
//! the broker. Reading a card is a settings read; adding/removing one is a
//! settings write through the broker.
//!
//! Encoding: a comma-separated list of canonical uppercase-hex UIDs; `""` is
//! the empty list; `keycard.masters` may hold the literal sentinel `NONE`
//! ("no physical master wanted").

use crate::uid::{normalize_uid, UidError, MASTER_DISABLED};

/// Settings keys that hold the credential lists.
pub const KEY_MASTERS: &str = "keycard.masters";
pub const KEY_AUTHORIZED: &str = "keycard.authorized";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// A UID that normalizes to nothing (`uid.go` `ErrEmptyUID`).
    Empty,
    /// Malformed UID (`uid.go` `ErrInvalidUID`).
    InvalidUid,
    /// A removal would leave no card able to unlock. Masters do not count: a
    /// master never grants access.
    LastCredential,
    /// A UID cannot be assigned a second role (`auth.go` `ErrAlreadyRegistered`).
    AlreadyRegistered,
}

impl From<UidError> for StoreError {
    fn from(e: UidError) -> StoreError {
        match e {
            UidError::Empty => StoreError::Empty,
            UidError::Invalid => StoreError::InvalidUid,
        }
    }
}

/// One role-held list plus its sibling, split so a UID is never in both roles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Store {
    /// Normalized master entries; may contain the `NONE` sentinel.
    masters: Vec<String>,
    /// Normalized authorized entries.
    authorized: Vec<String>,
}

fn parse(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| normalize_uid(s).ok())
        .collect()
}

impl Store {
    /// Rebuild the store from the two settings values (masters first, so a
    /// cross-role duplicate in a hand-edited value resolves to the master role).
    pub fn from_raw(masters: &str, authorized: &str) -> Store {
        let masters = parse(masters);
        let authorized = parse(authorized)
            .into_iter()
            .filter(|u| u != MASTER_DISABLED && !masters.contains(u))
            .collect();
        Store { masters, authorized }
    }

    pub fn masters_raw(&self) -> String {
        self.masters.join(",")
    }

    pub fn authorized_raw(&self) -> String {
        self.authorized.join(",")
    }

    pub fn authorized(&self) -> Vec<String> {
        self.authorized.clone()
    }

    pub fn count(&self) -> usize {
        self.authorized.len()
    }

    /// The master cards, sentinel excluded (`AuthManager.ListMasters`).
    pub fn list_masters(&self) -> Vec<String> {
        self.masters
            .iter()
            .filter(|m| *m != MASTER_DISABLED)
            .cloned()
            .collect()
    }

    /// The master card count, sentinel excluded (`GetMasterCount`).
    pub fn master_count(&self) -> usize {
        self.masters
            .iter()
            .filter(|m| *m != MASTER_DISABLED)
            .count()
    }

    /// Anything at all on file, sentinel included: the first-boot trigger.
    pub fn has_master_on_file(&self) -> bool {
        !self.masters.is_empty()
    }

    pub fn is_master(&self, uid: &str) -> bool {
        match normalize_uid(uid) {
            Ok(u) if u != MASTER_DISABLED => self.masters.contains(&u),
            _ => false,
        }
    }

    pub fn can_unlock(&self, uid: &str) -> bool {
        match normalize_uid(uid) {
            Ok(u) if u != MASTER_DISABLED => self.authorized.contains(&u),
            _ => false,
        }
    }

    pub fn is_known(&self, uid: &str) -> bool {
        self.is_master(uid) || self.can_unlock(uid)
    }

    /// Append a card. Returns `Ok(false)` when the UID already holds a role
    /// (one UID, one role); `NONE` is rejected as invalid.
    pub fn add_authorized(&mut self, uid: &str) -> Result<bool, StoreError> {
        let uid = normalize_uid(uid)?;
        if uid == MASTER_DISABLED {
            return Err(StoreError::InvalidUid);
        }
        if self.masters.contains(&uid) || self.authorized.contains(&uid) {
            return Ok(false);
        }
        self.authorized.push(uid);
        Ok(true)
    }

    /// Append every not-yet-known UID from a learn session (`AddAuthorized` per
    /// tap). Existing cards are preserved — this never replaces the list — and
    /// duplicates already queued in this batch are skipped. Returns how many
    /// cards were added.
    pub fn append_authorized(&mut self, uids: &[String]) -> Result<usize, StoreError> {
        let mut added = 0;
        for uid in uids {
            let uid = normalize_uid(uid)?;
            if uid == MASTER_DISABLED
                || self.masters.contains(&uid)
                || self.authorized.contains(&uid)
            {
                continue;
            }
            self.authorized.push(uid);
            added += 1;
        }
        Ok(added)
    }

    /// Drop a card, keeping at least one able to unlock unless `force`
    /// (`RemoveAuthorized`). An absent card reads as not found even when it is
    /// the final card.
    pub fn remove_authorized_with_force(
        &mut self,
        uid: &str,
        force: bool,
    ) -> Result<bool, StoreError> {
        let uid = normalize_uid(uid)?;
        let Some(idx) = self.authorized.iter().position(|a| *a == uid) else {
            return Ok(false);
        };
        if self.authorized.len() == 1 && !force {
            return Err(StoreError::LastCredential);
        }
        self.authorized.remove(idx);
        Ok(true)
    }

    /// Replace the master list with one entry (or `NONE`) and leave the
    /// authorized list untouched (`SetMaster`). An authorized UID cannot become
    /// a master until it has been removed from the authorized list.
    pub fn set_master(&mut self, uid: &str) -> Result<(), StoreError> {
        let uid = normalize_uid(uid)?;
        if uid != MASTER_DISABLED && self.authorized.contains(&uid) {
            return Err(StoreError::AlreadyRegistered);
        }
        self.masters = vec![uid];
        Ok(())
    }

    /// Append a master (`AddMaster`). `NONE` cannot be appended; a UID known in
    /// either role is not an error, it is simply not added.
    pub fn add_master(&mut self, uid: &str) -> Result<bool, StoreError> {
        let uid = normalize_uid(uid)?;
        if uid == MASTER_DISABLED {
            return Err(StoreError::InvalidUid);
        }
        if self.masters.contains(&uid) || self.authorized.contains(&uid) {
            return Ok(false);
        }
        self.masters.push(uid);
        Ok(true)
    }

    /// Drop a master. Removing the last one is allowed: a vehicle with no master
    /// is recoverable, unlike one with no card that can unlock (`RemoveMaster`).
    pub fn remove_master(&mut self, uid: &str) -> bool {
        let Ok(uid) = normalize_uid(uid) else {
            return false;
        };
        let Some(idx) = self.masters.iter().position(|m| *m == uid) else {
            return false;
        };
        self.masters.remove(idx);
        true
    }

    /// Empty the master list, sentinel included (`ClearMasters`); the next
    /// start re-arms bootstrap.
    pub fn clear_masters(&mut self) {
        self.masters.clear();
    }

    /// Empty both lists (`Reset`).
    pub fn reset_all(&mut self) {
        self.masters.clear();
        self.authorized.clear();
    }
}

#[cfg(test)]
#[path = "../tests/unit/store.rs"]
mod tests;
