use super::*;

#[test]
fn round_trips_a_wire_frame() {
    let src = "{\"type\":\"command\",\"request_id\":\"r1\",\"params\":{\"duration\":1500}}";
    let v = parse(src).expect("parse");
    assert_eq!(v.get("type").and_then(Json::as_str), Some("command"));
    assert_eq!(v.to_string(), src);
}

#[test]
fn escapes_control_characters_and_reads_them_back() {
    let v = Json::obj().set("s", Json::str("a\"b\\c\nd\te"));
    let text = v.to_string();
    assert_eq!(parse(&text).expect("parse"), v);
}

#[test]
fn handles_nesting_and_unicode() {
    let v = parse("{\"a\":[1,true,null,\"ü\"],\"b\":{\"c\":-2.5}}").expect("parse");
    assert_eq!(
        v.get("b").and_then(|b| b.get("c")).and_then(Json::as_f64),
        Some(-2.5)
    );
    let arr = v.get("a").and_then(Json::as_array).expect("array");
    assert_eq!(arr[3].as_str(), Some("ü"));
}

#[test]
fn rejects_malformed_input() {
    assert!(parse("{\"a\":}").is_err());
    assert!(parse("[1,2").is_err());
    assert!(parse("{} trailing").is_err());
    for input in [
        r#"{"value":01}"#,
        r#"{"value":"\q"}"#,
        r#"{"value":"\ud800"}"#,
    ] {
        assert!(parse(input).is_err(), "accepted {input}");
    }
}

#[test]
fn decodes_unicode_without_losing_large_integer_ids() {
    let value = parse(r#"{"name":"Straße \ud83d\udef5","id":9007199254740993}"#).unwrap();
    assert_eq!(value["name"], "Straße 🛵");
    assert_eq!(value["id"].as_u64(), Some(9007199254740993));
    assert_eq!(parse(&value.to_string()).unwrap(), value);
}

#[test]
fn set_replaces_a_key_in_place() {
    let v = Json::obj()
        .set("a", Json::str("1"))
        .set("b", Json::str("2"))
        .set("a", Json::str("3"));
    assert_eq!(v.to_string(), "{\"a\":\"3\",\"b\":\"2\"}");
}
