//! Unit tests for the bluetooth service: the USOCK frame layer, the CBOR subset
//! and the DFU plan decision. The OTA staging contract lives in
//! `staging_contract.rs`.

use std::path::PathBuf;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::dfu::{self, FirmwareVersion, FwType, ZipPair};
use scootie_bluetooth::usock::{self, Decoder, Frame};

// ------------------------------------------------------------------ helpers

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "scootie-bt-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A minimal **stored** (method 0) zip, which is what nrfutil emits.
fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // method 0 = stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
        count += 1;
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

// ------------------------------------------------------------------ protobuf

fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            return out;
        }
    }
}

fn len_field(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = varint(((field as u64) << 3) | 2);
    out.extend_from_slice(&varint(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn var_field(field: u32, v: u64) -> Vec<u8> {
    let mut out = varint((field as u64) << 3);
    out.extend_from_slice(&varint(v));
    out
}

fn init_packet(fw_version: u64, fw_type: u64) -> Vec<u8> {
    let mut init = var_field(1, fw_version);
    init.extend_from_slice(&var_field(2, 52));
    init.extend_from_slice(&var_field(4, fw_type));
    let mut command = var_field(1, 1);
    command.extend_from_slice(&len_field(2, &init));
    let mut signed = len_field(1, &command);
    signed.extend_from_slice(&len_field(3, &[0xAA; 64]));
    len_field(2, &signed)
}

// ------------------------------------------------------------------ usock

#[test]
fn crc16_arc_matches_the_reference() {
    // "123456789" → 0xBB3D is the canonical CRC-16/ARC check value.
    assert_eq!(usock::crc16_arc(b"123456789"), 0xBB3D);
}

#[test]
fn version_request_frame_is_byte_exact() {
    // The check-in frame the nRF keys on, pinned byte-for-byte.
    let payload = cbor::encode(T_BLE_VERSION, S_BLE_VERSION_REQUEST, &Value::U64(0));
    assert_eq!(
        payload,
        vec![0xA1, 0x19, 0xA0, 0x00, 0xA1, 0x19, 0xA0, 0x02, 0x00]
    );
    let frame = usock::encode_frame((T_BLE_VERSION & 0xFF) as u8, &payload).unwrap();
    assert_eq!(
        frame,
        vec![
            0xF6, 0xD9, 0x00, 0x09, 0x00, 0xF5, 0x19, 0xA1, 0x19, 0xA0, 0x00, 0xA1, 0x19, 0xA0,
            0x02, 0x00, 0x2F, 0x3C
        ]
    );
}

#[test]
fn decoder_round_trips_back_to_back_frames() {
    let a = usock::encode_frame(0x20, b"\x01\x02").unwrap();
    let b = usock::encode_frame(0x00, b"hello").unwrap();
    let mut chunk = a.clone();
    chunk.extend_from_slice(&b);
    let mut d = Decoder::new();
    let mut out = Vec::new();
    d.push(&chunk, &mut out);
    assert_eq!(
        out,
        vec![
            Frame {
                id: 0x20,
                payload: b"\x01\x02".to_vec()
            },
            Frame {
                id: 0x00,
                payload: b"hello".to_vec()
            },
        ]
    );
    assert_eq!(d.stats(), usock::Stats::default());
}

#[test]
fn decoder_drops_a_corrupt_header_and_resyncs() {
    let good = usock::encode_frame(0x20, b"payload").unwrap();
    let mut bad = usock::encode_frame(0x20, b"payload").unwrap();
    bad[5] ^= 0xFF; // header CRC
    let mut chunk = bad;
    chunk.extend_from_slice(&good);
    let mut d = Decoder::new();
    let mut out = Vec::new();
    d.push(&chunk, &mut out);
    assert_eq!(
        out,
        vec![Frame {
            id: 0x20,
            payload: b"payload".to_vec()
        }]
    );
    assert_eq!(d.stats().header_crc_fails, 1);
}

#[test]
fn decoder_drops_a_corrupt_payload_and_counts_garbage() {
    let mut bad = usock::encode_frame(0x20, b"payload").unwrap();
    let n = bad.len();
    bad[n - 1] ^= 0xFF; // payload CRC
    let mut d = Decoder::new();
    let mut out = Vec::new();
    d.push(&[0x00, 0x11], &mut out); // junk before the sync bytes
    d.push(&bad, &mut out);
    assert!(out.is_empty());
    assert_eq!(d.stats().payload_crc_fails, 1);
    assert_eq!(d.stats().sync_discards, 2);
}

// ------------------------------------------------------------------ cbor

#[test]
fn cbor_round_trips_every_value_shape() {
    // (encoded value, decoded value): a non-negative integer is carried on the
    // unsigned major type (CBOR major type 0).
    for (ty, sub, value, want) in [
        (
            T_DATA_STREAM,
            S_DATA_STREAM_ENABLE,
            Value::U64(0),
            Value::U64(0),
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_MILEAGE,
            Value::I64(-1250),
            Value::I64(-1250),
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_MILEAGE,
            Value::I64(12500),
            Value::U64(12500),
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_SOFTWARE_VERSION,
            Value::Text("v2.14.0-ls".into()),
            Value::Text("v2.14.0-ls".into()),
        ),
        (
            T_BLE_DEBUG,
            1,
            Value::Array(vec![Value::U64(2), Value::U64(7)]),
            Value::Array(vec![Value::U64(2), Value::U64(7)]),
        ),
    ] {
        let bytes = cbor::encode(ty, sub, &value);
        let decoded = cbor::decode(&bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].msg_type, ty);
        assert_eq!(decoded[0].subtype, ty + sub);
        assert_eq!(decoded[0].value, want);
    }
}

#[test]
fn cbor_decodes_the_accelerometer_subtype_zero_quirk() {
    // outer id and inner key both 0x0200, the intended sub-type in the value.
    let bytes = cbor::encode(T_ACCELEROMETER, 0, &Value::U64(0x0202));
    let decoded = cbor::decode(&bytes).unwrap();
    assert_eq!(decoded[0].msg_type, T_ACCELEROMETER);
    assert_eq!(decoded[0].subtype, T_ACCELEROMETER);
    assert_eq!(decoded[0].value.as_u64(), Some(0x0202));
}

#[test]
fn cbor_rejects_a_non_map_root() {
    assert!(cbor::decode(&[0x00]).is_err());
}

// ------------------------------------------------------------------ dfu

#[test]
fn firmware_version_parses_compares_and_gates() {
    let v = FirmwareVersion::parse("v2.0.0-1-ls").unwrap();
    assert_eq!((v.major, v.minor, v.patch, v.build), (2, 0, 0, 1));
    assert_eq!(v.suffix, "ls");
    assert_eq!(v.to_string(), "v2.0.0-1-ls");

    let a = FirmwareVersion::parse("1.12.0+alarm").unwrap();
    assert_eq!(a.build_metadata, "alarm");
    let b = FirmwareVersion::parse("v1.12.0").unwrap();
    assert_eq!(a.compare(&b), 0);
    assert!(a.is_newer_than(&b)); // metadata differs → update
    assert!(FirmwareVersion::parse("v1.12.1").unwrap().is_newer_than(&b));
    assert!(b.is_compatible());
    // The baseline: v1.0.0-sct is accepted; anything older is not.
    assert!(FirmwareVersion::parse("v1.0.0-sct")
        .unwrap()
        .is_compatible());
    assert!(!FirmwareVersion::parse("v0.9.0").unwrap().is_compatible());

    // Scootie (`-sct`) always migrates unsuffixed stock and `-ls` firmwares
    // regardless of numeric version, and non-`-sct` never downgrades `-sct`.
    let sct_102 = FirmwareVersion::parse("v1.0.2-sct").unwrap();
    let sct_103 = FirmwareVersion::parse("v1.0.3-sct").unwrap();
    let ls_210 = FirmwareVersion::parse("v2.10.0-ls").unwrap();
    assert!(sct_102.is_scootie());
    assert!(!b.is_scootie());
    assert!(!v.is_scootie());
    assert!(sct_102.is_newer_than(&b));
    assert!(sct_102.is_newer_than(&a));
    assert!(sct_102.is_newer_than(&ls_210));
    assert!(sct_102.is_newer_than(&v));
    assert!(!sct_102.is_newer_than(&sct_102));
    assert!(sct_103.is_newer_than(&sct_102));
    assert!(!sct_102.is_newer_than(&sct_103));
    assert!(!ls_210.is_newer_than(&sct_102));
    assert!(!b.is_newer_than(&sct_102));
}

#[test]
fn find_latest_zip_pair_prefers_scootie_over_pre_scootie_versions() {
    let dir = TempDir::new("zips-sct");
    for name in [
        "mdb-nrf52-bl-v2.10.0-ls.zip",
        "mdb-nrf52-app-v2.10.0-ls.zip",
        "mdb-nrf52-bl-v1.0.2-sct.zip",
        "mdb-nrf52-app-v1.0.2-sct.zip",
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    let pair = dfu::find_latest_zip_pair(dir.path()).unwrap();
    assert_eq!(pair.version, "v1.0.2-sct");
}

#[test]
fn find_latest_zip_pair_picks_the_newest_complete_pair() {
    let dir = TempDir::new("zips");
    for name in [
        "nrf-fw-bl-v2.0.0-ls.zip", // older, no app half
        "nrf-fw-app-v2.1.0-ls.zip",
        "nrf-fw-bl-v2.1.0-ls.zip",
        "unrelated.txt",
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    let pair = dfu::find_latest_zip_pair(dir.path()).unwrap();
    assert_eq!(pair.version, "v2.1.0-ls");
    assert!(pair.bl_path.ends_with("nrf-fw-bl-v2.1.0-ls.zip"));
    assert!(pair.app_path.ends_with("nrf-fw-app-v2.1.0-ls.zip"));

    assert!(dfu::find_latest_zip_pair(&dir.path().join("missing")).is_none());
}

#[test]
fn dfu_plan_queues_the_bootloader_stage_only_when_it_is_older() {
    let pair = ZipPair {
        version: "v2.1.0-ls".into(),
        bl_path: PathBuf::from("/fw/nrf-fw-bl-v2.1.0-ls.zip"),
        app_path: PathBuf::from("/fw/nrf-fw-app-v2.1.0-ls.zip"),
    };
    // TestBuildDFUPlan_BLUpdateNeeded
    let plan = dfu::build_dfu_plan(&pair, 3, 4, 2);
    assert_eq!(plan.stages.len(), 2);
    assert_eq!(plan.stages[0].label, "bootloader+softdevice");
    assert_eq!(plan.stages[0].path, pair.bl_path);
    assert_eq!(plan.stages[1].label, "application");
    assert_eq!(
        plan.summary(),
        "v2.1.0-ls: bootloader+softdevice → application"
    );

    // BL already current / ahead of target: application only.
    assert_eq!(dfu::build_dfu_plan(&pair, 4, 4, 2).stages.len(), 1);
    assert_eq!(dfu::build_dfu_plan(&pair, 5, 4, 2).stages.len(), 1);
}

#[test]
fn zip_init_packets_yield_the_shipped_versions() {
    let dir = TempDir::new("dfuzip");
    // bl init packet: fw_version 4, type 3 (SOFTDEVICE_BOOTLOADER)
    let bl = dir.path().join("nrf-fw-bl-v2.1.0-ls.zip");
    std::fs::write(
        &bl,
        stored_zip(&[("sd_bl.dat", &init_packet(4, 3)), ("manifest.json", b"{}")]),
    )
    .unwrap();
    // app init packet: fw_version 2, type 0 (APPLICATION)
    let app = dir.path().join("nrf-fw-app-v2.1.0-ls.zip");
    std::fs::write(&app, stored_zip(&[("app.dat", &init_packet(2, 0))])).unwrap();

    let bl_info = dfu::parse_zip_dfu_info(&bl).unwrap();
    let bl_packet = bl_info.bootloader().unwrap();
    assert_eq!(bl_packet.fw_version, 4);
    assert_eq!(bl_packet.fw_type, FwType::SoftDeviceBootloader);
    assert!(bl_info.application().is_none());

    let app_info = dfu::parse_zip_dfu_info(&app).unwrap();
    assert_eq!(app_info.application().unwrap().fw_version, 2);
}

// ------------------------------------------------------------------ binary

#[test]
fn the_binary_exits_fatal_when_the_bus_is_unreachable() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_scootie-bluetooth"))
        .args(["--socket", "/nonexistent/scootie/bus.sock"])
        .output()
        .expect("spawn scootie-bluetooth");
    // Fatal startup failure exits 1, not 2.
    assert_eq!(
        out.status.code(),
        Some(1),
        "unreachable bus requires a FATAL exit"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("FATAL"), "stderr was {stderr:?}");
}

#[test]
fn the_binary_accepts_the_cli_surface() {
    let bin = env!("CARGO_BIN_EXE_scootie-bluetooth");
    let version = std::process::Command::new(bin)
        .arg("-version")
        .output()
        .unwrap();
    assert_eq!(version.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("scootie-bluetooth "));

    let unknown = std::process::Command::new(bin)
        .arg("--no-such-flag")
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2), "unknown flag exits 2");
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("not defined"));

    // Undefined flags are rejected with exit code 2.
    for unknown_flag in ["--unknown-flag", "--another-unknown-flag"] {
        let out = std::process::Command::new(bin)
            .arg(unknown_flag)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{unknown_flag} must be rejected"
        );
    }

    // Active flags (--log-level is handled by scootie_log::init_cli) are
    // accepted: the unreachable bus is the only failure.
    let active = std::process::Command::new(bin)
        .args([
            "-log-level",
            "info",
            "-baud",
            "115200",
            "--socket",
            "/nonexistent/scootie/bus.sock",
        ])
        .output()
        .unwrap();
    assert_eq!(
        active.status.code(),
        Some(1),
        "active flags must be accepted"
    );
}

