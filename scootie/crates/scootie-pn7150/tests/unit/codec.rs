use super::*;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

// -- APDU framing tests ------------------------------------------------

#[test]
fn parse_apdu_data_accepts_valid_and_rejects_malformed() {
    let want = vec![0x90, 0x00];
    let mut frame = vec![0x00, 0x00, 0x02, 0x90, 0x00];
    let got = parse_apdu_data(&frame).expect("valid DATA");
    assert_eq!(got, want);
    // The returned slice must not alias the receive buffer.
    frame[3] = 0x6A;
    assert_eq!(got, want);
    for bad in [
        vec![0x60, 0x06, 0x02, 0x90, 0x00],
        vec![0x00, 0x01, 0x02, 0x90, 0x00],
        vec![0x00, 0x00, 0x04, 0x90, 0x00],
        vec![0x00, 0x00, 0x00],
    ] {
        assert!(parse_apdu_data(&bad).is_err(), "accepted {bad:02X?}");
    }
}

// -- NCI / T2T framing tests -------------------------------------------

/// Payloads captured from a live PN7150 on an i.MX6 MDB talking to a
/// battery pack's NTAG, logged as "NCI RX" with the 3-byte DATA header
/// stripped.
const RX_STATUS0: &str = "a0c7d8ff021c2c35e88000001e1e640000";
/// The same block on a pack whose voltage low byte is 0x03. Synthetic, but
/// only in that one byte, exercising a payload starting with the NAK code 0x03.
const RX_STATUS0_VOLTAGE_ENDS_IN_03: &str = "03c7d8ff021c2c35e88000001e1e640000";
/// The NTAG refusing a read because the i²c side holds the arbiter.
const RX_ARBITER_BUSY: &str = "0300";
/// A T2T WRITE acknowledged.
const RX_WRITE_ACK: &str = "0a00";

#[test]
fn t2t_read_payload_returns_data() {
    let got = parse_t2t_read_payload(&unhex(RX_STATUS0)).expect("read");
    assert_eq!(got.len(), T2T_READ_DATA_LEN);
    // The trailing status byte must not be handed to the caller.
    let voltage = u32::from(got[0]) | u32::from(got[1]) << 8;
    assert_eq!(voltage, 51104);
}

/// A data byte that happens to equal the arbiter NAK code must not be
/// mistaken for a NAK. This is the regression: 1 in 256 pack voltages ends
/// in 0x03, and those status reads were all discarded as "NTAG arbiter
/// busy".
#[test]
fn t2t_read_payload_accepts_data_starting_with_nak_code() {
    let got = parse_t2t_read_payload(&unhex(RX_STATUS0_VOLTAGE_ENDS_IN_03)).expect("read");
    let voltage = u32::from(got[0]) | u32::from(got[1]) << 8;
    assert_eq!(voltage, 50947);
}

#[test]
fn t2t_read_payload_detects_arbiter_busy() {
    assert_eq!(
        parse_t2t_read_payload(&unhex(RX_ARBITER_BUSY)),
        Err(Error::ArbiterBusy)
    );
}

#[test]
fn t2t_read_payload_rejects_short_and_unexpected() {
    for payload in [RX_WRITE_ACK, "", "a0c7d8ff021c2c35"] {
        assert!(
            parse_t2t_read_payload(&unhex(payload)).is_err(),
            "accepted {payload:?}"
        );
    }
}

#[test]
fn t2t_read_payload_rejects_non_zero_status() {
    let mut payload = unhex(RX_STATUS0);
    payload[T2T_READ_DATA_LEN] = 0x03;
    assert!(parse_t2t_read_payload(&payload).is_err());
}

#[test]
fn t2t_read_payload_copies_out() {
    let mut payload = unhex(RX_STATUS0);
    let got = parse_t2t_read_payload(&payload).expect("read");
    payload[0] ^= 0xFF;
    assert_ne!(got[0], payload[0]);
}

#[test]
fn parse_rf_discover_tag_extracts_uid() {
    let mut frame = vec![
        0x61,
        0x03,
        0x0c,
        0x01,
        RF_PROTOCOL_T2T,
        0x00,
        0x00,
        0x00,
        0x00,
        0x04,
        0x11,
        0x22,
        0x33,
        0x44,
        0x00,
    ];
    let tag = parse_rf_discover_tag(&frame).expect("tag");
    assert_eq!(tag.protocol, Protocol::T2T);
    assert_eq!(tag.id, vec![0x11, 0x22, 0x33, 0x44]);
    // UID must not alias the receive frame.
    frame[10] = 0xff;
    assert_eq!(tag.id[0], 0x11);
}

