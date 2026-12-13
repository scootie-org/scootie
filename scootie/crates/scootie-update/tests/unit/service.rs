use super::*;
use crate::device::{DeviceError, ReleaseIndex, UpdateState};
use crate::swupdate::SourceKind;
use scootie_bus::client::Client;

#[test]
fn channel_inference() {
    assert_eq!(
        infer_channel_from_version("nightly-20260101-abc"),
        Some(Channel::Nightly)
    );
    assert_eq!(
        infer_channel_from_version("testing-20260101"),
        Some(Channel::Testing)
    );
    assert_eq!(infer_channel_from_version("v1.2.3"), Some(Channel::Stable));
    assert_eq!(infer_channel_from_version("1.2.3"), Some(Channel::Stable));
    assert_eq!(infer_channel_from_version("weird"), None);
}

#[test]
fn source_checksum_suffixes() {
    let (s, c) = parse_update_source("/data/x.swu#sha256=abc");
    assert_eq!(s, "/data/x.swu");
    assert_eq!(c.as_deref(), Some("sha256:abc"));
    let (s, c) = parse_update_source("https://h/x.swu:sha256:def");
    assert_eq!(s, "https://h/x.swu");
    assert_eq!(c.as_deref(), Some("sha256:def"));
    let (s, c) = parse_update_source("https://h/x.swu");
    assert_eq!(s, "https://h/x.swu");
    assert_eq!(c, None);
}

#[test]
fn version_tags() {
    assert!(is_version_newer(
        "nightly-20260201-b",
        "nightly-20260101-a",
        Channel::Nightly
    ));
    assert!(!is_version_newer(
        "nightly-20260101-a",
        "nightly-20260101-a",
        Channel::Nightly
    ));
    assert!(is_version_newer("v1.10.0", "v1.9.0", Channel::Stable));
    assert!(!is_version_newer("v1.9.0", "v1.10.0", Channel::Stable));
    // A channel switch is always an update.
    assert!(is_version_newer(
        "v1.0.0",
        "nightly-20260101-a",
        Channel::Stable
    ));
    assert!(is_version_newer(
        "nightly-20260101-a",
        "v9.9.9",
        Channel::Nightly
    ));
}

#[test]
fn tag_validation() {
    assert!(validate_release_tag("nightly-20260101-a", Channel::Nightly).is_ok());
    assert!(validate_release_tag("v1.0.0", Channel::Nightly).is_err());
    assert!(validate_release_tag("v1.0.0", Channel::Stable).is_ok());
}

#[test]
/// Inhibitor member format: `<id>[:<type>]`, omitting the type suffix when it
/// is `block`. The DBC rootfs write is the block scootie-vehicle looks for.
fn inhibitor_member_shape() {
    assert_eq!(inhibit_member(Component::Mdb, "boot"), "install:mdb-boot");
    assert_eq!(inhibit_member(Component::Dbc, "boot"), "install:dbc-boot");
    assert_eq!(inhibit_member(Component::Dbc, "install"), "install:dbc");
    assert_eq!(
        inhibit_member(Component::Mdb, "install"),
        "install:mdb:delay"
    );
    assert_eq!(
        inhibit_member(Component::Dbc, "download"),
        "download-transfer:dbc:suspend-only"
    );
    assert_eq!(
        inhibit_member(Component::Dbc, "preparing"),
        "preparing:dbc:delay"
    );
    // A DBC rootfs install is a *block*: no type suffix, and pm/no consumer
    // may mistake it for one of the transient delays.
    assert!(!inhibit_member(Component::Dbc, "install").contains(":delay"));
}

/// A transport that must never be asked for anything: the guards under
/// test refuse before the hardware seam is touched.
struct Unreached;

impl UpdateTransport for Unreached {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        unreachable!()
    }
    fn local_file_size(&mut self, _p: &str) -> Result<Option<u64>, DeviceError> {
        unreachable!()
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!()
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!()
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn install(&mut self, _a: &str, _s: SourceKind) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        unreachable!()
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        unreachable!()
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!()
    }
}

/// A client whose peer has already gone away. `release_hold` tolerates it;
/// anything that needs an answer would fail.
fn dead_bus(name: &str) -> Client {
    let path = std::env::temp_dir().join(format!("scootie-svc-{}-{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind dead bus");
    let client = Client::connect(&path).expect("connect dead bus");
    drop(listener.accept().expect("accept dead bus"));
    client
}

fn open_window() -> crate::gate::Window {
    crate::gate::Window {
        marker: crate::commitgate::Marker::default(),
        next_tick_ms: 0,
        bootcount_held: false,
    }
}

/// Guard 1: while the commit gate evaluates a rootfs, no boot write may
/// even begin — the observation is not read.
#[test]
fn boot_update_defers_while_the_commit_gate_is_open() {
    let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
    svc.gate = Some(open_window());
    let mut bus = dead_bus("gate-open");
    let mut dev = Unreached;
    svc.maybe_boot_update(&mut bus, &mut dev)
        .expect("a gate window defers, it does not fail");
}

/// The gate can open between arming and the write. The attempt is put back
/// (released, cleared, re-queued) rather than written beside a gated rootfs
/// or failed.
#[test]
fn boot_write_defers_when_the_gate_opens_after_arming() {
    let dir = std::env::temp_dir().join(format!("scootie-svc-{}-boot-defer", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
    svc.cfg.boot_update = true;
    svc.phase = Phase::BootInstalling;
    svc.boot_asset = Some("ab".repeat(32));
    svc.gate = Some(open_window());
    svc.held
        .insert("boot".to_string(), inhibit_member(Component::Mdb, "boot"));
    svc.boot_store = crate::boot::Store::at(dir.join("boot-attempt-mdb.json"));
    svc.boot_store
        .save(&crate::boot::Attempt {
            boot_id: "boot-a".to_string(),
            asset: "ab".repeat(32),
            artifact: "release-1".to_string(),
            armed: true,
            written: false,
            discarded: false,
        })
        .expect("seed attempt");

    let mut bus = dead_bus("boot-defer");
    let mut dev = Unreached;
    svc.boot_write_step(&mut bus, &mut dev);

    assert!(matches!(svc.phase, Phase::Idle), "phase {:?}", svc.phase);
    assert!(svc.boot_pending, "the deferred update was not re-queued");
    assert!(!svc.held.contains_key("boot"), "the block stayed held");
    assert_eq!(
        svc.boot_store.load().expect("attempt store"),
        None,
        "the attempt was not cleared"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
