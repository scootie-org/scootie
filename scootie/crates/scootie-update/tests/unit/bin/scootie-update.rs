use super::*;

/// The binary's composition seam: the network half is the real HTTP
/// transport, so these four methods must delegate rather than report the
/// old "HIL-owned" refusal. No live network: loopback with nothing
/// listening, which is a `Network` failure by construction.
#[test]
fn target_transport_delegates_the_http_half() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed = probe.local_addr().expect("addr");
    drop(probe);
    let base = format!("http://{closed}");
    let mut dev = target_transport(Component::Mdb, &base);

    assert!(matches!(dev.release_index(), Err(DeviceError::Network(_))));
    assert!(matches!(
        dev.download_open(&format!("{base}/a.swu"), "/tmp/l2-none.swu", 0),
        Err(DeviceError::Network(_))
    ));
    assert!(matches!(
        dev.download_step(&format!("{base}/a.swu"), 1),
        Err(DeviceError::Network(_))
    ));
    assert!(matches!(
        dev.verify_sha256("/definitely/missing/l2-artifact.swu", "sha256:00"),
        Err(DeviceError::Missing(_))
    ));
}

/// The gate boundary: every probe is answered, in the gate's priority order.
/// An unreachable bus fails its probes with a detail — never a seam error,
/// never a pass, because the gate's decision needs the answer.
#[test]
fn target_probe_gate_reports_every_probe_honestly() {
    let mut dev = target_transport(Component::Mdb, "http://127.0.0.1:1");
    dev.socket = "/nonexistent/scootie-bus.sock".to_string();
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.commit_gate_floor_ms = 0;
    let probes = dev.probe_gate(&cfg).expect("probe set");
    let names: Vec<&str> = probes.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, gate::PROBE_ORDER.to_vec());
    let by_name = |name: &str| probes.iter().find(|p| p.name == name).unwrap();
    assert!(by_name(PROBE_UPTIME).ok, "{:?}", by_name(PROBE_UPTIME));
    for name in [
        PROBE_SUPERVISOR,
        PROBE_BUS,
        PROBE_SERVICES,
        PROBE_VEHICLE,
        PROBE_POWER_MANAGER,
        PROBE_OTA_STATUS,
    ] {
        let probe = by_name(name);
        assert!(!probe.ok && !probe.detail.is_empty(), "{probe:?}");
    }

    // The floor is a probe like any other: an unreachable floor fails the
    // first (highest-priority) probe.
    cfg.commit_gate_floor_ms = u64::MAX / 2;
    let probes = dev.probe_gate(&cfg).expect("probe set");
    let first = gate::first_failing_probe(&probes).expect("a failure");
    assert_eq!(first.0, PROBE_UPTIME);

    // An unreadable uptime is a failed probe with its reason, not a seam
    // error.
    assert!(read_uptime_ms("/definitely/missing/uptime").is_err());
    assert!(read_uptime_ms("/proc/uptime").unwrap() > 0);
}

