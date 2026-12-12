use super::*;

#[test]
fn running_rootfs_wins_over_stale_bus() {
    let mut installed = Installed::from_bus(Some("nightly-20260101-aaa"), Some("mdb"));
    installed.prefer_running(Some("nightly-20260105-bbb"));
    assert_eq!(installed.version, "nightly-20260105-bbb");
    assert_eq!(installed.variant, "mdb");
}

#[test]
fn bus_is_used_when_the_running_version_is_absent() {
    let mut installed = Installed::from_bus(Some("1.2.3"), Some("dbc"));
    installed.prefer_running(Some("   "));
    assert_eq!(installed.version, "1.2.3");
    installed.prefer_running(None);
    assert_eq!(installed.version, "1.2.3");

    let mut empty = Installed::from_bus(None, None);
    empty.prefer_running(None);
    assert_eq!(empty, Installed::default());
}

#[test]
fn channel_inference_matches_the_release_naming() {
    assert_eq!(channel_of("nightly-20260101-a"), "nightly");
    assert_eq!(channel_of("testing-20260101"), "testing");
    assert_eq!(channel_of("v1.2.3"), "stable");
    assert_eq!(channel_of("1.2.3"), "stable");
    assert_eq!(channel_of("weird"), "");
}

#[test]
fn asset_names_carry_their_release_tag() {
    assert_eq!(
        version_from_asset_name("/data/ota/mdb/scootie-mdb-nightly-20260101-a.swu"),
        "nightly-20260101-a"
    );
    assert_eq!(
        version_from_asset_name("scootie-dbc-nightly-20260101-a.full.swu"),
        "nightly-20260101-a"
    );
    assert_eq!(
        version_from_asset_name("/data/ota/mdb/scootie-mdb-v1.2.3.swu.part"),
        "v1.2.3"
    );
    assert_eq!(
        version_from_asset_name("/data/ota/mdb/scootie-mdb-1.2.3.swu"),
        "1.2.3"
    );
    assert_eq!(
        version_from_asset_name("/data/ota/mdb/scootie-mdb-1.2.3-rc1.swu"),
        "1.2.3-rc1"
    );
    assert_eq!(
        version_from_asset_name(
            "/data/ota/dbc/scootie-dbc-custom-nightly-20261022T123456-feat.swu"
        ),
        "custom-nightly-20261022T123456-feat"
    );
    assert_eq!(
        version_from_asset_name("scootie-unu-mdb-1.2.3.swu"),
        "1.2.3"
    );
    assert_eq!(version_from_asset_name("/data/ota/mdb/garbage"), "garbage");
}

#[test]
fn versions_compare_within_a_channel() {
    assert_eq!(cmp_version("v1.2.10", "v1.2.9"), 1);
    assert_eq!(cmp_version("v1.2.3", "v1.2.3"), 0);
    assert_eq!(cmp_version("nightly-20260102-a", "nightly-20260101-b"), 1);
}