// ------------------------------------------------------------------ cbor wire vectors
//
// The expected bytes below pin the exact CBOR wire bytes the nRF firmware
// parses (`map[uint16]map[uint16]T`), which must stay byte-exact.

#[test]
fn cbor_encoding_matches_wire_vectors() {
    let cases: &[(u16, u16, Value, &str)] = &[
        (
            T_DATA_STREAM,
            S_DATA_STREAM_ENABLE,
            Value::U64(0),
            "a118c0a118c100",
        ),
        (
            T_BLE_VERSION,
            S_BLE_VERSION_REQUEST,
            Value::U64(0),
            "a119a000a119a00200",
        ),
        (
            T_BLE_PARAM,
            S_BLE_PARAM_MAC,
            Value::U64(0),
            "a119a080a119a08100",
        ),
        (
            T_BLE_COMMAND,
            CMD_ADV_RESTART_NO_WHITELIST,
            Value::U64(0),
            "a119aa00a119aa0200",
        ),
        (
            T_BLE_DEBUG,
            S_DEBUG_RESET_ACK,
            Value::U64(0),
            "a119a020a119a02300",
        ),
        (
            T_VEHICLE_STATE,
            S_VEHICLE_STATE,
            Value::U64(1),
            "a11820a1182101",
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_MILEAGE,
            Value::I64(12_500),
            "a119a040a119a0421930d4",
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_MILEAGE,
            Value::I64(-1250),
            "a119a040a119a0423904e1",
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_NAVIGATION_ACTIVE,
            Value::U64(1),
            "a119a040a119a04401",
        ),
        (
            T_BATTERY,
            S_BAT_SLOT1_CHARGE,
            Value::U64(57),
            "a118e0a118f51839",
        ),
        (
            T_POWER_MANAGEMENT,
            S_PM_STATE,
            Value::U64(5),
            "a1190800a119080105",
        ),
        (
            T_SCOOTER_INFO,
            S_INFO_SOFTWARE_VERSION,
            Value::Text("v2.14.0-ls".into()),
            "a119a040a119a0416a76322e31342e302d6c73",
        ),
        (
            T_BLE_PARAM,
            S_BLE_STATUS,
            Value::U64(65_535),
            "a119a080a119a08419ffff",
        ),
    ];
    for (ty, sub, value, want) in cases {
        let got = cbor::encode(*ty, *sub, value);
        assert_eq!(
            hex(&got),
            *want,
            "type 0x{ty:04x} sub {sub} value {value:?}"
        );
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn cbor_decode_enforces_strict_wire_rules() {
    // Reject trailing bytes, and drop a payload that is not exactly one
    // top-level key. Both outcomes mean no handler runs.
    let one = cbor::encode(T_BLE_VERSION, S_BLE_VERSION_REQUEST, &Value::U64(0));
    let mut trailing = one.clone();
    trailing.push(0x00);
    assert!(
        cbor::decode(&trailing).is_err(),
        "trailing bytes must be rejected"
    );

    let two_outer = [
        0xa2, 0x19, 0xa0, 0x00, 0xa1, 0x01, 0x02, 0x19, 0xa0, 0x40, 0xa1, 0x02, 0x03,
    ];
    assert!(
        cbor::decode(&two_outer).unwrap().is_empty(),
        "two top-level keys are dropped"
    );

    // Invalid UTF-8 in a text string must be rejected rather than replaced
    // with U+FFFD.
    let invalid_utf8 = [0xa1, 0x19, 0xa0, 0x00, 0xa1, 0x19, 0xa0, 0x01, 0x61, 0xff];
    assert!(
        cbor::decode(&invalid_utf8).is_err(),
        "invalid UTF-8 must be rejected"
    );

    // Outer keys fit in u16, so 65536 fails decode.
    let outer_big = [0xa1, 0x1a, 0x00, 0x01, 0x00, 0x00, 0xa1, 0x01, 0x02];
    assert!(cbor::decode(&outer_big).is_err());

    // Inner keys stay u64 during decode, skipping anything that is not an
    // unsigned <= 0xFFFF key. Empty result = nothing dispatched.
    let neg_inner = [0xa1, 0x19, 0xa0, 0x00, 0xa1, 0x20, 0x01];
    assert!(cbor::decode(&neg_inner).unwrap().is_empty());
    let big_inner = [
        0xa1, 0x19, 0xa0, 0x00, 0xa1, 0x1a, 0x00, 0x01, 0x00, 0x00, 0x01,
    ];
    assert!(cbor::decode(&big_inner).unwrap().is_empty());

    // The ACK shape `{0xC0: {}}` is a valid, empty-inner message.
    let ack = [0xa1, 0x18, 0xc0, 0xa0];
    assert!(cbor::decode(&ack).unwrap().is_empty());
}

// ------------------------------------------------------------------ DFU serial (SLIP)
//
// The request the service sends to the bootloader and the 16-byte response it
// parses are the DFU wire format (BL version probe before a staged update;
// also the startup probe that detects a device stuck in DFU).

#[test]
fn slip_encode_matches_wire_framing() {
    use scootie_bluetooth::dfu::slip_encode;
    for (input, want) in [
        (vec![], vec![0xC0]),
        (vec![0x0B, 0x00], vec![0x0B, 0x00, 0xC0]),
        (vec![0xC0], vec![0xDB, 0xDC, 0xC0]),
        (vec![0xDB], vec![0xDB, 0xDD, 0xC0]),
        (
            vec![0x01, 0xC0, 0x02, 0xDB, 0x03],
            vec![0x01, 0xDB, 0xDC, 0x02, 0xDB, 0xDD, 0x03, 0xC0],
        ),
    ] {
        assert_eq!(slip_encode(&input), want, "input {input:02x?}");
    }
}

#[test]
fn slip_read_packet_decodes_wire_framing() {
    use scootie_bluetooth::dfu::{slip_read_packet, SlipError};
    use std::io::Cursor;

    let cases: &[(&str, &[u8], &[u8])] = &[
        (
            "plain 16-byte response",
            &[
                0x60, 0x0B, 0x01, 0x02, 0x04, 0x00, 0x00, 0x00, 0x00, 0x80, 0x0F, 0x00, 0xD0, 0x55,
                0x00, 0x00, 0xC0,
            ],
            &[
                0x60, 0x0B, 0x01, 0x02, 0x04, 0x00, 0x00, 0x00, 0x00, 0x80, 0x0F, 0x00, 0xD0, 0x55,
                0x00, 0x00,
            ],
        ),
        (
            "leading end marker is consumed",
            &[0xC0, 0x60, 0x0B, 0x01, 0x02, 0xC0],
            &[0x60, 0x0B, 0x01, 0x02],
        ),
        (
            "escaped END",
            &[0x01, 0xDB, 0xDC, 0x02, 0xC0],
            &[0x01, 0xC0, 0x02],
        ),
        (
            "escaped ESC",
            &[0x01, 0xDB, 0xDD, 0x02, 0xC0],
            &[0x01, 0xDB, 0x02],
        ),
    ];
    for (name, raw, want) in cases {
        let mut r = Cursor::new(raw);
        assert_eq!(slip_read_packet(&mut r, 64).unwrap(), *want, "{name}");
    }

    assert_eq!(
        slip_read_packet(&mut Cursor::new([0x01u8, 0xDB, 0xFF, 0xC0]), 64),
        Err(SlipError::BadEscape(0xFF))
    );
    assert!(matches!(
        slip_read_packet(&mut Cursor::new([0x01u8, 0x02]), 64),
        Err(SlipError::Truncated(2))
    ));
    assert_eq!(
        slip_read_packet(&mut Cursor::new([]), 64),
        Err(SlipError::Eof)
    );
    assert!(matches!(
        slip_read_packet(&mut Cursor::new([1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0xC0]), 5),
        Err(SlipError::TooLarge(5))
    ));
}

#[test]
fn dfu_firmware_version_response_parses_correctly() {
    use scootie_bluetooth::dfu::{parse_firmware_version_response, DfuFirmwareVersionInfo};

    let packet = [
        0x60, 0x0B, 0x01, 0x02, 0x04, 0x00, 0x00, 0x00, 0x00, 0x80, 0x0F, 0x00, 0xD0, 0x55, 0x00,
        0x00,
    ];
    assert_eq!(
        parse_firmware_version_response(&packet).unwrap(),
        DfuFirmwareVersionInfo {
            image_type: 0x02,
            version: 4,
            addr: 0x000F_8000,
            length: 0x0000_55D0,
        }
    );

    assert!(parse_firmware_version_response(&[0x60, 0x0B, 0x01, 0x02]).is_err());
    let mut wrong_marker = packet;
    wrong_marker[0] = 0x61;
    assert!(parse_firmware_version_response(&wrong_marker).is_err());
    let mut wrong_op = packet;
    wrong_op[1] = 0x09;
    assert!(parse_firmware_version_response(&wrong_op).is_err());
    let mut non_success = packet;
    non_success[2] = 0x04;
    assert!(parse_firmware_version_response(&non_success).is_err());
}

#[test]
fn dfu_version_query_wire_round_trip() {
    use scootie_bluetooth::dfu::{query_firmware_version, NRF_DFU_IMAGE_IDX_BOOTLOADER};
    let wire = [
        0x60, 0x0B, 0x01, 0x02, 0x04, 0x00, 0x00, 0x00, 0x00, 0x80, 0x0F, 0x00, 0xD0, 0x55, 0x00,
        0x00, 0xC0,
    ];
    let mut request = Vec::new();
    let mut response = std::io::Cursor::new(wire);
    let info =
        query_firmware_version(&mut request, &mut response, NRF_DFU_IMAGE_IDX_BOOTLOADER).unwrap();
    assert_eq!(request, vec![0x0B, 0x00, 0xC0]);
    assert_eq!(info.version, 4);
    assert_eq!(info.image_type, 0x02);
}

#[test]
fn zip_pair_names_follow_expected_pattern() {
    let dir = TempDir::new("zipnames");
    for name in [
        "nrf-fw-bl-v.zip", // `v[^/]+` needs at least one character after 'v'
        "nrf-fw-app-v.zip",
        "nrf-fw-bl-v2.0.0-ls.zip.bak",
        "nrf-fw-bl-2.0.0-ls.zip", // version must start with 'v'
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    assert!(dfu::find_latest_zip_pair(dir.path()).is_none());

    // A greedy prefix: the *last* "-bl-"/"-app-" before a `v…` is the separator,
    // so a prefix that itself contains "-app-" is preserved.
    std::fs::write(dir.path().join("a-app-b-bl-v3.0.0.zip"), b"").unwrap();
    std::fs::write(dir.path().join("a-app-b-app-v3.0.0.zip"), b"").unwrap();
    let pair = dfu::find_latest_zip_pair(dir.path()).unwrap();
    assert_eq!(pair.version, "v3.0.0");
    assert!(pair.bl_path.ends_with("a-app-b-bl-v3.0.0.zip"));
    assert!(pair.app_path.ends_with("a-app-b-app-v3.0.0.zip"));
}

// ------------------------------------------------------------------ bus fixture
//
// The command consumer and the init pacing need a real broker (the service is
// never mocked). These tests run one in-process and drive the
// shipped `Service` against it.

mod bus_fixture {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use scootie_bus::broker::Broker;
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;

    use super::TempDir;

    static SEQ: AtomicU32 = AtomicU32::new(0);

    pub struct BusFixture {
        pub client: Client,
        _dir: TempDir,
    }

    impl BusFixture {
        pub fn new(tag: &str) -> BusFixture {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = TempDir::new(&format!("{tag}-{n}"));
            let socket = dir.path().join("bus.sock");
            let listener = UnixListener::bind(&socket).expect("bind bus socket");
            let broker = Arc::new(Broker::new(
                Schema::load(),
                dir.path().join("settings.toml"),
            ));
            std::thread::spawn(move || {
                let _ = scootie_bus::broker::serve(broker, listener);
            });
            let client = Client::connect(&socket).expect("connect broker");
            BusFixture { client, _dir: dir }
        }
    }
}

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use scootie_bluetooth::link::{LinkError, LinkManager, NrfLink};
use scootie_bluetooth::{Config, Service};
use scootie_bus::state_keys_capnp::StateKey;

use bus_fixture::BusFixture;

/// A scripted transport: records every frame (with the virtual timestamp it was
/// written at), every reopen, and can be told to fail writes.
struct RecordingLink {
    written: Vec<(u64, u16, u16, Value)>,
    reopens: Vec<u32>,
    clock: u64,
    fail_write: bool,
    fail_reopen: bool,
    rx: VecDeque<Vec<u8>>,
}

impl RecordingLink {
    fn new() -> RecordingLink {
        RecordingLink {
            written: Vec::new(),
            reopens: Vec::new(),
            clock: 0,
            fail_write: false,
            fail_reopen: false,
            rx: VecDeque::new(),
        }
    }

    fn last_type(&self, msg_type: u16, subtype_abs: u16) -> Vec<(u16, u16, Value)> {
        self.written
            .iter()
            .filter(|(_, ty, sub, _)| *ty == msg_type && *sub == subtype_abs)
            .map(|(_, ty, sub, v)| (*ty, *sub, v.clone()))
            .collect()
    }
}

fn decode_one(bytes: &[u8]) -> (u16, u16, Value) {
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    (e.msg_type, e.subtype, e.value.clone())
}

impl NrfLink for RecordingLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        if self.fail_write {
            return Err(LinkError("scripted write failure".into()));
        }
        let (ty, sub, value) = decode_one(bytes);
        self.written.push((self.clock, ty, sub, value));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        if self.fail_reopen {
            return Err(LinkError("scripted reopen failure".into()));
        }
        Ok(())
    }
    fn pace(&mut self, ms: u64) {
        self.clock += ms;
    }
}

// ------------------------------------------------------------------ commands
//
// Each test drives the real queue consumer and asserts the exact frame the
// handler writes, that the command was acknowledged (popped), and — once,
// below — the error path.

fn assert_command(command: &str, msg_type: u16, subtype: u16, value: u64) {
    let fixture = BusFixture::new("cmd");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.queue_send(Q_BLUETOOTH, command.as_bytes()).unwrap();
    svc.drain_commands(&mut bus, &mut link)
        .unwrap_or_else(|e| panic!("drain_commands({command}): {e}"));

    assert_eq!(link.written.len(), 1, "{command}: {:#?}", link.written);
    let (_, ty, sub, got) = &link.written[0];
    assert_eq!(
        (*ty, *sub),
        (msg_type, msg_type.wrapping_add(subtype)),
        "{command}: wire target"
    );
    assert_eq!(got.as_u64(), Some(value), "{command}: value");
    // Acknowledged: the item was consumed, not requeued.
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

macro_rules! command_test {
    ($name:ident, $cmd:literal, $ty:expr, $sub:expr, $val:expr) => {
        #[test]
        fn $name() {
            assert_command($cmd, $ty, $sub, $val);
        }
    };
}

command_test!(
    cmd_advertising_start_with_whitelisting,
    "advertising-start-with-whitelisting",
    T_BLE_COMMAND,
    CMD_ADV_START_WITH_WHITELIST,
    0
);
command_test!(
    cmd_advertising_restart_no_whitelisting,
    "advertising-restart-no-whitelisting",
    T_BLE_COMMAND,
    CMD_ADV_RESTART_NO_WHITELIST,
    0
);
command_test!(
    cmd_advertising_stop,
    "advertising-stop",
    T_BLE_COMMAND,
    CMD_ADV_STOP,
    0
);
command_test!(
    cmd_delete_bond,
    "delete-bond",
    T_BLE_COMMAND,
    CMD_DELETE_BOND,
    0
);
command_test!(
    cmd_delete_all_bonds,
    "delete-all-bonds",
    T_BLE_COMMAND,
    CMD_DELETE_ALL_BONDS,
    0
);
command_test!(
    cmd_remove_pairing_pin,
    "remove",
    T_BLE_PARAM + S_BLE_PIN_REMOVE,
    0,
    1
);
command_test!(cmd_ltc_enable, "ltc-enable", T_LTC_CONTROL, S_LTC_SET, 1);
command_test!(cmd_ltc_disable, "ltc-disable", T_LTC_CONTROL, S_LTC_SET, 0);
command_test!(
    cmd_ltc_force_enable,
    "ltc-force-enable",
    T_LTC_CONTROL,
    S_LTC_FORCE_SET,
    1
);
command_test!(
    cmd_ltc_force_disable,
    "ltc-force-disable",
    T_LTC_CONTROL,
    S_LTC_FORCE_SET,
    0
);
command_test!(cmd_ltc_status, "ltc-status", T_LTC_CONTROL, S_LTC_STATUS, 0);
command_test!(
    cmd_data_stream_sync,
    "data-stream-sync",
    T_DATA_STREAM,
    S_DATA_STREAM_SYNC,
    1
);

#[test]
fn cmd_unknown_is_acknowledged_without_a_frame() {
    let fixture = BusFixture::new("cmd-unknown");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.queue_send(Q_BLUETOOTH, b"not-a-command").unwrap();
    svc.drain_commands(&mut bus, &mut link).unwrap();

    assert!(link.written.is_empty(), "{:#?}", link.written);
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

#[test]
fn cmd_write_failure_is_reported_and_the_item_is_consumed() {
    let fixture = BusFixture::new("cmd-fail");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    link.fail_write = true;

    bus.queue_send(Q_BLUETOOTH, b"advertising-stop").unwrap();
    let err = svc
        .drain_commands(&mut bus, &mut link)
        .expect_err("a dead link must propagate the write failure");
    assert!(err.contains("scripted write failure"), "{err}");
    // The handler returns the error to the queue consumer after the item
    // has been popped; it is not redelivered (no retry loop).
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

#[test]
fn cmd_firmware_update_needs_no_reported_version() {
    let fixture = BusFixture::new("cmd-fw-none");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.queue_send(Q_BLUETOOTH, b"firmware-update").unwrap();
    svc.drain_commands(&mut bus, &mut link).unwrap();
    // The command queues the force update; with no zips the tick is silent.
    svc.advance_to(1_000, &mut bus, &mut link);

    assert!(link.written.is_empty());
    let ble = bus.state_get(StateKey::Ble).unwrap();
    assert_eq!(ble.get("firmware-update-status").cloned(), None);
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

#[test]
fn cmd_firmware_update_forces_the_update_with_no_bundle() {
    let fixture = BusFixture::new("cmd-fw");
    let mut bus = fixture.client;
    let dir = TempDir::new("cmd-fw-dir");
    let mut svc = Service::new(Config {
        auto_update: false,
        firmware_dir: dir.path().join("nrf-fw"),
        staging_dir: dir.path().join("ota"),
        ..Config::default()
    });
    let mut link = RecordingLink::new();

    // The reported version is irrelevant to the force command.
    bus.state_push(
        StateKey::System,
        &[(
            "nrf-fw-version".to_string(),
            scootie_bus::broker::Val::Text("v2.0.0-ls".into()),
        )],
    )
    .unwrap();
    bus.queue_send(Q_BLUETOOTH, b"firmware-update").unwrap();
    svc.drain_commands(&mut bus, &mut link).unwrap();

    // No bundle: the tick's force update finds nothing and, as in
    // `GetLatestFirmware`, leaves the status alone. No UART frame either.
    assert!(link.written.is_empty());
    svc.advance_to(1_000, &mut bus, &mut link);
    let ble = bus.state_get(StateKey::Ble).unwrap();
    assert_eq!(ble.get("firmware-update-status").cloned(), None);
    assert!(link.written.is_empty());
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

#[test]
fn pump_drains_the_bluetooth_queue() {
    let fixture = BusFixture::new("cmd-pump");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.queue_send(Q_BLUETOOTH, b"data-stream-sync").unwrap();
    svc.pump(&mut bus, &mut link).unwrap();

    let syncs = link.last_type(T_DATA_STREAM, T_DATA_STREAM + S_DATA_STREAM_SYNC);
    assert_eq!(syncs.len(), 1, "{:#?}", link.written);
    assert_eq!(syncs[0].2.as_u64(), Some(1));
    assert_eq!(bus.queue_receive(Q_BLUETOOTH, 1).unwrap(), None);
}

// ------------------------------------------------------------------ link manager
//
// The fake transport keeps the clock virtual so every timeout is exact and the
// suite never sleeps.

fn negotiate(link: &mut RecordingLink, lm: &mut LinkManager, now: u64) -> u32 {
    lm.start_negotiation(now, link);
    let caps_abs = T_LINK + S_LINK_CAPS;
    assert_eq!(link.last_type(T_LINK, caps_abs).len(), 1, "CAPS probe");
    lm.on_link_message(
        now + 10,
        caps_abs,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
        link,
    );
    let baud_abs = T_LINK + S_LINK_BAUD_SET;
    assert_eq!(link.last_type(T_LINK, baud_abs).len(), 1, "BAUD_SET");
    lm.on_link_message(now + 20, baud_abs, &Value::U64(LINK_BAUD_FAST as u64), link);
    assert_eq!(
        link.reopens.last(),
        Some(&LINK_BAUD_FAST),
        "port reopened fast"
    );
    let ping = link
        .last_type(T_LINK, T_LINK + S_LINK_PING)
        .pop()
        .expect("PING verify");
    let nonce = ping.2.as_u64().unwrap() as u32;
    lm.on_link_message(
        now + 30,
        T_LINK + S_LINK_PING,
        &Value::U64(nonce as u64),
        link,
    );
    nonce
}

#[test]
fn link_negotiates_115200_to_1m_and_resyncs() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);

    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert_eq!(lm.caps(), LINK_CAP_BAUD_1M);
    assert!(
        lm.take_needs_resync(),
        "state must be re-pushed after the reopen"
    );
    assert!(!lm.take_needs_reinit());
}

#[test]
fn link_115200_only_firmware_stays_at_115200() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    lm.start_negotiation(0, &mut link);
    lm.on_link_message(10, T_LINK + S_LINK_CAPS, &Value::U64(0), &mut link);

    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert!(link.reopens.is_empty());
    assert!(link.last_type(T_LINK, T_LINK + S_LINK_BAUD_SET).is_empty());
}

#[test]
fn link_baud_ack_refusal_keeps_the_boot_rate() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    lm.start_negotiation(0, &mut link);
    lm.on_link_message(
        10,
        T_LINK + S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
        &mut link,
    );
    // The nRF answers with the rate it is staying at.
    lm.on_link_message(
        20,
        T_LINK + S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_DEFAULT as u64),
        &mut link,
    );

    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert!(link.reopens.is_empty());
}

#[test]
fn link_caps_probe_retries_three_times_then_settles() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    lm.start_negotiation(0, &mut link);
    assert_eq!(link.last_type(T_LINK, T_LINK + S_LINK_CAPS).len(), 1);

    lm.tick(LINK_PROBE_TIMEOUT_MS, &mut link, Default::default());
    lm.tick(2 * LINK_PROBE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(link.last_type(T_LINK, T_LINK + S_LINK_CAPS).len(), 3);
    // A third timeout exhausts the retries: 115200-only firmware, no upshift.
    lm.tick(3 * LINK_PROBE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert!(link.reopens.is_empty());
}

#[test]
fn link_keepalive_falls_back_after_two_missed_pings() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);
    let pings_before = link.last_type(T_LINK, T_LINK + S_LINK_PING).len();

    // First keepalive PING 5 s after the verified upshift (at 30 ms); its
    // echo never arrives.
    let t = 30 + KEEPALIVE_PERIOD_MS;
    lm.tick(t, &mut link, Default::default());
    assert_eq!(
        link.last_type(T_LINK, T_LINK + S_LINK_PING).len(),
        pings_before + 1
    );
    // Miss 1: one retry.
    lm.tick(t + KEEPALIVE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(
        link.last_type(T_LINK, T_LINK + S_LINK_PING).len(),
        pings_before + 2
    );
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    // Miss 2: fallback — reopen at the boot rate and re-initialise.
    lm.tick(t + 2 * KEEPALIVE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_DEFAULT));
    assert!(lm.take_needs_reinit());
}