#[test]
fn parse_rf_discover_tag_rejects_invalid_uid_length() {
    let frame = vec![
        0x61,
        0x03,
        0x09,
        0x01,
        RF_PROTOCOL_T2T,
        0x00,
        0x00,
        0x00,
        0x00,
        0x04,
        0x11,
        0x22,
    ];
    let mut zero_uid = frame.clone();
    zero_uid[9] = 0;
    let mut bad_frame_length = frame.clone();
    bad_frame_length[2] = 0x08;
    let mut oversized_uid = frame[..9].to_vec();
    oversized_uid.extend_from_slice(&[0x0b, 0x00]);
    oversized_uid[2] = 0x08;
    for (name, input) in [
        ("missing UID length", frame[..9].to_vec()),
        ("truncated UID", frame.clone()),
        ("zero UID", zero_uid),
        ("oversized UID", oversized_uid),
        ("inconsistent length", bad_frame_length),
    ] {
        assert!(parse_rf_discover_tag(&input).is_err(), "{name} accepted");
    }
}

#[test]
fn classify_rf_deactivate_response_states() {
    // success awaits the notification; semantic error means already idle;
    // any other status is rejected.
    assert_eq!(
        classify_rf_deactivate_response(&Response {
            status: STATUS_OK,
            payload: vec![]
        }),
        Ok(true)
    );
    assert_eq!(
        classify_rf_deactivate_response(&Response {
            status: STATUS_SEMANTIC_ERROR,
            payload: vec![]
        }),
        Ok(false)
    );
    assert_eq!(
        classify_rf_deactivate_response(&Response {
            status: 0x01,
            payload: vec![]
        }),
        Err(Error::Hal)
    );
}

// -- wire fixtures: every command the HAL can put on the wire ----------
//
// Pin exact NCI byte encodings for every command builder.

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn wire_core_and_rf_commands() {
    assert_eq!(hex(&build_core_reset()), "20000101");
    assert_eq!(hex(&build_core_init()), "200100");
    assert_eq!(hex(&build_rf_discover_cmd()), "210303010001");
    assert_eq!(hex(&build_rf_discover_map_cmd()), "21000702020101040102");
    assert_eq!(hex(&build_rf_deactivate_cmd()), "21060100");
    assert_eq!(hex(&build_rf_deactivate_sleep_cmd()), "21060101");
    assert_eq!(
        hex(&build_rf_discover_select_cmd(
            0,
            RF_PROTOCOL_T2T,
            RF_INTERFACE_FRAME
        )),
        "210403010201"
    );
    assert_eq!(
        hex(&build_rf_discover_select_cmd(
            1,
            RF_PROTOCOL_ISODEP,
            RF_INTERFACE_ISODEP
        )),
        "210403020402"
    );
}

#[test]
fn wire_total_duration_is_five_byte_payload() {
    // TOTAL_DURATION uses a ONE-byte parameter ID and sizes the payload
    // at 5 (num + id + len + 2 value bytes). 2750 ms = 0x0ABE.
    assert_eq!(hex(&build_set_total_duration_cmd(2750)), "200205010002be0a");
    assert_eq!(hex(&build_set_total_duration_cmd(100)), "2002050100026400");
}

#[test]
fn wire_config_and_transition_commands() {
    assert_eq!(
        hex(&build_set_config_cmd(0xA003, &[0x08])),
        "20020501a0030108"
    );
    assert_eq!(
        hex(&build_set_config_cmd(0xA00E, &[0x02, 0x09, 0x00])),
        "20020701a00e03020900"
    );
    assert_eq!(hex(&build_core_get_config_cmd(0xA003)), "20030301a003");
    assert_eq!(hex(&build_rf_get_transition_cmd(0x06, 0x44)), "2f14020644");

    let table = build_rf_transitions_cmd();
    // 4 header/count bytes + 19 entries (5 bytes each) + 67 value bytes.
    assert_eq!(table.len(), 166);
    assert_eq!(&table[..4], &[0x20, 0x02, 0xA3, 0x13]);
    assert_eq!(
        hex(&table[4..13]),
        "a00d0604359001f401" // first entry: id 0x04, offset 0x35
    );
    assert_eq!(
        hex(&table[table.len() - 9..]),
        "a00d060a3386800070" // last entry: id 0x0a, offset 0x33
    );
}

#[test]
fn wire_data_and_t2t_commands() {
    assert_eq!(hex(&build_data_packet(&[0x30, 0x05])), "0000023005");
    assert_eq!(hex(&build_t2t_read_cmd(20)), "3005"); // block 5
    assert_eq!(hex(&build_t2t_read_cmd(0)), "3000");
    // A WRITE is always a fixed six-byte command: short data is zero-padded
    // and long data is truncated to 4 bytes.
    assert_eq!(hex(&build_t2t_write_cmd(20, &[1, 2, 3, 4])), "a20501020304");
    assert_eq!(hex(&build_t2t_write_cmd(20, &[1, 2])), "a20501020000");
    assert_eq!(
        hex(&build_t2t_write_cmd(20, &[1, 2, 3, 4, 5, 6])),
        "a20501020304"
    );
}

