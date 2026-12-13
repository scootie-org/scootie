use super::*;

/// A representative i.MX boot image: a complete IVT-v2 with a DCD and a
/// rounded BootData extent.
fn representative_imx(csf: bool) -> Vec<u8> {
    let mut data = vec![0u8; 0x2c00];
    data[..4].copy_from_slice(&[0xd1, 0, 32, 0x40]);
    let put = |data: &mut [u8], off: usize, v: u32| {
        data[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    const SELF: u32 = 0x177f_f400;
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
    if csf {
        put(&mut data, 24, SELF + 0x2c00);
        put(&mut data, 36, 0x5000);
    }
    data
}

fn asset_dir(imx: &[u8]) -> Scratch {
    let dir = Scratch::new("asset");
    fs::write(dir.path().join(UBOOT_ASSET), imx).expect("write asset");
    let manifest = format!("{}  {}\n", sha256_hex(imx), UBOOT_ASSET);
    fs::write(dir.path().join(MANIFEST_FILE), manifest).expect("write manifest");
    dir
}

/// A private directory under the system temp dir, removed on drop.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scootie-boot-{}-{}-{name}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("scratch dir");
        Scratch { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn ivt_accepts_the_supported_layouts() {
    // `ivt_extent` returns `BootData.size - (self - start)`: 0x3000 minus the
    // omitted 1 KiB prefix for the plain layout, 0x5000 for the CSF layout.
    // The file is 0x2c00 either way.
    for (csf, extent) in [(false, 0x2c00), (true, 0x4c00)] {
        assert_eq!(ivt_extent(&representative_imx(csf)).expect("valid"), extent);
    }
    // Non-padded file with the legitimate rounding gap before a reserved CSF.
    assert!(ivt_extent(&representative_imx(true)[..0x2b21]).is_ok());
}

#[test]
fn ivt_rejects_a_broken_layout() {
    type Corruptor = (&'static str, fn(&mut Vec<u8>));
    let cases: &[Corruptor] = &[
        ("empty", |d| d.clear()),
        ("signature only", |d| d.truncate(32)),
        ("truncated", |d| d.truncate(0x1c00)),
        ("truncated entry", |d| d.truncate(0xc10)),
        ("length 31", |d| d[2] = 31),
        ("length 33", |d| d[2] = 33),
        ("version", |d| d[3] = 0x42),
        ("tag", |d| d[0] = 0),
        ("self", |d| d[20..24].fill(0)),
        ("boot before self", |d| {
            d[16..20].copy_from_slice(&1u32.to_le_bytes())
        }),
        ("boot outside", |d| {
            d[16..20].copy_from_slice(&u32::MAX.to_le_bytes())
        }),
        ("entry header", |d| {
            let self_addr = u32::from_le_bytes([d[20], d[21], d[22], d[23]]);
            d[4..8].copy_from_slice(&self_addr.to_le_bytes())
        }),
        ("entry outside", |d| {
            d[4..8].copy_from_slice(&u32::MAX.to_le_bytes())
        }),
        ("dcd length", |d| d[45] = 0xff),
        ("dcd outside", |d| {
            d[12..16].copy_from_slice(&u32::MAX.to_le_bytes())
        }),
        ("start", |d| d[32..36].fill(0)),
        ("size overflow", |d| {
            d[36..40].copy_from_slice(&u32::MAX.to_le_bytes())
        }),
        ("size short", |d| {
            d[36..40].copy_from_slice(&1024u32.to_le_bytes())
        }),
        ("plugin", |d| d[40] = 1),
        ("blank payload", |d| d[0xc00..].fill(0)),
        ("erased payload", |d| d[0xc00..].fill(0xff)),
        ("CSF outside", |d| {
            d[24..28].copy_from_slice(&u32::MAX.to_le_bytes())
        }),
        ("CSF misaligned", |d| {
            d[24..28].copy_from_slice(&0x1780_2001u32.to_le_bytes())
        }),
    ];
    for (name, mutate) in cases {
        let mut data = representative_imx(name.starts_with("CSF"));
        mutate(&mut data);
        assert!(
            ivt_extent(&data).is_err(),
            "{name}: accepted a broken i.MX image"
        );
    }
}

#[test]
fn asset_verifies_manifest_then_structure() {
    let dir = asset_dir(&representative_imx(false));
    let asset = load_asset(dir.path()).expect("verified asset");
    assert_eq!(asset.extent, 0x2c00);
    assert_eq!(asset.identity, sha256_hex(&asset.data));

    // A payload that no longer matches the manifest is refused before the
    // structure is even considered.
    let mut data = representative_imx(false);
    data[0xc00] ^= 0xff;
    fs::write(dir.path().join(UBOOT_ASSET), &data).expect("rewrite");
    let err = load_asset(dir.path()).expect_err("checksum mismatch");
    assert!(err.to_string().contains("checksum"), "{err}");
}

#[test]
fn manifest_requires_the_exact_entry() {
    let hash = "a".repeat(64);
    assert!(manifest_hash(format!("{hash}  {UBOOT_ASSET}\n").as_bytes()).is_ok());
    assert!(manifest_hash(format!("{hash} *{UBOOT_ASSET}\r\n").as_bytes()).is_ok());
    assert!(manifest_hash(format!("{hash}  other.imx\n").as_bytes()).is_err());
    assert!(
        manifest_hash(format!("{hash}  {UBOOT_ASSET}\n{hash}  {UBOOT_ASSET}\n").as_bytes())
            .is_err()
    );
    assert!(manifest_hash(b"not a manifest\n").is_err());
    assert!(manifest_hash(format!("{}  {UBOOT_ASSET}\n", "z".repeat(64)).as_bytes()).is_err());
    assert!(manifest_hash(b"").is_err());
}

#[test]
fn missing_assets_are_an_error() {
    let dir = Scratch::new("missing");
    assert!(load_asset(dir.path()).is_err());
}

#[test]
fn target_classification_refuses_everything_else() {
    assert_eq!(
        TargetKind::classify("/dev/mmcblk3boot0"),
        TargetKind::BootPartition
    );
    assert_eq!(TargetKind::classify("/dev/mmcblk3"), TargetKind::UserArea);
    for path in [
        "/dev/mmcblk3p1",
        "/dev/mmcblk3boot1",
        "/dev/mmcblk3boot",
        "/dev/mmcblkboot0",
        "/dev/sda",
        "/tmp/target",
        "/dev/../dev/mmcblk3boot0",
        "",
    ] {
        assert_eq!(TargetKind::classify(path), TargetKind::Unknown, "{path}");
    }
    assert_eq!(
        force_ro_path("/dev/mmcblk3boot0").as_deref(),
        Some("/sys/block/mmcblk3boot0/force_ro")
    );
    assert_eq!(force_ro_path("/dev/mmcblk3"), None);
}

#[test]
fn user_area_write_must_stay_ahead_of_the_first_partition() {
    let extent = 0x2000;
    assert_eq!(
        write_offset(extent, TargetKind::UserArea, Some(8192 * 512)).expect("fits"),
        UBOOT_OFFSET
    );
    let err = write_offset(
        extent,
        TargetKind::UserArea,
        Some(UBOOT_OFFSET + extent - 1),
    )
    .expect_err("reaches into the partition");
    assert!(err.to_string().contains("first partition"), "{err}");
    assert!(write_offset(extent, TargetKind::UserArea, None).is_err());
    assert!(write_offset(extent, TargetKind::Unknown, Some(1 << 20)).is_err());
    // A boot partition has its own size, checked separately.
    assert_eq!(
        write_offset(extent, TargetKind::BootPartition, None).expect("offset"),
        UBOOT_OFFSET
    );
    assert!(check_region_size(UBOOT_OFFSET, extent, UBOOT_OFFSET + extent).is_ok());
    assert!(check_region_size(UBOOT_OFFSET, extent, UBOOT_OFFSET + extent - 1).is_err());
}

#[test]
fn mounts_resolve_the_whole_device() {
    let mounts = "\
sysfs /sys sysfs rw 0 0
proc /proc proc rw 0 0
/dev/mmcblk3p1 /uboot vfat ro 0 0
/dev/mmcblk3p4 /data ext4 rw 0 0
tmpfs /tmp tmpfs rw 0 0
";
    assert_eq!(device_from_mounts(mounts, "/data").unwrap(), "/dev/mmcblk3");
    assert_eq!(
        device_from_mounts("/dev/mmcblk3p1 / ext4 rw 0 0\n", "/").unwrap(),
        "/dev/mmcblk3"
    );
    assert!(device_from_mounts(mounts, "/boot").is_err());
}

#[test]
fn first_partition_start_reads_sysfs() {
    let root = Scratch::new("sysfs");
    let base = root.path().join("mmcblk3");
    fs::create_dir_all(base.join("mmcblk3p2")).expect("p2");
    fs::create_dir_all(base.join("mmcblk3p1")).expect("p1");
    fs::write(base.join("mmcblk3p2").join("start"), "4096\n").expect("start p2");
    fs::write(base.join("mmcblk3p1").join("start"), "8192\n").expect("start p1");
    fs::write(base.join("mmcblk3p3").join("start"), "1\n").ok();
    assert_eq!(
        first_partition_start_in(root.path(), "/dev/mmcblk3").unwrap(),
        4096 * 512
    );
    fs::remove_dir_all(base.join("mmcblk3p1")).expect("rm p1");
    fs::remove_dir_all(base.join("mmcblk3p2")).expect("rm p2");
    assert!(first_partition_start_in(root.path(), "/dev/mmcblk3").is_err());
}

#[test]
fn attempt_store_round_trips_and_refuses_incomplete() {
    let dir = Scratch::new("missing");
    let store = Store::at(dir.path().join("boot-attempt-mdb.json"));
    assert_eq!(store.load().unwrap(), None);
    let attempt = Attempt {
        boot_id: "boot-a".into(),
        asset: "abc".into(),
        artifact: "release-1".into(),
        armed: true,
        written: false,
        discarded: false,
    };
    store.save(&attempt).expect("save");
    assert_eq!(store.load().unwrap(), Some(attempt.clone()));
    assert!(Store::at(dir.path().join("empty.json"))
        .save(&Attempt::default())
        .is_err());
    fs::write(dir.path().join("boot-attempt-mdb.json"), b"{ not json").expect("corrupt");
    assert!(store.load().is_err());
    store.clear().expect("clear");
    assert_eq!(store.load().unwrap(), None);
    store.clear().expect("clear is idempotent");
}

/// Every manifest refusal the trust boundary has, at its exact boundary:
/// size, encoding, entry shape and checksum text.
#[test]
fn manifest_refusals_are_exact() {
    let hash = "a".repeat(64);
    let mut huge = vec![b'a'; MAX_MANIFEST_BYTES as usize + 1];
    huge.extend_from_slice(b"\n");
    assert!(manifest_hash(&huge).is_err(), "oversized manifest accepted");
    // Exactly at the limit is not too large.
    let mut at_limit = format!("{hash}  {UBOOT_ASSET}\n").into_bytes();
    at_limit.resize(MAX_MANIFEST_BYTES as usize, b'\n');
    assert!(manifest_hash(&at_limit).is_ok());
    // Invalid UTF-8 and a malformed entry shape.
    assert!(manifest_hash(&[0xff, 0xfe]).is_err());
    assert!(manifest_hash(format!("{hash} {UBOOT_ASSET}\n").as_bytes()).is_err());
    assert!(manifest_hash(format!("{hash}  x\n").as_bytes()).is_err());
    assert!(manifest_hash(format!("{}  {UBOOT_ASSET}\n", "g".repeat(64)).as_bytes()).is_err());
}

#[test]
fn write_offset_refuses_overflow() {
    let err = write_offset(u64::MAX, TargetKind::BootPartition, None)
        .expect_err("an extent that overflows the offset");
    assert!(err.to_string().contains("overflows"), "{err}");
}

#[test]
fn mounts_ignore_malformed_lines_and_keep_plain_devices() {
    assert_eq!(
        device_from_mounts("bogus\n/dev/sda1 / ext4 rw 0 0\n", "/").unwrap(),
        "/dev/sda1"
    );
    assert!(device_from_mounts("", "/").is_err());
}

#[test]
fn first_partition_start_ignores_non_partitions_and_refuses_bad_sysfs() {
    // The default sysfs root is the real one: an absent device is an error,
    // never a fabricated partition layout.
    assert!(first_partition_start("/dev/mmcblk999").is_err());
    assert!(first_partition_start_in(Path::new("/sys/class/block"), "mmcblk999").is_err());

    let root = Scratch::new("sysfs-bad");
    let base = root.path().join("mmcblk7");
    fs::create_dir_all(base.join("mmcblk7p1")).expect("p1");
    fs::create_dir_all(base.join("mmcblk7p1x")).expect("non-partition suffix");
    fs::create_dir_all(base.join("other")).expect("unrelated entry");
    fs::write(base.join("mmcblk7p1x").join("start"), "8\n").expect("start");
    fs::write(base.join("mmcblk7p1").join("start"), "not a number\n").expect("bad start");
    let err = first_partition_start_in(root.path(), "/dev/mmcblk7")
        .expect_err("an unparsable start sector");
    assert!(err.to_string().contains("invalid start sector"), "{err}");
    fs::write(
        base.join("mmcblk7p1").join("start"),
        "18446744073709551615\n",
    )
    .expect("overflowing start");
    let err = first_partition_start_in(root.path(), "/dev/mmcblk7")
        .expect_err("an overflowing start sector");
    assert!(err.to_string().contains("overflows"), "{err}");
    assert!(first_partition_start_in(root.path(), "mmcblk7").is_err());

    // Unrelated and non-numeric entries are skipped, not fatal.
    let scan = Scratch::new("sysfs-scan");
    let base = scan.path().join("mmcblk8");
    fs::create_dir_all(base.join("mmcblk8p1")).expect("p1");
    fs::create_dir_all(base.join("mmcblk8pX")).expect("non-numeric part");
    fs::create_dir_all(base.join("other")).expect("unrelated entry");
    fs::write(base.join("mmcblk8p1").join("start"), "8\n").expect("start");
    assert_eq!(
        first_partition_start_in(scan.path(), "/dev/mmcblk8").unwrap(),
        8 * 512
    );
}

#[test]
fn ivt_accepts_a_complete_csf_header() {
    // A CSF that is present in the file (the packaged unsigned image only
    // reserves it), so the header is validated rather than skipped.
    let mut data = representative_imx(true);
    data.resize(0x3000, 0);
    data[0x2c00..0x2c04].copy_from_slice(&[0xd4, 0, 4, 0x40]);
    assert_eq!(ivt_extent(&data).expect("valid CSF"), 0x4c00);
    // Version 0x41 is the other accepted CSF version.
    data[0x2c03] = 0x41;
    assert!(ivt_extent(&data).is_ok());

    let cases: &[(u8, u16, u8)] = &[
        (0xd3, 4, 0x40),      // wrong tag
        (0xd4, 4, 0x42),      // wrong version
        (0xd4, 3, 0x40),      // too short to hold its header
        (0xd4, 0x2001, 0x40), // longer than the reservation
        (0xd4, 0x800, 0x40),  // beyond the bytes in the file
    ];
    for (tag, len, version) in cases {
        let mut broken = data.clone();
        broken[0x2c00] = *tag;
        broken[0x2c01..0x2c03].copy_from_slice(&len.to_be_bytes());
        broken[0x2c03] = *version;
        assert!(
            ivt_extent(&broken).is_err(),
            "{tag:#x}/{len}/{version:#x} accepted"
        );
    }
}

#[test]
fn ivt_rejects_extent_and_csf_boundaries() {
    // More bytes in the file than the declared extent.
    let mut long = representative_imx(false);
    long.push(0x11);
    assert!(ivt_extent(&long).is_err());

    // A CSF reservation above the allowed bound.
    let mut oversized = representative_imx(true);
    oversized[36..40].copy_from_slice(&0x14000u32.to_le_bytes());
    assert!(ivt_extent(&oversized).is_err());

    // A CSF that is not in the file and whose declared position does not
    // match mkimage's rounding of the payload.
    let mut truncated = representative_imx(true);
    let self_addr = 0x177f_f400u32;
    truncated[24..28].copy_from_slice(&(self_addr + 0x3c00).to_le_bytes());
    truncated[36..40].copy_from_slice(&0x6000u32.to_le_bytes());
    assert!(ivt_extent(&truncated).is_err());

    // A truncated file ending before a complete 4-byte CSF header.
    let mut short = representative_imx(true);
    short.extend_from_slice(&[0, 0]);
    assert!(ivt_extent(&short).is_err());

    // A DCD-less image still validates (the pointer is optional).
    let mut no_dcd = representative_imx(false);
    no_dcd[12..16].fill(0);
    assert_eq!(ivt_extent(&no_dcd).expect("no DCD"), 0x2c00);
}

#[test]
fn read_bounded_refuses_non_files_and_oversized_streams() {
    let dir = Scratch::new("bounded");
    // A directory is not a regular file.
    assert!(read_bounded(dir.path(), 1024).is_err());
    // A file larger than the limit.
    fs::write(dir.path().join("big"), vec![0u8; 64]).expect("big");
    assert!(read_bounded(&dir.path().join("big"), 63).is_err());
    assert!(read_bounded(&dir.path().join("big"), 64).is_ok());
    // A file whose stat size is 0 but whose content exceeds the limit: the
    // post-read bound, not just `stat`, is what contains it.
    assert!(read_bounded(Path::new("/proc/self/maps"), 4).is_err());
}

#[test]
fn store_reports_io_faults_and_incomplete_records() {
    let dir = Scratch::new("store-faults");
    // A path that is a directory makes the read itself fail (not NotFound).
    let as_dir = Store::at(dir.path().join("as-dir"));
    fs::create_dir(dir.path().join("as-dir")).expect("dir");
    let err = as_dir.load().expect_err("a directory is not a record");
    assert!(err.to_string().contains("read"), "{err}");
    // A record without a boot ID is incomplete, never the empty state.
    let incomplete = Store::at(dir.path().join("incomplete.json"));
    fs::write(dir.path().join("incomplete.json"), br#"{"boot_id":"  "}"#).expect("write");
    let err = incomplete.load().expect_err("incomplete record");
    assert!(err.to_string().contains("incomplete"), "{err}");
    // Removing a non-empty directory fails rather than reporting success.
    let clear_dir = Store::at(dir.path().join("clear-dir"));
    fs::create_dir(dir.path().join("clear-dir")).expect("dir");
    fs::write(dir.path().join("clear-dir").join("child"), b"x").expect("child");
    assert!(clear_dir.clear().is_err());
}

// ----------------------------------------------------------------- boot env

/// The U-Boot environment of the A/B contract, in memory.
struct FakeEnv {
    part: String,
    writes: Vec<(String, String)>,
}

impl FakeEnv {
    fn with_part(part: &str) -> FakeEnv {
        FakeEnv {
            part: part.to_string(),
            writes: Vec::new(),
        }
    }
}

impl BootEnv for FakeEnv {
    fn get(&mut self, name: &str) -> Result<String, BootError> {
        match name {
            BOOT_PART_ENV => Ok(self.part.clone()),
            other => Err(BootError::BootEnv(format!("unexpected variable {other}"))),
        }
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), BootError> {
        self.writes.push((name.to_string(), value.to_string()));
        if name == BOOT_PART_ENV {
            self.part = value.to_string();
        }
        Ok(())
    }
}

#[test]
fn collections_name_the_two_slots_and_their_environment_value() {
    assert_eq!(Collection::Copy1.wire(), "copy1");
    assert_eq!(Collection::Copy2.wire(), "copy2");
    assert_eq!(Collection::Copy1.part(), 2);
    assert_eq!(Collection::Copy2.part(), 3);
    assert_eq!(Collection::Copy1.other(), Collection::Copy2);
    assert_eq!(Collection::Copy2.other(), Collection::Copy1);
    assert_eq!(Collection::from_part(2), Some(Collection::Copy1));
    assert_eq!(Collection::from_part(3), Some(Collection::Copy2));
    assert_eq!(Collection::from_part(1), None);
    assert_eq!(Collection::from_part(4), None);
}

#[test]
fn the_active_collection_is_read_from_the_boot_environment() {
    let mut env = FakeEnv::with_part("2");
    assert_eq!(active_collection(&mut env).unwrap(), Collection::Copy1);
    let mut env = FakeEnv::with_part("3");
    assert_eq!(active_collection(&mut env).unwrap(), Collection::Copy2);
    // Anything but the two A/B slots is refused, never guessed at.
    for bad in ["", "1", "4", "copy1", " 2x"] {
        let mut env = FakeEnv::with_part(bad);
        assert!(
            active_collection(&mut env).is_err(),
            "mender_boot_part={bad:?} was accepted"
        );
    }
    // An unreadable environment is an error, never a default slot.
    let mut env = FakeEnv::with_part("2");
    env.part = " 2 ".to_string();
    assert_eq!(active_collection(&mut env).unwrap(), Collection::Copy1);
}

#[test]
fn activating_a_collection_writes_all_uboot_ab_and_recovery_vars() {
    let mut env = FakeEnv::with_part("2");
    activate(&mut env, Collection::Copy2).unwrap();
    assert_eq!(
        env.writes,
        vec![
            (BOOT_PART_HEX_ENV.to_string(), "3".to_string()),
            (BOOT_PART_ENV.to_string(), "3".to_string()),
            (BOOTCOUNT_ENV.to_string(), "0".to_string()),
            (UPGRADE_AVAILABLE_ENV.to_string(), "1".to_string()),
        ]
    );
    assert_eq!(active_collection(&mut env).unwrap(), Collection::Copy2);
}

#[test]
fn commit_and_revert_to_write_exact_uboot_vars() {
    let mut env = FakeEnv::with_part("3");
    commit(&mut env).unwrap();
    assert_eq!(
        env.writes,
        vec![
            (UPGRADE_AVAILABLE_ENV.to_string(), "0".to_string()),
            (BOOTCOUNT_ENV.to_string(), "0".to_string()),
        ]
    );

    env.writes.clear();
    revert_to(&mut env, Collection::Copy1).unwrap();
    assert_eq!(
        env.writes,
        vec![
            (BOOT_PART_HEX_ENV.to_string(), "2".to_string()),
            (BOOT_PART_ENV.to_string(), "2".to_string()),
            (UPGRADE_AVAILABLE_ENV.to_string(), "0".to_string()),
            (BOOTCOUNT_ENV.to_string(), "0".to_string()),
        ]
    );
    assert_eq!(active_collection(&mut env).unwrap(), Collection::Copy1);
}

#[test]
fn cmdline_identifies_booted_emmc_slot() {
    assert_eq!(
        collection_from_cmdline("console=ttymxc0,115200 root=/dev/mmcblk1p2 rootwait ro"),
        Some(Collection::Copy1)
    );
    assert_eq!(
        collection_from_cmdline("root=/dev/mmcblk3p3 quiet"),
        Some(Collection::Copy2)
    );
    assert_eq!(
        collection_from_cmdline("root=/dev/slot_a"),
        Some(Collection::Copy1)
    );
    assert_eq!(
        collection_from_cmdline("root=/dev/slot_b"),
        Some(Collection::Copy2)
    );
    // Host workstation roots or non-A/B partitions must not match.
    assert_eq!(collection_from_cmdline("root=/dev/nvme0n1p2"), None);
    assert_eq!(collection_from_cmdline("root=UUID=1234-5678"), None);
    assert_eq!(collection_from_cmdline("root=/dev/mmcblk1p4"), None);
}

#[test]
fn fw_setenv_script_uses_equals_format_and_rejects_invalid_entries() {
    let script = format_fw_setenv_script(&[
        (BOOT_PART_HEX_ENV, "3"),
        (BOOT_PART_ENV, "3"),
        (BOOTCOUNT_ENV, "0"),
        (UPGRADE_AVAILABLE_ENV, "1"),
    ])
    .expect("format script");
    assert_eq!(
        script,
        "mender_boot_part_hex=3\nmender_boot_part=3\nbootcount=0\nupgrade_available=1\n"
    );
    assert!(format_fw_setenv_script(&[("", "1")]).is_err());
    assert!(format_fw_setenv_script(&[("a=b", "1")]).is_err());
    assert!(format_fw_setenv_script(&[("a\nb", "1")]).is_err());
    assert!(format_fw_setenv_script(&[("a", "1\n2")]).is_err());
}

#[test]
fn fw_setenv_script_with_verifies_readback_and_catches_silent_noop() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Scratch::new("fw-setenv-script");
    let env_file = dir.path().join("env.txt");
    fs::write(&env_file, "mender_boot_part=2\nupgrade_available=0\n").unwrap();

    // Emulates libubootenv's `libuboot_load_file`: splits strictly on `=` and
    // silently ignores any line without `=`, exiting 0.
    let setenv = dir.path().join("fw_setenv");
    fs::write(
        &setenv,
        format!(
            "#!/bin/sh\nset -e\n[ \"$1\" = \"-s\" ] && [ \"$2\" = \"-\" ]\n\
             envfile=\"{}\"\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 *=*) k=${{line%%=*}}; v=${{line#*=}};\n\
                      grep -v \"^${{k}}=\" \"$envfile\" > \"$envfile.tmp\" || true;\n\
                      printf '%s=%s\\n' \"$k\" \"$v\" >> \"$envfile.tmp\";\n\
                      mv \"$envfile.tmp\" \"$envfile\" ;;\n\
                 *) continue ;;\n\
               esac\n\
             done\n",
            env_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&setenv, fs::Permissions::from_mode(0o755)).unwrap();

    let printenv = dir.path().join("fw_printenv");
    fs::write(
        &printenv,
        format!(
            "#!/bin/sh\nset -e\n[ \"$1\" = \"-n\" ]\n\
             line=$(grep \"^$2=\" \"{}\" | tail -n 1)\n\
             [ -n \"$line\" ] || exit 1\n\
             printf '%s\\n' \"${{line#*=}}\"\n",
            env_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&printenv, fs::Permissions::from_mode(0o755)).unwrap();

    fw_setenv_script_with(
        setenv.to_str().unwrap(),
        printenv.to_str().unwrap(),
        &[
            (BOOT_PART_HEX_ENV, "3"),
            (BOOT_PART_ENV, "3"),
            (BOOTCOUNT_ENV, "0"),
            (UPGRADE_AVAILABLE_ENV, "1"),
        ],
    )
    .expect("libubootenv-compatible script writes and verifies");

    // A silent no-op fw_setenv (exits 0 without mutating env) must be caught
    // by the read-back verification instead of reporting success.
    let noop_setenv = dir.path().join("fw_setenv_noop");
    fs::write(&noop_setenv, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    fs::set_permissions(&noop_setenv, fs::Permissions::from_mode(0o755)).unwrap();
    let err = fw_setenv_script_with(
        noop_setenv.to_str().unwrap(),
        printenv.to_str().unwrap(),
        &[(UPGRADE_AVAILABLE_ENV, "0"), (BOOTCOUNT_ENV, "0")],
    )
    .expect_err("silent no-op must fail read-back verification");
    assert!(
        err.to_string().contains("verify upgrade_available"),
        "{err}"
    );
}

#[test]
fn commit_slot_and_is_upgrade_armed_track_uboot_state() {
    struct MapEnv(std::collections::BTreeMap<String, String>);
    impl BootEnv for MapEnv {
        fn get(&mut self, name: &str) -> Result<String, BootError> {
            self.0
                .get(name)
                .cloned()
                .ok_or_else(|| BootError::BootEnv(format!("missing {name}")))
        }
        fn set(&mut self, name: &str, value: &str) -> Result<(), BootError> {
            self.0.insert(name.to_string(), value.to_string());
            Ok(())
        }
    }

    let mut env = MapEnv(std::collections::BTreeMap::new());
    revert_to(&mut env, Collection::Copy1).unwrap();
    assert!(!is_upgrade_armed(&mut env, Collection::Copy1).unwrap());

    activate(&mut env, Collection::Copy2).unwrap();
    assert!(is_upgrade_armed(&mut env, Collection::Copy1).unwrap());
    assert!(!is_upgrade_armed(&mut env, Collection::Copy2).unwrap());

    commit_slot(&mut env, Collection::Copy2).unwrap();
    assert!(!is_upgrade_armed(&mut env, Collection::Copy1).unwrap());
    assert!(!is_upgrade_armed(&mut env, Collection::Copy2).unwrap());
    assert_eq!(env.0.get(BOOT_PART_ENV).map(String::as_str), Some("3"));
    assert_eq!(env.0.get(BOOT_PART_HEX_ENV).map(String::as_str), Some("3"));
    assert_eq!(
        env.0.get(UPGRADE_AVAILABLE_ENV).map(String::as_str),
        Some("0")
    );
    assert_eq!(env.0.get(BOOTCOUNT_ENV).map(String::as_str), Some("0"));
}