#[test]
fn link_garbage_alone_keeps_the_fast_link() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);

    // A storm measured on a tick whose PING is healthy is not a link failure.
    let storm = usock::Stats {
        sync_discards: GARBAGE_DISCARD_LIMIT,
        ..Default::default()
    };
    let t = 30 + KEEPALIVE_PERIOD_MS;
    lm.tick(t, &mut link, storm);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());

    // The window closes on every tick, so the same counters never count twice.
    lm.tick(t + KEEPALIVE_TIMEOUT_MS, &mut link, storm);
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());
}

#[test]
fn link_garbage_with_a_missed_ping_falls_back() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);

    // The keepalive PING goes out with a clean window.
    let t = 30 + KEEPALIVE_PERIOD_MS;
    lm.tick(t, &mut link, Default::default());
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    // Its echo is overdue and the same tick saw a storm: one miss is enough.
    lm.tick(
        t + KEEPALIVE_TIMEOUT_MS,
        &mut link,
        usock::Stats {
            sync_discards: GARBAGE_DISCARD_LIMIT,
            ..Default::default()
        },
    );
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert!(lm.take_needs_reinit());
}

#[test]
fn link_good_ping_resets_the_miss_streak() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);

    let t = 30 + KEEPALIVE_PERIOD_MS;
    lm.tick(t, &mut link, Default::default());
    // Miss 1: the echo never arrived.
    lm.tick(t + KEEPALIVE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    // A garbage-only tick while the echo is in flight is not a failure and
    // does not disturb the pending PING.
    lm.tick(
        t + KEEPALIVE_TIMEOUT_MS + 1_000,
        &mut link,
        usock::Stats {
            sync_discards: GARBAGE_DISCARD_LIMIT,
            ..Default::default()
        },
    );
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);

    // The retry's echo lands, clearing the streak.
    let nonce = link
        .last_type(T_LINK, T_LINK + S_LINK_PING)
        .pop()
        .expect("retry PING")
        .2
        .as_u64()
        .unwrap() as u32;
    lm.on_link_message(
        t + KEEPALIVE_TIMEOUT_MS + 1_010,
        T_LINK + S_LINK_PING,
        &Value::U64(nonce as u64),
        &mut link,
    );

    // One later clean miss must not reach the limit: the streak restarted.
    let t2 = t + 2 * KEEPALIVE_PERIOD_MS;
    lm.tick(t2, &mut link, Default::default());
    lm.tick(t2 + KEEPALIVE_TIMEOUT_MS, &mut link, Default::default());
    assert_eq!(lm.current_baud(), LINK_BAUD_FAST);
    assert!(!lm.take_needs_reinit());
}

