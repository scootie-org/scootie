use super::*;

fn store() -> Store {
    Store::from_raw("04AABBCCDD", "04CCDDEEFF,04EEFF0011")
}

#[test]
fn raw_round_trip() {
    let s = store();
    assert_eq!(s.masters_raw(), "04AABBCCDD");
    assert_eq!(s.authorized_raw(), "04CCDDEEFF,04EEFF0011");
    assert_eq!(s.count(), 2);
    assert!(s.is_master("04aabbccdd"));
    assert!(s.can_unlock("04CCDDEEFF"));
    assert_eq!(s.list_masters(), vec!["04AABBCCDD".to_string()]);
    assert_eq!(s.master_count(), 1);
}

#[test]
fn empty_uid_maps_to_empty_error() {
    let mut s = store();
    assert_eq!(s.add_authorized(""), Err(StoreError::Empty));
    assert_eq!(s.add_authorized(" : - "), Err(StoreError::Empty));
    assert_eq!(s.add_master(""), Err(StoreError::Empty));
    assert_eq!(s.add_master(" : "), Err(StoreError::Empty));
    assert_eq!(s.set_master(""), Err(StoreError::Empty));
    assert_eq!(
        s.remove_authorized_with_force("", false),
        Err(StoreError::Empty)
    );
    assert_eq!(
        s.append_authorized(&[String::new()]),
        Err(StoreError::Empty)
    );
    // A malformed UID stays InvalidUid, distinct from Empty.
    assert_eq!(s.add_authorized("ABC"), Err(StoreError::InvalidUid));
    assert_eq!(s.set_master("GGGG"), Err(StoreError::InvalidUid));
    assert_eq!(
        s.add_master("00".repeat(11).as_str()),
        Err(StoreError::InvalidUid)
    );
}

#[test]
fn one_uid_one_role() {
    let mut s = Store::from_raw("04AABBCCDD", "");
    // Adding a UID that is already a master is refused.
    assert_eq!(s.add_authorized("04AABBCCDD"), Ok(false));
    // `NONE` is the master sentinel, never an authorized card.
    assert_eq!(s.add_authorized("NONE"), Err(StoreError::InvalidUid));
    // A UID already authorized is refused too.
    assert_eq!(s.add_authorized("0401"), Ok(true));
    assert_eq!(s.add_authorized("0401"), Ok(false));
    // and a store loaded from a cross-role value keeps the master role.
    let s = Store::from_raw("04AABBCCDD", "04AABBCCDD");
    assert!(!s.can_unlock("04AABBCCDD"));
    assert!(s.is_master("04AABBCCDD"));
    assert!(s.is_known("04AABBCCDD"));
}

#[test]
fn set_master_preserves_authorized() {
    let mut s = store();
    s.set_master("04AA").unwrap();
    assert_eq!(s.masters_raw(), "04AA");
    assert_eq!(s.authorized_raw(), "04CCDDEEFF,04EEFF0011");
    assert_eq!(s.count(), 2);
    assert!(!s.can_unlock("04AA"));
}

#[test]
fn set_master_rejects_an_authorized_uid() {
    let mut s = store();
    s.set_master("04AA").unwrap();
    assert_eq!(
        s.set_master("04CCDDEEFF"),
        Err(StoreError::AlreadyRegistered)
    );
    // Rejection leaves both lists as they were.
    assert_eq!(s.masters_raw(), "04AA");
    assert_eq!(s.authorized_raw(), "04CCDDEEFF,04EEFF0011");
}

#[test]
fn set_master_accepts_none_and_excludes_it_from_list_and_count() {
    let mut s = store();
    s.set_master("none").unwrap();
    assert_eq!(s.masters_raw(), "NONE");
    // Anything at all on file, sentinel included, disarms bootstrap.
    assert!(s.has_master_on_file());
    assert_eq!(s.list_masters(), Vec::<String>::new());
    assert_eq!(s.master_count(), 0);
    // Authorized cards are untouched by a `NONE` master.
    assert_eq!(s.authorized_raw(), "04CCDDEEFF,04EEFF0011");
}

