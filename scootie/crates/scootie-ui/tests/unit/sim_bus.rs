use super::*;
use crate::sim::Op;
use scootie_bus::broker::Val;

#[test]
fn rejects_invalid_controls_before_writing_bus_state() {
    for line in [
        "preset typo",
        "speed -1",
        "battery 2 50",
        "battery 0 101",
        "battery-present 0 2",
        "blinker typo",
        "autodrive NaN",
        "autodrive 101",
        "temp inf",
        "total -1",
        "total NaN",
        "power 9223372036854775807",
        "gps 91 0",
        "roadmode typo",
        "route typo",
    ] {
        assert!(parse(line).is_err(), "accepted {line}");
    }
}

#[test]
fn road_names_keep_spaces_and_gps_controls_are_implemented() {
    let Command::Ops(sim) = parse("road Unter den Linden").unwrap() else {
        panic!()
    };
    assert!(
        matches!(&sim.ops()[0], Op::Push(StateKey::Navigation, fields)
            if fields == &vec![("road-name".into(), Val::Text("Unter den Linden".into()))])
    );
    assert!(matches!(
        parse("gps 52.52 13.405 5").unwrap(),
        Command::Ops(_)
    ));
    assert!(matches!(parse("gps-clear").unwrap(), Command::Ops(_)));
}