/// The bus half of the probe set against a real broker: every probe answers
/// from the state a healthy board publishes, and the DBC skips the MDB-only
/// power/vehicle probes.
#[test]
fn target_probe_gate_reads_a_live_bus() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let bin = scootie_harness::broker_proc::broker_binary(None).expect("scootie-broker not built");
    let dir = scootie_harness::unique_run_dir(&scootie_harness::default_base_dir());
    let mut broker =
        scootie_harness::broker_proc::BrokerProc::start(&bin, &dir, "").expect("start broker");
    let mut client = broker
        .connect(std::time::Duration::from_secs(10))
        .expect("connect broker");
    let socket = broker.socket().to_string_lossy().into_owned();

    let mut dev = target_transport(Component::Mdb, "http://127.0.0.1:1");
    dev.socket = socket.clone();
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.commit_gate_floor_ms = 0;
    let probes = dev.probe_gate(&cfg).expect("probe set");
    let by_name = |name: &str| probes.iter().find(|p| p.name == name).unwrap().clone();
    // A bare broker has a bus but no services.
    assert!(by_name(PROBE_BUS).ok);
    assert!(!by_name(PROBE_SERVICES).ok);
    assert!(!by_name(PROBE_OTA_STATUS).ok);

    let text = |v: &str| Val::Text(v.to_string());
    client
        .state_push(
            StateKey::VersionMdb,
            &[("version_id".into(), text("nightly-20260101-aaa"))],
        )
        .unwrap();
    client
        .state_push(
            StateKey::Settings,
            &[("updates.mdb.channel".into(), text("nightly"))],
        )
        .unwrap();
    client
        .state_push(StateKey::Vehicle, &[("state".into(), text("stand-by"))])
        .unwrap();
    // A Bool here proves the typed value is read, not just Text.
    client
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Bool(false))],
        )
        .unwrap();
    client
        .state_push(
            StateKey::Ota,
            &[
                ("status:mdb".into(), text("pending-reboot")),
                ("error:mdb".into(), text("")),
            ],
        )
        .unwrap();

    let probes = dev.probe_gate(&cfg).expect("probe set");
    let by_name = |name: &str| probes.iter().find(|p| p.name == name).unwrap().clone();
    assert!(by_name(PROBE_SERVICES).ok, "{:?}", by_name(PROBE_SERVICES));
    assert_eq!(by_name(PROBE_VEHICLE).detail, "vehicle state \"stand-by\"");
    // `state=false` is not `running`, so the pm probe fails with the value.
    assert!(!by_name(PROBE_POWER_MANAGER).ok);
    assert!(by_name(PROBE_POWER_MANAGER).detail.contains("false"));
    assert!(by_name(PROBE_OTA_STATUS).ok);

    // An error recorded against the component fails the probe, naming it.
    client
        .state_push(
            StateKey::Ota,
            &[("error:mdb".into(), text("install-failed"))],
        )
        .unwrap();
    let probes = dev.probe_gate(&cfg).expect("probe set");
    let ota = probes.iter().find(|p| p.name == PROBE_OTA_STATUS).unwrap();
    assert!(!ota.ok && ota.detail.contains("install-failed"), "{ota:?}");

    // An Int-valued power state is read as its text.
    client
        .state_push(StateKey::PowerManager, &[("state".into(), Val::Int(1))])
        .unwrap();
    let probes = dev.probe_gate(&cfg).expect("probe set");
    let pm = probes
        .iter()
        .find(|p| p.name == PROBE_POWER_MANAGER)
        .unwrap();
    assert!(!pm.ok && pm.detail.contains('1'), "{pm:?}");

    // Healthy awake PM states (`running`, `suspending-pending`, `suspending-imminent`
    // while waiting on our commit-gate suspend inhibitor) pass; actual low-power
    // states fail.
    for ok_state in ["running", "suspending-pending", "suspending-imminent"] {
        client
            .state_push(StateKey::PowerManager, &[("state".into(), text(ok_state))])
            .unwrap();
        let probes = dev.probe_gate(&cfg).expect("probe set");
        let pm = probes
            .iter()
            .find(|p| p.name == PROBE_POWER_MANAGER)
            .unwrap();
        assert!(pm.ok, "expected {ok_state} to pass PM probe: {pm:?}");
    }
    for bad_state in ["suspending", "hibernating-imminent", "reboot"] {
        client
            .state_push(StateKey::PowerManager, &[("state".into(), text(bad_state))])
            .unwrap();
        let probes = dev.probe_gate(&cfg).expect("probe set");
        let pm = probes
            .iter()
            .find(|p| p.name == PROBE_POWER_MANAGER)
            .unwrap();
        assert!(!pm.ok, "expected {bad_state} to fail PM probe: {pm:?}");
    }

    // Restore the healthy ota status for the DBC leg.
    client
        .state_push(StateKey::Ota, &[("error:mdb".into(), text(""))])
        .unwrap();

    // The DBC skips the MDB-only probes and reads its own version key.
    let mut dbc = target_transport(Component::Dbc, "http://127.0.0.1:1");
    dbc.socket = socket;
    client
        .state_push(
            StateKey::VersionDbc,
            &[("version_id".into(), text("nightly-20260101-bbb"))],
        )
        .unwrap();
    let probes = dbc
        .probe_gate(&ServiceConfig::new(Component::Dbc))
        .expect("probe set");
    let names: Vec<&str> = probes.iter().map(|p| p.name.as_str()).collect();
    assert!(!names.contains(&PROBE_POWER_MANAGER));
    assert!(!names.contains(&PROBE_VEHICLE));
    assert!(
        probes.iter().find(|p| p.name == PROBE_SERVICES).unwrap().ok,
        "{probes:?}"
    );
}