#[test]
fn add_master_appends_and_rejects_known_or_none() {
    let mut s = Store::from_raw("", "0401");
    assert_eq!(s.add_master("04AA"), Ok(true));
    assert_eq!(s.masters_raw(), "04AA");
    // Known in either role is not an error, just not added.
    assert_eq!(s.add_master("04aa"), Ok(false));
    assert_eq!(s.add_master("0401"), Ok(false));
    assert_eq!(s.add_master("NONE"), Err(StoreError::InvalidUid));
    assert_eq!(s.add_master("04BB"), Ok(true));
    assert_eq!(
        s.list_masters(),
        vec!["04AA".to_string(), "04BB".to_string()]
    );
    assert_eq!(s.master_count(), 2);
    assert_eq!(s.authorized_raw(), "0401");
}

#[test]
fn remove_master_allows_last_and_sentinel() {
    let mut s = Store::from_raw("NONE,04AA", "0401");
    assert_eq!(s.list_masters(), vec!["04AA".to_string()]);
    assert!(s.remove_master("04aa"));
    assert!(!s.remove_master("04AA"));
    assert!(!s.remove_master("GGGG")); // malformed reads as absent
    assert!(s.remove_master("none"));
    assert_eq!(s.masters_raw(), "");
    assert!(!s.has_master_on_file());
    assert_eq!(s.authorized_raw(), "0401");
}

#[test]
fn clear_masters_drops_sentinel_and_keeps_authorized() {
    let mut s = Store::from_raw("NONE,04AA", "0401,0402");
    s.clear_masters();
    assert_eq!(s.masters_raw(), "");
    assert!(!s.has_master_on_file());
    assert_eq!(s.authorized_raw(), "0401,0402");
    assert_eq!(s.count(), 2);
}

#[test]
fn reset_all_clears_both_lists() {
    let mut s = Store::from_raw("NONE,04AA", "0401,0402");
    s.reset_all();
    assert_eq!(s.masters_raw(), "");
    assert_eq!(s.authorized_raw(), "");
    assert_eq!(s.master_count(), 0);
    assert_eq!(s.count(), 0);
}

#[test]
fn append_authorized_preserves_and_skips_duplicates() {
    let mut s = Store::from_raw("04AA", "0401");
    let added = s
        .append_authorized(&[
            "0402".to_string(),
            "0401".to_string(),
            "04aa".to_string(),
            "0402".to_string(),
            "NONE".to_string(),
        ])
        .unwrap();
    assert_eq!(added, 1);
    assert_eq!(s.authorized_raw(), "0401,0402");
    assert_eq!(s.append_authorized(&[]).unwrap(), 0);
    assert_eq!(
        s.append_authorized(&["0403".to_string(), "0404".to_string()])
            .unwrap(),
        2
    );
    assert_eq!(s.authorized_raw(), "0401,0402,0403,0404");
    // Masters are untouched by a learn-mode append.
    assert_eq!(s.masters_raw(), "04AA");
}

#[test]
fn remove_authorized_absent_last_and_force() {
    let mut s = Store::from_raw("NONE", "0401");
    // Absent reads as not found even when it is the final card.
    assert_eq!(s.remove_authorized_with_force("0402", false), Ok(false));
    assert_eq!(
        s.remove_authorized_with_force("0401", false),
        Err(StoreError::LastCredential)
    );
    assert_eq!(s.authorized_raw(), "0401");
    assert_eq!(s.remove_authorized_with_force("0401", true), Ok(true));
    assert_eq!(s.authorized_raw(), "");
    assert_eq!(s.count(), 0);
    // An empty list is not "last credential".
    assert_eq!(s.remove_authorized_with_force("0401", false), Ok(false));
}

#[test]
fn remove_authorized_removes_one_of_several_without_force() {
    let mut s = store();
    assert_eq!(
        s.remove_authorized_with_force("04ccddeeff", false),
        Ok(true)
    );
    assert_eq!(s.authorized_raw(), "04EEFF0011");
}
