use super::*;

fn constant_question() -> Vec<u8> {
    let mut q = Vec::new();
    for label in PROBE_NAME.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]);
    q
}

#[test]
fn dns_builds_an_exact_a_query() {
    let q = build_query(0x1234, PROBE_NAME, TYPE_A).unwrap();
    let mut want = vec![
        0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    want.extend_from_slice(&constant_question());
    assert_eq!(q, want);
}

#[test]
fn dns_ids_advance() {
    assert_ne!(new_id(), new_id());
}

#[test]
fn dns_rejects_an_empty_or_overlong_label() {
    assert_eq!(
        build_query(0, "a..b", TYPE_A).unwrap_err(),
        "invalid dns label \"\""
    );
    let long = "x".repeat(64);
    assert_eq!(
        build_query(0, &long, TYPE_A).unwrap_err(),
        format!("invalid dns label {long:?}")
    );
}

#[test]
fn dns_with_default_port_keeps_an_existing_port() {
    assert_eq!(with_default_port("1.1.1.1:5353"), "1.1.1.1:5353");
    assert_eq!(with_default_port("[2001:db8::1]:53"), "[2001:db8::1]:53");
}

#[test]
fn dns_with_default_port_adds_53() {
    assert_eq!(with_default_port("1.1.1.1"), "1.1.1.1:53");
    assert_eq!(with_default_port("2001:db8::1"), "[2001:db8::1]:53");
    assert_eq!(with_default_port("resolver.example"), "resolver.example:53");
}