/// The install-record boundary: the transport projects the durable install record through
/// the SWUpdate seam, so on a host with no `/data/ota/install-state-mdb.json`
/// it reports the empty (settled) state — never a fabricated artifact — and
/// reads the boot id it can actually see. Nothing shells out to an installer.
#[test]
fn target_transport_projects_an_absent_install_record_honestly() {
    let mut dev = target_transport(Component::Mdb, "http://127.0.0.1:1");
    let observation = dev
        .observe_install()
        .expect("a missing record is the empty state");
    assert_eq!(observation.phase, crate::device::UpdatePhase::NoUpdate);
    assert!(observation.pending_artifact.is_empty());
    assert!(observation.committed_artifact.is_empty());
    assert!(matches!(dev.read_boot_id(), Ok(id) if !id.is_empty()));
    // The state projection needs the running slot's os-release; on a host that
    // carries one it must agree with the observation's phase, and a host
    // without one is an honest error, never a defaulted version.
    match dev.update_state() {
        Ok(state) => assert_eq!(
            state.observation.phase,
            crate::device::UpdatePhase::NoUpdate
        ),
        Err(DeviceError::Missing(m)) => assert!(m.contains("os-release"), "{m}"),
        Err(other) => panic!("unexpected state error: {other:?}"),
    }
}

/// A scratch file standing in for the block device: the region helpers are
/// the binary's only block-device code, and offset/read-back behaviour is
/// exactly what a real region must satisfy.
fn scratch_region(name: &str, size: usize) -> PathBuf {
    let path = std::env::temp_dir().join(format!("scootie-boot-bin-{}-{name}", std::process::id()));
    std::fs::write(&path, vec![0u8; size]).expect("create region");
    path
}

#[test]
fn boot_region_capacity_refuses_non_block_devices() {
    let file = std::fs::File::open("/dev/null").expect("open null");
    assert!(matches!(
        region_capacity(&file, "/dev/null"),
        Err(DeviceError::BootWrite(message)) if message.contains("not a block device")
    ));
    // Exercising the real ioctl on an unsupported descriptor must fail,
    // rather than falling back to st_size=0 or an unchecked capacity.
    assert_eq!(
        block_capacity(&file).unwrap_err().raw_os_error(),
        Some(libc::ENOTTY)
    );
    assert!(region_matches("/dev/null", 1024, &[1]).is_err());
    assert!(region_write("/dev/null", 1024, &[1]).is_err());
}

#[test]
fn boot_region_round_trip_and_refusals() {
    let path = scratch_region("region", 16 * 1024);
    let device = path.to_string_lossy().into_owned();
    let data = vec![0x5a; 4096];
    assert!(!region_matches(&device, 1024, &data).expect("empty region"));
    region_write(&device, 1024, &data).expect("write");
    assert!(region_matches(&device, 1024, &data).expect("written region"));
    // The bytes must land at byte 1024, not at the start.
    let raw = std::fs::read(&path).expect("read region");
    assert_eq!(&raw[1024..1024 + data.len()], &data[..]);
    assert_eq!(raw[0], 0);
    // An extent past the end is refused before writing.
    let too_big = vec![1u8; 16 * 1024];
    assert!(region_write(&device, 1024, &too_big).is_err());
    let _ = std::fs::remove_file(path);
}

