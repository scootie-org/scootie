use super::*;

fn status<'a>(quality: &'a Quality, location: &'a Location) -> Status<'a> {
    Status {
        state: State::FixEstablished,
        fix: FixMode::ThreeD,
        active: true,
        connected: true,
        quality,
        location,
        updated_ms: 1_800_000_000_000,
    }
}

fn fixed_quality() -> Quality {
    Quality {
        snr: 31.5,
        hdop: 0.9,
        vdop: 1.4,
        pdop: 1.7,
        eph: 4.2,
        eps: 0.35,
        ept: 0.005,
        satellites_used: 9,
        satellites_visible: 13,
    }
}

fn fixed_location() -> Location {
    Location {
        latitude: 52.520008,
        longitude: 13.404954,
        altitude: 34.5,
        speed: 3.0,
        course: 182.25,
        timestamp_ms: Some(1_800_000_000_000),
    }
}

#[test]
fn wire_strings_match_the_catalogue() {
    assert_eq!(State::Off.as_str(), "off");
    assert_eq!(State::Searching.as_str(), "searching");
    assert_eq!(State::FixEstablished.as_str(), "fix-established");
    assert_eq!(State::Error.as_str(), "error");
    assert_eq!(FixMode::None.as_str(), "none");
    assert_eq!(FixMode::TwoD.as_str(), "2d");
    assert_eq!(FixMode::ThreeD.as_str(), "3d");
}

#[test]
fn describe_has_exactly_the_contract_fields() {
    let (q, loc) = (fixed_quality(), fixed_location());
    let fields = describe(&status(&q, &loc));
    let keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "state",
            "fix",
            "active",
            "connected",
            "snr",
            "hdop",
            "vdop",
            "pdop",
            "eph",
            "eps",
            "ept",
            "satellites-used",
            "satellites-visible",
            "latitude",
            "longitude",
            "altitude",
            "speed",
            "course",
            "timestamp",
            "updated",
        ]
    );
}

#[test]
fn describe_values_and_speed_conversion() {
    let (q, loc) = (fixed_quality(), fixed_location());
    let fields = describe(&status(&q, &loc));
    let get = |k: &str| fields.iter().find(|(f, _)| f == k).unwrap().1.clone();
    assert_eq!(get("state"), Val::Text("fix-established".into()));
    assert_eq!(get("fix"), Val::Text("3d".into()));
    assert_eq!(get("active"), Val::Bool(true));
    assert_eq!(get("snr"), Val::Float(31.5));
    assert_eq!(get("satellites-used"), Val::Int(9));
    assert_eq!(get("satellites-visible"), Val::Int(13));
    assert_eq!(get("latitude"), Val::Text("52.520008".into()));
    assert_eq!(get("longitude"), Val::Text("13.404954".into()));
    assert_eq!(get("altitude"), Val::Text("34.500000".into()));
    // 3 m/s → 10.8 km/h
    assert_eq!(get("speed"), Val::Text("10.800000".into()));
    assert_eq!(get("course"), Val::Text("182.250000".into()));
    assert_eq!(
        get("timestamp"),
        Val::Text("2027-01-15T08:00:00.000Z".into())
    );
    assert_eq!(get("updated"), Val::Text("2027-01-15T08:00:00.000Z".into()));
}

#[test]
fn searching_zeroes_eph_ept_and_keeps_last_position() {
    let q = fixed_quality();
    let loc = fixed_location();
    let mut st = status(&q, &loc);
    st.state = State::Searching;
    st.fix = FixMode::None;
    st.active = false;
    let fields = describe(&st);
    let get = |k: &str| fields.iter().find(|(f, _)| f == k).unwrap().1.clone();
    assert_eq!(get("eph"), Val::Float(0.0));
    assert_eq!(get("eps"), Val::Float(0.0));
    assert_eq!(get("ept"), Val::Float(0.0));
    assert_eq!(get("fix"), Val::Text("none".into()));
    assert_eq!(get("active"), Val::Bool(false));
    // Position and its timestamp are the last known fix.
    assert_eq!(get("latitude"), Val::Text("52.520008".into()));
    assert_eq!(
        get("timestamp"),
        Val::Text("2027-01-15T08:00:00.000Z".into())
    );
}

#[test]
fn no_timestamp_publishes_an_empty_string() {
    let (q, mut loc) = (fixed_quality(), fixed_location());
    loc.timestamp_ms = None;
    let fields = describe(&status(&q, &loc));
    let ts = fields.iter().find(|(f, _)| f == "timestamp").unwrap();
    assert_eq!(ts.1, Val::Text(String::new()));
}

#[test]
fn snapshot_is_the_same_payload_as_json() {
    let (q, loc) = (fixed_quality(), fixed_location());
    let json: Json = serde_json::from_str(&snapshot_json(&status(&q, &loc))).unwrap();
    let fields = describe(&status(&q, &loc));
    let obj = json.as_object().unwrap();
    assert_eq!(obj.len(), fields.len());
    for (k, v) in fields {
        let want = match v {
            Val::Text(t) => Json::String(t),
            Val::Int(i) => json!(i),
            Val::Float(f) => json!(f),
            Val::Bool(b) => json!(b),
            Val::Absent => Json::Null,
        };
        assert_eq!(obj.get(&k), Some(&want), "{k}");
    }
    assert_eq!(obj["speed"], json!("10.800000"));
    assert_eq!(obj["state"], json!("fix-established"));
    assert_eq!(obj["active"], json!(true));
}
