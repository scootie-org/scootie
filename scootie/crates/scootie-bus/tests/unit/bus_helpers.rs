//! Shared bus helpers: the `Val` rendering (and the field accessors built on
//! the same mapping) and the `--socket` argument lookup.
use super::{socket_arg, DEFAULT_SETTINGS_FILE};
use crate::broker::{field_bool, field_text, field_u64, Hash, Val};

/// Every variant renders to its canonical string representation.
#[test]
fn val_display_matches_expected_strings() {
    let cases = [
        (Val::Absent, ""),
        (Val::Text("hello".to_string()), "hello"),
        (Val::Text(String::new()), ""),
        (Val::Int(-7), "-7"),
        (Val::Int(0), "0"),
        (Val::Bool(true), "true"),
        (Val::Bool(false), "false"),
        (Val::Float(1.5), "1.5"),
        (Val::Float(0.0), "0"),
    ];
    for (val, expected) in cases {
        assert_eq!(val.to_string(), expected, "{val:?}");
        // `format!` and `to_string` must agree: call sites use both.
        assert_eq!(format!("{val}"), expected, "{val:?}");
    }
}

#[test]
fn field_u64_accepts_int_decimal_text_and_bool() {
    let mut h = Hash::new();
    h.insert("int".into(), Val::Int(42));
    h.insert("zero".into(), Val::Int(0));
    h.insert("neg".into(), Val::Int(-1));
    h.insert("min".into(), Val::Int(i64::MIN));
    h.insert("text".into(), Val::Text("43".into()));
    h.insert("bad".into(), Val::Text("nope".into()));
    h.insert("bool".into(), Val::Bool(true));
    h.insert("float".into(), Val::Float(4.5));
    h.insert("absent".into(), Val::Absent);

    assert_eq!(field_u64(&h, "int"), Some(42));
    assert_eq!(field_u64(&h, "zero"), Some(0));
    assert_eq!(field_u64(&h, "neg"), None);
    assert_eq!(field_u64(&h, "min"), None);
    assert_eq!(field_u64(&h, "text"), Some(43));
    assert_eq!(field_u64(&h, "bad"), None);
    assert_eq!(field_u64(&h, "bool"), Some(1));
    assert_eq!(field_u64(&h, "float"), None);
    assert_eq!(field_u64(&h, "absent"), None);
    assert_eq!(field_u64(&h, "missing"), None);
}

#[test]
fn field_bool_accepts_bool_and_text_literals_only() {
    let mut h = Hash::new();
    h.insert("true".into(), Val::Bool(true));
    h.insert("false".into(), Val::Bool(false));
    h.insert("t".into(), Val::Text("true".into()));
    h.insert("f".into(), Val::Text("false".into()));
    h.insert("yes".into(), Val::Text("yes".into()));
    h.insert("one".into(), Val::Int(1));
    h.insert("absent".into(), Val::Absent);

    assert_eq!(field_bool(&h, "true"), Some(true));
    assert_eq!(field_bool(&h, "false"), Some(false));
    assert_eq!(field_bool(&h, "t"), Some(true));
    assert_eq!(field_bool(&h, "f"), Some(false));
    assert_eq!(field_bool(&h, "yes"), None);
    assert_eq!(field_bool(&h, "one"), None);
    assert_eq!(field_bool(&h, "absent"), None);
    assert_eq!(field_bool(&h, "missing"), None);
}

#[test]
fn field_text_renders_text_int_and_bool() {
    let mut h = Hash::new();
    h.insert("text".into(), Val::Text("closed".into()));
    h.insert("empty".into(), Val::Text(String::new()));
    h.insert("int".into(), Val::Int(-3));
    h.insert("bool".into(), Val::Bool(false));
    h.insert("float".into(), Val::Float(2.5));
    h.insert("absent".into(), Val::Absent);

    assert_eq!(field_text(&h, "text").as_deref(), Some("closed"));
    assert_eq!(field_text(&h, "empty").as_deref(), Some(""));
    assert_eq!(field_text(&h, "int").as_deref(), Some("-3"));
    assert_eq!(field_text(&h, "bool").as_deref(), Some("false"));
    assert_eq!(field_text(&h, "float").as_deref(), Some("2.5"));
    assert_eq!(field_text(&h, "absent"), None);
    assert_eq!(field_text(&h, "missing"), None);
}

#[test]
fn root_helpers_inhibitor_who_and_canonical_uuid() {
    use super::{inhibitor_who, is_canonical_uuid};

    assert_eq!(inhibitor_who("install:dbc:block"), "install:dbc");
    assert_eq!(inhibitor_who("install:dbc:delay"), "install:dbc");
    assert_eq!(inhibitor_who("install:dbc:suspend-only"), "install:dbc");
    assert_eq!(inhibitor_who("install:dbc"), "install:dbc");
    assert_eq!(inhibitor_who("a:b:unknown"), "a:b:unknown");

    assert!(is_canonical_uuid("04a1b2c3-0000-4000-8000-000000000000"));
    assert!(is_canonical_uuid("04A1B2C3-0000-4000-8000-000000000000"));
    assert!(!is_canonical_uuid("not-a-uuid"));
    assert!(!is_canonical_uuid("04a1b2c3-0000-4000-8000-00000000000g"));
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_arg_finds_the_first_pair_anywhere() {
    assert_eq!(
        socket_arg(&argv(&["--socket", "/tmp/bus.sock"])),
        Some("/tmp/bus.sock")
    );
    assert_eq!(
        socket_arg(&argv(&[
            "scootie-ecu",
            "--socket",
            "/tmp/bus.sock",
            "--can-device",
            "can0"
        ])),
        Some("/tmp/bus.sock")
    );
    assert_eq!(
        socket_arg(&argv(&[
            "--can-device",
            "can0",
            "--socket",
            "/tmp/later.sock"
        ])),
        Some("/tmp/later.sock")
    );
    // Two occurrences: the first wins, as the hand-written loops always did.
    assert_eq!(
        socket_arg(&argv(&[
            "--socket",
            "/tmp/a.sock",
            "--socket",
            "/tmp/b.sock"
        ])),
        Some("/tmp/a.sock")
    );
}

#[test]
fn socket_arg_needs_a_value_and_an_exact_flag() {
    assert_eq!(socket_arg(&argv(&[])), None);
    assert_eq!(socket_arg(&argv(&["--socket"])), None);
    assert_eq!(socket_arg(&argv(&["--socket=", "/tmp/bus.sock"])), None);
    assert_eq!(socket_arg(&argv(&["--sockets", "/tmp/bus.sock"])), None);
    assert_eq!(
        socket_arg(&argv(&[
            "--bridge-listen",
            "127.0.0.1:1",
            "--settings-file",
            DEFAULT_SETTINGS_FILE
        ])),
        None
    );
}