#[test]
fn absent_boot_assets_are_not_a_fabricated_identity() {
    let mut dev = target_transport(Component::Mdb, "http://127.0.0.1:1");
    let dir = std::env::temp_dir().join(format!("scootie-boot-bin-{}-assets", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("assets dir");
    dev.boot_assets = dir.clone();
    assert_eq!(dev.boot_asset_identity().expect("absent"), None);
    // The region paths report the absent bundle, never "up to date".
    assert!(matches!(
        dev.boot_up_to_date(),
        Err(DeviceError::Missing(m)) if m.contains("boot assets")
    ));
    assert!(matches!(
        dev.boot_write(),
        Err(DeviceError::Missing(m)) if m.contains("boot assets")
    ));
    // A bundle whose image exists but whose manifest does not is corrupt,
    // not absent: the identity read reports it.
    std::fs::write(dir.join(boot::UBOOT_ASSET), b"not an image").expect("asset");
    assert!(matches!(
        dev.boot_asset_identity(),
        Err(DeviceError::Missing(_))
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// The mounts document decides the device, and a device that is not an
/// eMMC user area or boot partition is refused.
#[test]
fn boot_target_resolves_from_mounts() {
    let mounts = "\
/dev/mmcblk3p4 /data ext4 rw 0 0
/dev/mmcblk3p2 / ext4 ro 0 0
";
    let (kind, device) = boot_target_in(mounts).expect("user area");
    assert_eq!(kind, boot::TargetKind::UserArea);
    assert_eq!(device, "/dev/mmcblk3");
    // Without `/data`, the root mount names the device.
    let (_, device) = boot_target_in("/dev/mmcblk4p1 / ext4 ro 0 0\n").expect("root");
    assert_eq!(device, "/dev/mmcblk4");
    // A boot partition mounted at `/data` is classified as one.
    let (kind, _) = boot_target_in("/dev/mmcblk3boot0 /data vfat rw 0 0\n").unwrap();
    assert_eq!(kind, boot::TargetKind::BootPartition);

    assert!(boot_target_in("/dev/sda1 / ext4 ro 0 0\n").is_err());
    assert!(boot_target_in("").is_err());
}

/// The user area cannot be validated without a partition layout: the
/// sysfs failure is reported, never an unchecked offset.
#[test]
fn boot_offset_refuses_a_user_area_without_a_layout() {
    let asset = boot::VerifiedAsset {
        data: Vec::new(),
        identity: String::new(),
        extent: 0x2c00,
    };
    let err = boot_offset(boot::TargetKind::UserArea, "/dev/mmcblk999", &asset)
        .expect_err("no partition layout");
    assert!(format!("{err}").contains("partition layout"), "{err}");
}

fn small_asset(data: Vec<u8>) -> boot::VerifiedAsset {
    boot::VerifiedAsset {
        identity: boot::sha256_hex(&data),
        extent: data.len() as u64,
        data,
    }
}

/// Compare and write against a scratch region, with the sysfs switch
/// scripted so the unlock → write → re-lock order is observable.
#[test]
fn boot_write_orders_unlock_write_and_relock() {
    let path = scratch_region("order", 16 * 1024);
    let device = path.to_string_lossy().into_owned();
    let asset = small_asset(vec![0x5a; 512]);
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut set_ro = {
        let calls = std::rc::Rc::clone(&calls);
        move |_p: &str, ro: bool| {
            calls.borrow_mut().push(ro);
            Ok(())
        }
    };

    assert!(!boot_up_to_date_at(boot::TargetKind::BootPartition, &device, &asset).unwrap());
    boot_write_at(
        boot::TargetKind::BootPartition,
        &device,
        &asset,
        Some("/sys/block/mmcblk3boot0/force_ro"),
        &mut set_ro,
    )
    .expect("write");
    assert_eq!(*calls.borrow(), vec![false, true], "unlock/re-lock order");
    assert!(boot_up_to_date_at(boot::TargetKind::BootPartition, &device, &asset).unwrap());

    // Already current: neither the region nor the switch is touched.
    calls.borrow_mut().clear();
    boot_write_at(
        boot::TargetKind::BootPartition,
        &device,
        &asset,
        Some("/sys/block/mmcblk3boot0/force_ro"),
        &mut set_ro,
    )
    .expect("no-op");
    assert!(
        calls.borrow().is_empty(),
        "an up-to-date region was unlocked"
    );

    // A missing region is an honest error, never "up to date".
    // Without a switch (user area) the region is written directly.
    let other = scratch_region("no-switch", 16 * 1024);
    let other_device = other.to_string_lossy().into_owned();
    boot_write_at(
        boot::TargetKind::BootPartition,
        &other_device,
        &asset,
        None,
        &mut set_ro,
    )
    .expect("write without a switch");
    assert!(boot_up_to_date_at(boot::TargetKind::BootPartition, &other_device, &asset).unwrap());
    let _ = std::fs::remove_file(other);

    assert!(boot_up_to_date_at(
        boot::TargetKind::BootPartition,
        "/nonexistent/region",
        &asset
    )
    .is_err());
    let _ = std::fs::remove_file(path);
}

/// A failed unlock still re-locks, and a failed re-lock is named instead of
/// masking the write's outcome.
#[test]
fn boot_write_reports_unlock_and_relock_failures() {
    let path = scratch_region("relock", 16 * 1024);
    let device = path.to_string_lossy().into_owned();
    let asset = small_asset(vec![0x33; 512]);

    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut unlock_fails = {
        let calls = std::rc::Rc::clone(&calls);
        move |_p: &str, ro: bool| -> std::io::Result<()> {
            calls.borrow_mut().push(ro);
            if ro {
                Ok(())
            } else {
                Err(std::io::Error::other("unlock refused"))
            }
        }
    };
    let err = boot_write_at(
        boot::TargetKind::BootPartition,
        &device,
        &asset,
        Some("/ro"),
        &mut unlock_fails,
    )
    .expect_err("unlock failed");
    assert!(format!("{err}").contains("unlock"), "{err}");
    assert_eq!(
        *calls.borrow(),
        vec![false, true],
        "a failed unlock was left unlocked"
    );
    assert!(!boot_up_to_date_at(boot::TargetKind::BootPartition, &device, &asset).unwrap());

    let mut both_fail = |_p: &str, _ro: bool| Err(std::io::Error::other("switch stuck"));
    let err = boot_write_at(
        boot::TargetKind::BootPartition,
        &device,
        &asset,
        Some("/ro"),
        &mut both_fail,
    )
    .expect_err("switch stuck");
    let text = format!("{err}");
    assert!(
        text.contains("unlock") && text.contains("re-lock"),
        "{text}"
    );

    // A successful write whose re-lock fails reports both facts.
    let mut relock_fails = |_p: &str, ro: bool| -> std::io::Result<()> {
        if ro {
            Err(std::io::Error::other("relock refused"))
        } else {
            Ok(())
        }
    };
    let err = boot_write_at(
        boot::TargetKind::BootPartition,
        &device,
        &asset,
        Some("/ro"),
        &mut relock_fails,
    )
    .expect_err("re-lock failed");
    assert!(format!("{err}").contains("re-lock"), "{err}");
    assert!(boot_up_to_date_at(boot::TargetKind::BootPartition, &device, &asset).unwrap());

    // A failed write and a failed re-lock are both named.
    let small = scratch_region("read-only-region", 16 * 1024);
    let small_device = small.to_string_lossy().into_owned();
    let mut perms = std::fs::metadata(&small).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o444);
    std::fs::set_permissions(&small, perms).expect("chmod");
    let too_big = small_asset(vec![0x77; 4096]);
    let mut relock_only_fails = |_p: &str, ro: bool| {
        if ro {
            Err(std::io::Error::other("switch stuck"))
        } else {
            Ok(())
        }
    };
    let err = boot_write_at(
        boot::TargetKind::BootPartition,
        &small_device,
        &too_big,
        Some("/ro"),
        &mut relock_only_fails,
    )
    .expect_err("write and re-lock failed");
    let text = format!("{err}");
    assert!(text.contains("re-lock") && text.contains("open"), "{text}");
    let _ = std::fs::remove_file(small);
    let _ = std::fs::remove_file(path);
}

/// The sysfs switch is a plain text flag; a missing switch is an honest
/// error, never a silent no-op.
#[test]
fn set_force_ro_writes_the_flag() {
    let path = scratch_region("force-ro", 0);
    let as_text = path.to_string_lossy().into_owned();
    set_force_ro(&as_text, false).expect("unlock");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "0\n");
    set_force_ro(&as_text, true).expect("re-lock");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
    let _ = std::fs::remove_file(path);
    assert!(set_force_ro("/nonexistent/force_ro", true).is_err());
}

/// A structurally valid i.MX image, so the wrapper's asset load succeeds
/// and the target resolution is what is under test.
fn minimal_imx() -> Vec<u8> {
    const SELF: u32 = 0x177f_f400;
    let put =
        |data: &mut [u8], off: usize, v: u32| data[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let mut data = vec![0u8; 0x2c00];
    data[..4].copy_from_slice(&[0xd1, 0, 32, 0x40]);
    put(&mut data, 4, SELF + 0xc00);
    put(&mut data, 12, SELF + 44);
    put(&mut data, 16, SELF + 32);
    put(&mut data, 20, SELF);
    put(&mut data, 32, SELF - 1024);
    put(&mut data, 36, 0x3000);
    data[44..60].copy_from_slice(&[
        0xd2, 0, 16, 0x40, 0xcc, 0, 12, 4, 0x02, 0x0e, 0, 0, 0, 0, 0, 1,
    ]);
    for (i, byte) in data.iter_mut().enumerate().skip(0xc00) {
        *byte = (i % 251 + 1) as u8;
    }
    data
}

/// The real wrapper resolves the boot target from this host's mounts: a
/// filesystem that is not an eMMC region is refused, never guessed at.
#[test]
fn boot_up_to_date_refuses_a_non_emmc_target() {
    let mut dev = target_transport(Component::Mdb, "http://127.0.0.1:1");
    let dir = std::env::temp_dir().join(format!(
        "scootie-boot-bin-{}-valid-assets",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("assets dir");
    let image = minimal_imx();
    std::fs::write(dir.join(boot::UBOOT_ASSET), &image).expect("asset");
    let manifest = format!("{}  {}\n", boot::sha256_hex(&image), boot::UBOOT_ASSET);
    std::fs::write(dir.join(boot::MANIFEST_FILE), manifest).expect("manifest");
    dev.boot_assets = dir.clone();
    let err = dev.boot_up_to_date().expect_err("host root is not eMMC");
    assert!(format!("{err}").contains("boot region"), "{err}");
    let err = dev.boot_write().expect_err("host root is not eMMC");
    assert!(format!("{err}").contains("boot region"), "{err}");
    let _ = std::fs::remove_dir_all(dir);

    // A resolved target writes and compares; a resolution failure is
    // propagated unchanged.
    let region = scratch_region("resolved-target", 16 * 1024);
    let target = region.to_string_lossy().into_owned();
    let asset = small_asset(vec![0x42; 512]);
    let mut set_ro = |_p: &str, _ro: bool| Ok(());
    let resolved = || Ok((boot::TargetKind::BootPartition, target.clone()));
    boot_write_for(&asset, resolved(), &mut set_ro).expect("write");
    assert!(boot_up_to_date_for(&asset, resolved()).expect("compare"));
    let failed = || Err(DeviceError::BootWrite("no target".to_string()));
    assert!(boot_up_to_date_for(&asset, failed()).is_err());
    assert!(boot_write_for(&asset, failed(), &mut set_ro).is_err());
    let _ = std::fs::remove_file(region);
}

/// Classification decides the write bound before the device is opened: an
/// unknown path is refused and a boot partition needs no partition gap.
#[test]
fn boot_offset_refuses_an_unknown_region() {
    let asset = boot::VerifiedAsset {
        data: Vec::new(),
        identity: String::new(),
        extent: 0x2c00,
    };
    assert!(boot_offset(boot::TargetKind::Unknown, "/dev/sda", &asset).is_err());
    assert_eq!(
        boot_offset(boot::TargetKind::BootPartition, "/dev/mmcblk3boot0", &asset)
            .expect("boot partition offset"),
        boot::UBOOT_OFFSET
    );
}

// --------------------------------------------------- install_with / boot env

struct MemBootEnv {
    vars: std::collections::BTreeMap<String, String>,
    writes: Vec<(String, String)>,
    fail_writes: bool,
}

impl MemBootEnv {
    fn new(part: &str) -> Self {
        let mut vars = std::collections::BTreeMap::new();
        vars.insert(boot::BOOT_PART_ENV.to_string(), part.to_string());
        vars.insert(boot::BOOT_PART_HEX_ENV.to_string(), part.to_string());
        vars.insert(boot::UPGRADE_AVAILABLE_ENV.to_string(), "0".to_string());
        vars.insert(boot::BOOTCOUNT_ENV.to_string(), "0".to_string());
        MemBootEnv {
            vars,
            writes: Vec::new(),
            fail_writes: false,
        }
    }
}

impl boot::BootEnv for MemBootEnv {
    fn get(&mut self, name: &str) -> Result<String, boot::BootError> {
        self.vars
            .get(name)
            .cloned()
            .ok_or_else(|| boot::BootError::BootEnv(format!("missing {name}")))
    }
    fn set(&mut self, name: &str, value: &str) -> Result<(), boot::BootError> {
        if self.fail_writes {
            return Err(boot::BootError::BootEnv(
                "simulated fw_setenv failure".to_string(),
            ));
        }
        self.writes.push((name.to_string(), value.to_string()));
        self.vars.insert(name.to_string(), value.to_string());
        Ok(())
    }
}

struct OkSwupdate;
impl crate::swupdate::Executor for OkSwupdate {
    fn exec(
        &mut self,
        _argv: &[String],
        _env: &[(String, String)],
    ) -> Result<crate::swupdate::ExecOutput, crate::swupdate::SwupdateError> {
        Ok(crate::swupdate::ExecOutput {
            exit: 0,
            stdout: "100%\n".to_string(),
            stderr: String::new(),
        })
    }
}

#[test]
fn install_with_first_ota_and_flip_failure_aborts_cleanly() {
    let dir = std::env::temp_dir().join(format!("scootie-install-with-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = installstate::Store::at(dir.join("install-state-mdb.json"));

    // If `fw_setenv` fails during flip_if_success, install-state must be
    // aborted cleanly (NoUpdate), never stranded in NeedsCommit.
    let mut failing_env = MemBootEnv::new("2");
    failing_env.fail_writes = true;
    let mut exec = OkSwupdate;
    let err = install_with(
        &store,
        &mut exec,
        &mut failing_env,
        Component::Mdb,
        "/data/ota/mdb/scootie-mdb-v2.0.0.swu",
        SourceKind::Cdn,
        "v1.0.0",
    )
    .expect_err("flip failure must fail install");
    assert!(matches!(err, DeviceError::InstallFailed(_)), "{err:?}");
    let rec = store.load().unwrap().expect("record");
    assert!(
        !rec.armed && rec.pending_artifact.is_empty(),
        "must abort: {rec:?}"
    );
    assert_eq!(
        installstate::observation(Some(&rec)).phase,
        UpdatePhase::NoUpdate
    );

    // Successful first OTA records committed_version="v1.0.0",
    // flips both mender_boot_part + mender_boot_part_hex, resets bootcount=0,
    // and arms upgrade_available=1.
    let mut env = MemBootEnv::new("2");
    install_with(
        &store,
        &mut exec,
        &mut env,
        Component::Mdb,
        "/data/ota/mdb/scootie-mdb-v2.0.0.swu",
        SourceKind::Cdn,
        "v1.0.0",
    )
    .expect("install succeeds");
    assert_eq!(
        env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("3")
    );
    assert_eq!(
        env.vars.get(boot::BOOT_PART_HEX_ENV).map(String::as_str),
        Some("3")
    );
    assert_eq!(
        env.vars.get(boot::BOOTCOUNT_ENV).map(String::as_str),
        Some("0")
    );
    assert_eq!(
        env.vars
            .get(boot::UPGRADE_AVAILABLE_ENV)
            .map(String::as_str),
        Some("1")
    );
    let rec = store.load().unwrap().expect("record");
    assert!(!rec.armed);
    assert_eq!(rec.committed_version, "v1.0.0");
    assert_eq!(rec.pending_version, "v2.0.0");
    assert_eq!(rec.pending_artifact, "scootie-mdb-v2.0.0.swu");

    // commit_with pins the booted slot, clears upgrade_available=0 and
    // bootcount=0 in U-Boot, and promotes pending -> committed in install-state.
    commit_with(&mut env, &store, "v2.0.0", Some("root=/dev/mmcblk1p3 ro")).expect("commit");
    assert_eq!(
        env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("3")
    );
    assert_eq!(
        env.vars.get(boot::BOOT_PART_HEX_ENV).map(String::as_str),
        Some("3")
    );
    assert_eq!(
        env.vars
            .get(boot::UPGRADE_AVAILABLE_ENV)
            .map(String::as_str),
        Some("0")
    );
    assert_eq!(
        env.vars.get(boot::BOOTCOUNT_ENV).map(String::as_str),
        Some("0")
    );
    let rec = store.load().unwrap().expect("committed");
    assert_eq!(rec.committed_version, "v2.0.0");
    assert!(rec.pending_artifact.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rollback_initiate_preserves_pending_and_finalize_never_flips_back() {
    let dir = std::env::temp_dir().join(format!("scootie-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = installstate::Store::at(dir.join("install-state-mdb.json"));
    store
        .arm("scootie-mdb-v2.0.0.swu", "v2.0.0", "v1.0.0")
        .unwrap();
    store.complete().unwrap();

    // Currently booted on the bad trial slot (p3, running v2.0.0).
    let mut env = MemBootEnv::new("3");
    env.vars
        .insert(boot::UPGRADE_AVAILABLE_ENV.to_string(), "1".to_string());
    initiate_rollback(
        &mut env,
        &store,
        Some("root=/dev/mmcblk1p3 ro"),
        Some("v2.0.0"),
    )
    .expect("initiate rollback");
    // U-Boot points back to slot A (2), upgrade_available=0, bootcount=0.
    assert_eq!(
        env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        env.vars.get(boot::BOOT_PART_HEX_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        env.vars
            .get(boot::UPGRADE_AVAILABLE_ENV)
            .map(String::as_str),
        Some("0")
    );
    assert_eq!(
        env.vars.get(boot::BOOTCOUNT_ENV).map(String::as_str),
        Some("0")
    );
    // Pending artifact MUST remain intact before reboot so post-reboot
    // reconcile_pending_update reaches finalize_reverted_gate / finalize_stuck_gate.
    let rec = store.load().unwrap().expect("pending preserved");
    assert_eq!(rec.pending_artifact, "scootie-mdb-v2.0.0.swu");

    // After reboot back onto the good committed slot (p2, running v1.0.0):
    // finalize_rollback_with locks U-Boot to p2 (NEVER flipping back to p3!)
    // and clears pending_artifact.
    finalize_rollback_with(
        &mut env,
        &store,
        Some("root=/dev/mmcblk1p2 ro"),
        Some("v1.0.0"),
    )
    .expect("finalize rollback");
    assert_eq!(
        env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        env.vars.get(boot::BOOT_PART_HEX_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        env.vars
            .get(boot::UPGRADE_AVAILABLE_ENV)
            .map(String::as_str),
        Some("0")
    );
    let rec = store.load().unwrap().expect("settled");
    assert!(rec.pending_artifact.is_empty());
    assert_eq!(rec.committed_version, "v1.0.0");

    // Holding while STILL booted on a rejected/quarantined trial slot (p3,
    // running v2.0.0) MUST point U-Boot back to the good committed slot (p2),
    // never permanently committing the rejected slot p3!
    store
        .arm("scootie-mdb-v2.0.0.swu", "v2.0.0", "v1.0.0")
        .unwrap();
    store.complete().unwrap();
    let mut trial_env = MemBootEnv::new("3");
    trial_env
        .vars
        .insert(boot::UPGRADE_AVAILABLE_ENV.to_string(), "1".to_string());
    finalize_rollback_with(
        &mut trial_env,
        &store,
        Some("root=/dev/mmcblk1p3 ro"),
        Some("v2.0.0"),
    )
    .expect("finalize rollback while holding on rejected trial slot");
    assert_eq!(
        trial_env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        trial_env
            .vars
            .get(boot::BOOT_PART_HEX_ENV)
            .map(String::as_str),
        Some("2")
    );
    assert_eq!(
        trial_env
            .vars
            .get(boot::UPGRADE_AVAILABLE_ENV)
            .map(String::as_str),
        Some("0")
    );
    let rec = store.load().unwrap().expect("aborted");
    assert!(rec.pending_artifact.is_empty());

    // Even if initiate_rollback is called when ALREADY booted on the committed
    // slot (e.g. after U-Boot auto-reverted), it must NOT flip to slot 3.
    store
        .arm("scootie-mdb-v2.0.0.swu", "v2.0.0", "v1.0.0")
        .unwrap();
    store.complete().unwrap();
    initiate_rollback(
        &mut env,
        &store,
        Some("root=/dev/mmcblk1p2 ro"),
        Some("v1.0.0"),
    )
    .expect("initiate rollback when already on committed slot");
    assert_eq!(
        env.vars.get(boot::BOOT_PART_ENV).map(String::as_str),
        Some("2")
    );
    assert_eq!(
        env.vars.get(boot::BOOT_PART_HEX_ENV).map(String::as_str),
        Some("2")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_args_parse_commit_gate_and_reject_invalid_flags() {
    let argv = |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

    let parsed = parse_args(&argv(&[
        "scootie-update",
        "--socket",
        "/run/scootie/bus.sock",
        "--boot-update",
        "--commit-gate=true",
    ]))
    .expect("valid flags");
    assert_eq!(parsed.socket, "/run/scootie/bus.sock");
    assert!(parsed.boot_update);
    assert_eq!(parsed.commit_gate, Some(true));

    let parsed_bare = parse_args(&argv(&["scootie-update", "--commit-gate"])).expect("bare flag");
    assert_eq!(parsed_bare.commit_gate, Some(true));

    let parsed_false =
        parse_args(&argv(&["scootie-update", "--commit-gate=false"])).expect("false flag");
    assert_eq!(parsed_false.commit_gate, Some(false));

    assert!(
        parse_args(&argv(&["scootie-update", "--commit-gate=maybe"])).is_err(),
        "invalid --commit-gate value must be rejected"
    );
    assert!(
        parse_args(&argv(&[
            "scootie-update",
            "--unknown-flag",
            "/tmp/not-a-socket"
        ]))
        .is_err(),
        "unknown flag must be rejected rather than letting its argument clobber socket"
    );
    assert!(
        parse_args(&argv(&["scootie-update", "--socket"])).is_err(),
        "missing flag value must be rejected"
    );
}

#[test]
fn truncate_utf8_bytes_respects_multibyte_char_boundaries_at_900() {
    // Place a 3-byte UTF-8 character ('€' = E2 82 AC) straddling byte 900
    // (bytes 899, 900, 901).
    let mut detail = "a".repeat(899);
    detail.push('€');
    detail.push_str("tail");
    assert!(detail.len() > 900);
    assert!(!detail.is_char_boundary(900));

    truncate_utf8_bytes(&mut detail, 900);
    assert_eq!(detail.len(), 899);
    assert_eq!(detail, "a".repeat(899));

    // Also verify a 4-byte UTF-8 character ('🔥') straddling byte 900.
    let mut emoji = "b".repeat(898);
    emoji.push('🔥');
    emoji.push_str("after");
    assert!(!emoji.is_char_boundary(900));

    truncate_utf8_bytes(&mut emoji, 900);
    assert_eq!(emoji.len(), 898);
    assert_eq!(emoji, "b".repeat(898));
}