#[test]
fn parse_response_splits_status_and_payload() {
    // Response: MT=2 => 0x40; first payload byte is the status.
    let resp = parse_response(&[0x40, 0x02, 0x02, 0x00, 0xAA]).expect("response");
    assert_eq!(resp.status, 0x00);
    assert_eq!(resp.payload, vec![0xAA]);
    // Notification: MT=3 => 0x60; no status byte.
    let ntf = parse_response(&[0x60, 0x03, 0x01, 0x00]).expect("notification");
    assert_eq!(ntf.status, STATUS_OK);
    assert_eq!(ntf.payload, vec![0x00]);
    // Truncated / zero-length response payloads are rejected.
    assert!(parse_response(&[0x40, 0x02, 0x01]).is_err());
    assert!(parse_response(&[0x40, 0x02, 0x00]).is_err());
}

/// Malformed headers/responses/activation frames are reported as transient so
/// callers retry without reinitialising the reader; invalid RF discovery or
/// Type 2 Tag read payloads stay HAL failures.
#[test]
fn framing_errors_keep_expected_classes() {
    assert_eq!(parse_header(&[0x40, 0x02]), Err(Error::Transient));
    assert_eq!(parse_response(&[0x40, 0x02, 0x01]), Err(Error::Transient));
    assert_eq!(parse_response(&[0x40, 0x02, 0x00]), Err(Error::Transient));
    assert_eq!(
        parse_rf_intf_activated_ntf(&[0x60, 0x05, 0x01]),
        Err(Error::Transient)
    );
    assert_eq!(
        parse_rf_discover_tag(&[0x61, 0x03, 0x02, 0x00, 0x00]),
        Err(Error::Hal)
    );
    assert_eq!(
        parse_t2t_read_payload(&[0x02, 0x00]),
        Err(Error::Hal),
        "a tag refusal must be classified as Error::Hal"
    );
}

#[test]
fn parse_rf_intf_activated_ntf_validates_uid_bounds() {
    // Valid 4-byte NFC-A UID (SENS_RES = 2, NFCID1 len = 1, UID = 4, SEL_RES len = 1 => tech_params_len = 8).
    let valid = vec![
        0x61,
        0x05,
        0x10,
        0x01,
        RF_INTERFACE_FRAME,
        RF_PROTOCOL_T2T,
        RF_TECH_NFCA_PASSIVE_POLL,
        0xFF,
        0x01,
        0x08, // tech_params_len
        0x44,
        0x00, // SENS_RES
        0x04, // nfcid1_len
        0x11,
        0x22,
        0x33,
        0x44,
        0x00, // trailing tech param byte
    ];
    let tag = parse_rf_intf_activated_ntf(&valid).expect("valid activation");
    assert_eq!(tag.protocol, Protocol::T2T);
    assert_eq!(tag.id, vec![0x11, 0x22, 0x33, 0x44]);

    // Empty UID (nfcid1_len == 0).
    let mut empty_uid = valid.clone();
    empty_uid[12] = 0;
    assert_eq!(
        parse_rf_intf_activated_ntf(&empty_uid),
        Err(Error::Transient)
    );

    // Oversized UID (nfcid1_len > MAX_UID_SIZE).
    let mut oversized_uid = vec![
        0x61,
        0x05,
        0x16,
        0x01,
        RF_INTERFACE_ISODEP,
        RF_PROTOCOL_ISODEP,
        RF_TECH_NFCA_PASSIVE_POLL,
        0xFF,
        0x01,
        14, // tech_params_len = 3 + 11
        0x44,
        0x00,
        (MAX_UID_SIZE + 1) as u8,
    ];
    oversized_uid.extend_from_slice(&[0xAA; MAX_UID_SIZE + 1]);
    assert_eq!(
        parse_rf_intf_activated_ntf(&oversized_uid),
        Err(Error::Transient)
    );

    // Out of tech_params_len bounds (3 + nfcid1_len > tech_params_len), even
    // when the overall packet has trailing bytes past tech_params.
    let mut past_tech_params = valid.clone();
    past_tech_params[9] = 6; // tech_params_len = 6, but 3 + 4 = 7 > 6
    assert_eq!(
        parse_rf_intf_activated_ntf(&past_tech_params),
        Err(Error::Transient)
    );
}

#[test]
fn init_tables_have_expected_entries() {
    assert_eq!(RF_TRANSITIONS.len(), 19);
    assert_eq!(INIT_PARAMS.len(), 3);
    assert_eq!(INIT_PARAMS[0].id, 0xA003);
    assert_eq!(INIT_PARAMS[1].id, 0xA00E);
    assert_eq!(INIT_PARAMS[2].id, 0xA040);
}