#[test]
fn link_suspend_blocks_operations_until_resume() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    lm.suspend();
    assert!(lm.suspended());

    lm.start_negotiation(0, &mut link);
    assert!(link.written.is_empty(), "suspended manager wrote a frame");
    assert!(!lm.ensure_baud(LINK_BAUD_DEFAULT, &mut link));

    assert!(lm.resume());
    lm.start_negotiation(1, &mut link);
    assert_eq!(link.last_type(T_LINK, T_LINK + S_LINK_CAPS).len(), 1);

    lm.stop();
    assert!(!lm.resume(), "a stopped manager never resumes");
}

#[test]
fn link_downshift_for_suspend_is_wire_silent() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);
    let written = link.written.len();

    lm.downshift_for_suspend(&mut link);
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_DEFAULT));
    // No BAUD_SET and no PING: a reply would wake the iMX.
    assert_eq!(link.written.len(), written);
}

#[test]
fn link_ensure_baud_downshifts_cooperatively() {
    let mut link = RecordingLink::new();
    let mut lm = LinkManager::new();
    negotiate(&mut link, &mut lm, 0);
    assert!(lm.ensure_baud(LINK_BAUD_DEFAULT, &mut link));
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_DEFAULT));
    // It commanded the switch before reopening the port.
    assert_eq!(link.last_type(T_LINK, T_LINK + S_LINK_BAUD_SET).len(), 2);
}

// ------------------------------------------------------------------ pacing

#[test]
fn init_frames_are_spaced_50ms_on_the_virtual_clock() {
    let fixture = BusFixture::new("pace");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    // Every one of the seven steps writes a frame, so all seven 50 ms steps
    // are present without a missing MDB-version step.
    bus.state_push(
        StateKey::VersionMdb,
        &[(
            "version".to_string(),
            scootie_bus::broker::Val::Text("v3.1.0".into()),
        )],
    )
    .unwrap();

    svc.start(0, &mut bus, &mut link).unwrap();

    assert!(link.written.len() >= 7);
    for (i, (at_ms, ..)) in link.written.iter().take(7).enumerate() {
        assert_eq!(
            *at_ms,
            i as u64 * INIT_FRAME_SPACING_MS,
            "init frame {i} at {at_ms} ms"
        );
    }
    // Six gaps before the advertising frame; the service clock matches.
    assert_eq!(svc.now_ms(), 6 * INIT_FRAME_SPACING_MS);
    // The first state push is the init sequence's own seven frames.
    let (_, ty, sub, _) = &link.written[6];
    assert_eq!(
        (*ty, *sub),
        (T_BLE_COMMAND, T_BLE_COMMAND + CMD_ADV_RESTART_NO_WHITELIST)
    );
}

/// A transport that takes the trait's default `pace`, i.e. the real one.
struct PlainLink;

impl NrfLink for PlainLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, _bytes: &[u8]) -> Result<(), LinkError> {
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(None)
    }
}

#[test]
fn the_default_transport_pace_really_sleeps() {
    let mut link = PlainLink;
    let start = Instant::now();
    link.pace(20);
    assert!(
        start.elapsed() >= Duration::from_millis(20),
        "the real transport did not pace: {:?}",
        start.elapsed()
    );
}

// ------------------------------------------------------------------ deadlines

#[test]
fn chronyc_query_is_killed_at_the_deadline() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("chronyc");
    let slow = dir.path().join("slow-chronyc");
    std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    let started = Instant::now();
    let trusted = scootie_bluetooth::service::ntp_trusted_with(
        slow.to_str().unwrap(),
        Duration::from_millis(200),
    );
    assert!(!trusted, "a timed-out sample is not trusted");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the query was not bounded: {:?}",
        started.elapsed()
    );

    // The output path still parses a sample that finishes in time.
    let fast = dir.path().join("fast-chronyc");
    std::fs::write(
        &fast,
        "#!/bin/sh\nprintf 'Reference ID    : C0A80101 (ntp.example)\\nLeap status     : Normal\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&fast, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(scootie_bluetooth::service::ntp_trusted_with(
        fast.to_str().unwrap(),
        Duration::from_millis(scootie_bluetooth::service::NTP_QUERY_TIMEOUT_MS),
    ));
}

#[test]
fn link_recovery_survives_a_failed_reopen() {
    let mut link = RecordingLink::new();
    link.fail_reopen = true;
    let mut lm = LinkManager::new();
    lm.start_negotiation(0, &mut link);
    // CAPS offered, BAUD_SET acked: both reopen attempts fail.
    lm.on_link_message(
        10,
        T_LINK + S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
        &mut link,
    );
    lm.on_link_message(
        20,
        T_LINK + S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
        &mut link,
    );
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
    // `EnsureLinkBaud` takes the same recovery branch.
    assert!(!lm.ensure_baud(LINK_BAUD_FAST, &mut link));
    assert_eq!(lm.current_baud(), LINK_BAUD_DEFAULT);
}
