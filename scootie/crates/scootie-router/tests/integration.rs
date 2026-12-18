use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use scootie_router::costing::{CostModel, CostingOptions};
use scootie_router::engine::{ApiError, Engine};
use scootie_router::geo;
use scootie_router::graph::{Graph, SnapCandidate};
use scootie_router::search;
use scootie_router::server;
use scootie_router_format::pack3;
use scootie_router_format::*;
use serde_json::{json, Value};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("scootie-router-test-{label}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone)]
struct EdgeSpec {
    key: u64,
    from: u64,
    to: u64,
    way_id: u64,
    name_key: u64,
    ref_key: u64,
    geom_key: u64,
    speed_kph: u16,
    speed_limit_kph: u8,
    length_m: u32,
    grade_index: u8,
    road_class: u8,
    use_type: u8,
    surface: u8,
    density: u8,
    flags: u32,
    geom_reversed: bool,
    access_forward: u16,
    access_reverse: u16,
    points: Option<Vec<Point>>,
    names: Vec<EdgeNameRef>,
}

impl EdgeSpec {
    fn new(key: u64, from: u64, to: u64, name_key: u64, length_m: u32) -> Self {
        Self {
            key,
            from,
            to,
            way_id: key,
            name_key,
            ref_key: 0,
            geom_key: 0,
            speed_kph: 30,
            speed_limit_kph: 50,
            length_m,
            grade_index: FLAT_GRADE_INDEX,
            road_class: road_class::RESIDENTIAL,
            use_type: use_type::ROAD,
            surface: surface::PAVED_SMOOTH,
            density: 0,
            flags: 0,
            geom_reversed: false,
            access_forward: (1 << 9) | 1,
            access_reverse: (1 << 9) | 1,
            points: None,
            names: Vec::new(),
        }
    }
}

struct PackBuilder {
    names: BTreeMap<u64, String>,
    nodes: BTreeMap<u64, NodeRecord>,
    edges: Vec<EdgeRecord>,
    geometries: BTreeMap<u64, Vec<Point>>,
    turns: Vec<(u64, u64, u64, TurnCell)>,
    restrictions: Vec<ViaRestrictionRecord>,
    next_restriction_key: u64,
}

impl PackBuilder {
    fn new() -> Self {
        Self {
            names: BTreeMap::new(),
            nodes: BTreeMap::new(),
            edges: Vec::new(),
            geometries: BTreeMap::new(),
            turns: Vec::new(),
            restrictions: Vec::new(),
            next_restriction_key: 900_000,
        }
    }

    fn add_name(&mut self, key: u64, text: &str) {
        self.names.insert(key, text.to_string());
    }

    fn add_node(&mut self, key: u64, lat: f64, lon: f64) -> u64 {
        let mut node = NodeRecord::new(key, (lat * 1e7).round() as i32, (lon * 1e7).round() as i32);
        node.flags = node_flags::DRIVE_ON_RIGHT;
        self.nodes.insert(key, node);
        key
    }

    fn add_edge(&mut self, mut spec: EdgeSpec) {
        if spec.geom_key == 0 {
            spec.geom_key = 2_000_000 + spec.key;
        }
        let from_node = self.nodes.get(&spec.from).expect("from node").clone();
        let to_node = self.nodes.get(&spec.to).expect("to node").clone();
        let points = spec.points.clone().unwrap_or_else(|| {
            vec![
                Point::new(from_node.lat_e7, from_node.lon_e7),
                Point::new(to_node.lat_e7, to_node.lon_e7),
            ]
        });
        self.geometries.entry(spec.geom_key).or_insert(points);
        let edge = EdgeRecord {
            key: spec.key,
            from: spec.from,
            to: spec.to,
            way_id: spec.way_id,
            llindex: spec.way_id as u32,
            name_key: spec.name_key,
            ref_key: spec.ref_key,
            names: spec.names,
            lane_count: 0,
            name_consistency: 0,
            geom_key: spec.geom_key,
            speed_kph: spec.speed_kph,
            speed_limit_kph: spec.speed_limit_kph,
            length_m: spec.length_m,
            grade_index: spec.grade_index,
            road_class: spec.road_class,
            use_type: spec.use_type,
            surface: spec.surface,
            density: spec.density,
            flags: spec.flags,
            access_forward: spec.access_forward,
            access_reverse: spec.access_reverse,
            geom_reversed: spec.geom_reversed,
        };
        self.edges.push(edge);
        self.nodes
            .get_mut(&spec.from)
            .unwrap()
            .outgoing
            .push(spec.key);
        self.nodes
            .get_mut(&spec.to)
            .unwrap()
            .incoming
            .push(spec.key);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_two_way(
        &mut self,
        forward_key: u64,
        reverse_key: u64,
        a: u64,
        b: u64,
        name_key: u64,
        length_m: u32,
        speed_limit: u8,
    ) {
        let mut forward = EdgeSpec::new(forward_key, a, b, name_key, length_m);
        forward.speed_limit_kph = speed_limit;
        self.add_edge(forward);
        let mut reverse = EdgeSpec::new(reverse_key, b, a, name_key, length_m);
        reverse.way_id = forward_key;
        reverse.speed_limit_kph = speed_limit;
        reverse.geom_key = 2_000_000 + forward_key;
        reverse.geom_reversed = true;
        self.add_edge(reverse);
    }

    fn set_turn(&mut self, node: u64, in_edge: u64, out_edge: u64, cell: TurnCell) {
        self.turns.push((node, in_edge, out_edge, cell));
    }

    fn add_restriction(
        &mut self,
        kind: u8,
        from_edges: &[u64],
        via_edges: &[u64],
        to_edges: &[u64],
    ) {
        let key = self.next_restriction_key;
        self.next_restriction_key += 1;
        self.restrictions.push(ViaRestrictionRecord {
            key,
            kind,
            from_edges: from_edges.to_vec(),
            via_edges: via_edges.to_vec(),
            to_edges: to_edges.to_vec(),
        });
    }

    fn build_records(mut self) -> Vec<RawRecord> {
        for node in self.nodes.values_mut() {
            node.resize_turns();
        }
        for (node_key, in_key, out_key, cell) in &self.turns {
            let node = self.nodes.get_mut(node_key).expect("turn node");
            let in_pos = node
                .incoming
                .iter()
                .position(|k| k == in_key)
                .expect("in edge position");
            let out_pos = node
                .outgoing
                .iter()
                .position(|k| k == out_key)
                .expect("out edge position");
            node.set_turn(in_pos, out_pos, *cell);
        }

        let mut records = Vec::new();
        for (key, text) in &self.names {
            records.push(NameRecord { text: text.clone() }.raw(*key));
        }
        for node in self.nodes.values() {
            records.push(node.raw());
        }
        for edge in &self.edges {
            records.push(edge.raw());
        }
        for (key, points) in &self.geometries {
            records.push(
                GeometryRecord {
                    points: points.clone(),
                }
                .raw(*key),
            );
        }
        for restriction in &self.restrictions {
            records.push(restriction.raw());
        }

        let mut cells: HashMap<(i32, i32), Vec<u64>> = HashMap::new();
        for edge in &self.edges {
            if let Some(points) = self.geometries.get(&edge.geom_key) {
                for p in points {
                    cells
                        .entry(spatial_cell(p.lat_e7, p.lon_e7))
                        .or_default()
                        .push(edge.key);
                }
                for pair in points.windows(2) {
                    let (lat1, lon1) = spatial_cell(pair[0].lat_e7, pair[0].lon_e7);
                    let (lat2, lon2) = spatial_cell(pair[1].lat_e7, pair[1].lon_e7);
                    for latc in lat1.min(lat2)..=lat1.max(lat2) {
                        for lonc in lon1.min(lon2)..=lon1.max(lon2) {
                            cells.entry((latc, lonc)).or_default().push(edge.key);
                        }
                    }
                }
            }
        }
        for ((latc, lonc), mut keys) in cells {
            keys.sort_unstable();
            keys.dedup();
            records.push(
                SpatialRecord {
                    key: spatial_key(latc, lonc),
                    edges: keys,
                }
                .raw(),
            );
        }
        records.sort_by_key(record_order);
        records
    }
}

fn write_engine_pack(dir: &Path, name: &str, records: &[RawRecord]) -> PathBuf {
    let path = dir.join(name);
    write_base_pack(&path, records).expect("write base pack");
    path
}

fn write_engine_pack3(dir: &Path, name: &str, records: &[RawRecord]) -> (PathBuf, PackSummary) {
    let path = dir.join(name);
    let encoded = pack3::encode_pack3(records).expect("encode pack3");
    let summary = encoded.summary.clone();
    pack3::write_pack3_file(&path, &encoded.chunks).expect("write pack3");
    (path, summary)
}

fn write_engine_row_pack(dir: &Path, name: &str, records: &[RawRecord]) -> (PathBuf, PackSummary) {
    let path = dir.join(name);
    let summary =
        scootie_router_format::row::write_row_pack(&path, records).expect("write row pack");
    (path, summary)
}

fn firmware_decode_polyline6(encoded: &str) -> Vec<(f64, f64)> {
    fn decode_varint(bytes: &[u8], index: &mut usize) -> Option<i64> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        loop {
            if *index >= bytes.len() {
                return None;
            }
            let raw = bytes[*index];
            *index += 1;
            if raw < 63 {
                return None;
            }
            let b = (raw - 63) as u64;
            if shift >= 64 {
                return None;
            }
            result |= (b & 0x1F) << shift;
            shift += 5;
            if b < 0x20 {
                break;
            }
        }
        let delta = if (result & 1) != 0 {
            !((result >> 1) as i64)
        } else {
            (result >> 1) as i64
        };
        Some(delta)
    }
    let bytes = encoded.as_bytes();
    let mut points = Vec::new();
    let mut index = 0usize;
    let mut lat: i64 = 0;
    let mut lon: i64 = 0;
    while index < bytes.len() {
        let Some(d_lat) = decode_varint(bytes, &mut index) else {
            break;
        };
        let Some(d_lon) = decode_varint(bytes, &mut index) else {
            break;
        };
        lat += d_lat;
        lon += d_lon;
        points.push((lat as f64 / 1e6, lon as f64 / 1e6));
    }
    points
}

fn firmware_route_request(
    from: (f64, f64),
    to: (f64, f64),
    heading: Option<f64>,
    avoid_bad_surfaces: Option<f64>,
) -> Value {
    let mut origin = json!({
        "lat": from.0,
        "lon": from.1,
        "radius": 50
    });
    if let Some(h) = heading {
        origin["heading"] = json!(h);
        origin["heading_tolerance"] = json!(45);
    }
    let mut costing_options = json!({});
    if let Some(avoid) = avoid_bad_surfaces {
        costing_options = json!({ "avoid_bad_surfaces": avoid });
    }
    json!({
        "costing": "motor_scooter",
        "costing_options": {
            "motor_scooter": costing_options
        },
        "locations": [
            origin,
            { "lat": to.0, "lon": to.1, "radius": 150, "type": "break" }
        ],
        "units": "kilometers",
        "language": "en-US",
        "shape_format": "polyline6",
        "directions_options": {
            "units": "kilometers",
            "language": "en-US"
        },
        "some_unknown_field": { "ignored": true }
    })
}

fn firmware_locate_request(pos: (f64, f64), heading: Option<f64>, radius: f64) -> Value {
    let mut loc = json!({
        "lat": pos.0,
        "lon": pos.1,
        "radius": radius
    });
    if let Some(h) = heading {
        loc["heading"] = json!(h);
        loc["heading_tolerance"] = json!(45);
    }
    json!({
        "costing": "motor_scooter",
        "verbose": true,
        "locations": [loc],
        "unknown": 123
    })
}

fn route_leg(value: &Value) -> &Value {
    &value["trip"]["legs"][0]
}

fn assert_firmware_route_contract(value: &Value) -> Vec<(f64, f64)> {
    let leg = route_leg(value);
    let shape = leg["shape"].as_str().expect("shape string");
    let waypoints = firmware_decode_polyline6(shape);
    assert!(waypoints.len() >= 2, "decoded shape must have >= 2 points");
    let summary = &leg["summary"];
    let summary_len = summary["length"].as_f64().expect("summary length");
    let summary_time = summary["time"].as_f64().expect("summary time");
    assert!(summary_len >= 0.0);
    assert!(summary_time >= 0.0);
    let maneuvers = leg["maneuvers"].as_array().expect("maneuvers array");
    assert!(!maneuvers.is_empty());
    let mut sum_len = 0.0;
    let mut sum_time = 0.0;
    let mut last_begin = 0usize;
    for man in maneuvers {
        let code = man["type"].as_i64().expect("maneuver type");
        assert!(
            (1..=38).contains(&code),
            "maneuver code {code} outside 1..=38"
        );
        assert!(man["instruction"].as_str().is_some());
        assert!(man["street_names"].is_array());
        assert!(man["begin_street_names"].is_array());
        let begin = man["begin_shape_index"]
            .as_u64()
            .expect("begin_shape_index") as usize;
        assert!(begin < waypoints.len());
        assert!(begin >= last_begin);
        last_begin = begin;
        let len = man["length"].as_f64().expect("maneuver length");
        let time = man["time"].as_f64().expect("maneuver time");
        assert!(len >= 0.0 && time >= 0.0);
        if code == 26 {
            let exits = man["roundabout_exit_count"].as_u64().expect("exit count");
            assert!(exits >= 1);
        }
        sum_len += len;
        sum_time += time;
    }
    let first = maneuvers.first().unwrap()["type"].as_i64().unwrap();
    assert!((1..=3).contains(&first), "first maneuver must be start");
    let last = maneuvers.last().unwrap()["type"].as_i64().unwrap();
    assert!((4..=6).contains(&last), "last maneuver must be arrival");
    assert!(
        (sum_len - summary_len).abs() < 1e-5,
        "maneuver lengths {sum_len} vs summary {summary_len}"
    );
    assert!(
        (sum_time - summary_time).abs() < 1e-4,
        "maneuver times {sum_time} vs summary {summary_time}"
    );
    waypoints
}

fn assert_firmware_locate_contract(value: &Value) -> Option<(Option<String>, Option<String>)> {
    let arr = value.as_array().expect("locate response array");
    if arr.is_empty() {
        return None;
    }
    let edges = arr[0]["edges"].as_array().expect("edges array");
    let edge = edges.first()?;
    let names = edge["edge_info"]["names"].as_array().expect("names array");
    let first_name = names
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(ToString::to_string);
    let speed_limit = edge["edge"]["speed_limit"]
        .as_u64()
        .expect("speed_limit number");
    let mapped = match speed_limit {
        1..=130 => Some(speed_limit.to_string()),
        255 => Some("none".to_string()),
        _ => None,
    };
    Some((first_name, mapped))
}

fn route_engine(engine: &Engine, from: (f64, f64), to: (f64, f64)) -> Value {
    let req = firmware_route_request(from, to, None, Some(0.5));
    engine.route_json(&req).expect("route succeeds")
}

fn simple_two_way_engine() -> Engine {
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020).round() as u32;
    b.add_two_way(10, 11, a, c, 100, len, 30);
    let records = b.build_records();
    Engine::from_records(records).expect("engine")
}

#[test]
fn transition_maneuver_penalty_uses_ordered_edge_names() {
    let transition_cost = |second_has_primary_name: bool| {
        let mut b = PackBuilder::new();
        b.add_name(100, "Official Name");
        let a = b.add_node(1, 52.5200, 13.4000);
        let bn = b.add_node(2, 52.5200, 13.4020);
        let c = b.add_node(3, 52.5200, 13.4040);
        for (key, from, to, primary, ordered) in [
            (10, a, bn, false, true),
            (12, bn, a, false, true),
            (11, bn, c, second_has_primary_name, second_has_primary_name),
            (13, c, bn, second_has_primary_name, second_has_primary_name),
        ] {
            let mut spec = EdgeSpec::new(key, from, to, 0, 100);
            if primary {
                spec.name_key = 100;
            }
            if ordered {
                spec.names.push(EdgeNameRef {
                    key: 100,
                    is_route_number: false,
                });
            }
            if key >= 12 {
                spec.way_id = key - 2;
                spec.geom_key = 2_000_000 + key - 2;
                spec.geom_reversed = true;
            }
            b.add_edge(spec);
        }
        b.set_turn(2, 10, 11, TurnCell::default());
        let graph = Graph::build(b.build_records()).unwrap();
        let model = CostModel::new(CostingOptions::default());
        let from = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
        let to = graph.edges.iter().position(|e| e.key == 11).unwrap() as u32;
        let pred = &graph.edges[from as usize];
        let edge = &graph.edges[to as usize];
        let node = &graph.nodes[pred.to as usize];
        let cell = node.turn_cell(pred.to_in_idx as usize, edge.from_out_idx as usize);
        model.transition_cost(&graph, from, to, pred.to, cell).cost
    };

    assert_eq!(transition_cost(true), 0.0);
    assert_eq!(transition_cost(false), 5.0);
}

#[test]
fn transition_maneuver_penalty_preserves_name_token_whitespace() {
    let mut b = PackBuilder::new();
    b.add_name(100, " L 15");
    b.add_name(101, "L 15");
    let a = b.add_node(1, 52.5200, 13.4000);
    let m = b.add_node(2, 52.5200, 13.4020);
    let c = b.add_node(3, 52.5200, 13.4040);
    let mut first = EdgeSpec::new(10, a, m, 0, 100);
    first.names.push(EdgeNameRef {
        key: 100,
        is_route_number: false,
    });
    let mut second = EdgeSpec::new(11, m, c, 0, 100);
    second.names.push(EdgeNameRef {
        key: 101,
        is_route_number: false,
    });
    b.add_edge(first);
    b.add_edge(second);
    b.set_turn(2, 10, 11, TurnCell::default());

    let graph = Graph::build(b.build_records()).unwrap();
    let from = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
    let to = graph.edges.iter().position(|e| e.key == 11).unwrap() as u32;
    assert!(!scootie_router::costing::names_consistent(
        &graph,
        &graph.edges[from as usize],
        &graph.edges[to as usize],
    ));
    let pred = &graph.edges[from as usize];
    let edge = &graph.edges[to as usize];
    let node = &graph.nodes[pred.to as usize];
    let cell = node.turn_cell(pred.to_in_idx as usize, edge.from_out_idx as usize);
    let transition =
        CostModel::new(CostingOptions::default()).transition_cost(&graph, from, to, pred.to, cell);
    assert_eq!(transition.cost, 5.0);
}

#[test]
fn polyline6_matches_firmware_decoder_and_handles_negative_and_truncation() {
    let points = vec![
        (52.520008, 13.404954),
        (52.521500, 13.407100),
        (-33.8688, 151.2093),
        (-34.0, -58.3816),
    ];
    let encoded = geo::encode_polyline6(&points);
    let decoded = firmware_decode_polyline6(&encoded);
    assert_eq!(decoded.len(), points.len());
    for (a, b) in points.iter().zip(decoded.iter()) {
        assert!((a.0 - b.0).abs() < 1e-6);
        assert!((a.1 - b.1).abs() < 1e-6);
    }
    let decoded2 = geo::decode_polyline6(&encoded);
    assert_eq!(decoded2.len(), points.len());
    for (a, b) in points.iter().zip(decoded2.iter()) {
        assert!((a.0 - b.0).abs() < 1e-6);
        assert!((a.1 - b.1).abs() < 1e-6);
    }
    let truncated = &encoded[..encoded.len() - 1];
    assert!(firmware_decode_polyline6(truncated).len() <= points.len());
    assert!(firmware_decode_polyline6("").is_empty());
}

#[test]
fn route_response_matches_firmware_contract_and_geometry() {
    let engine = simple_two_way_engine();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4020));
    let waypoints = assert_firmware_route_contract(&value);
    assert!((waypoints[0].0 - 52.5200).abs() < 2e-6);
    assert!((waypoints[0].1 - 13.4000).abs() < 2e-6);
    assert!((waypoints[1].0 - 52.5210).abs() < 2e-6);
    assert!((waypoints[1].1 - 13.4020).abs() < 2e-6);
    let leg = route_leg(&value);
    let len_m = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020);
    let summary_len = leg["summary"]["length"].as_f64().unwrap();
    assert!((summary_len * 1000.0 - len_m).abs() < 3.0);
    let expected_time = len_m * 3.6 / 30.0;
    let summary_time = leg["summary"]["time"].as_f64().unwrap();
    assert!(
        (summary_time - expected_time).abs() < 0.5,
        "summary_time={summary_time} expected={expected_time} summary_len={summary_len}"
    );
    let maneuvers = leg["maneuvers"].as_array().unwrap();
    assert_eq!(maneuvers[0]["street_names"][0], "Main Street");
    assert!(maneuvers[0]["instruction"]
        .as_str()
        .unwrap()
        .starts_with("Drive "));
    assert!(maneuvers.last().unwrap()["instruction"]
        .as_str()
        .unwrap()
        .contains("arrived"));
    assert_eq!(
        maneuvers.last().unwrap()["begin_shape_index"]
            .as_u64()
            .unwrap() as usize,
        waypoints.len() - 1
    );
}

#[test]
fn oneway_uses_directed_edges_and_detours() {
    let mut b = PackBuilder::new();
    b.add_name(100, "One Way");
    b.add_name(101, "Detour");
    let s = b.add_node(1, 52.5200, 13.4000);
    let d = b.add_node(2, 52.5210, 13.4000);
    let x = b.add_node(3, 52.5205, 13.4020);
    // Direct edge exists only D -> S (wrong way for S -> D).
    let mut direct = EdgeSpec::new(20, d, s, 100, 100);
    direct.flags = edge_flags::ONEWAY;
    b.add_edge(direct);
    let mut first = EdgeSpec::new(21, s, x, 101, 200);
    first.flags = edge_flags::ONEWAY;
    b.add_edge(first);
    let mut second = EdgeSpec::new(22, x, d, 101, 200);
    second.flags = edge_flags::ONEWAY;
    b.add_edge(second);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4000));
    assert_firmware_route_contract(&value);
    let summary_len = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        summary_len > 0.35,
        "expected detour length, got {summary_len}"
    );
    let shape = route_leg(&value)["shape"].as_str().unwrap();
    let pts = firmware_decode_polyline6(shape);
    assert!(pts.iter().any(|p| (p.1 - 13.4020).abs() < 2e-6));
}

#[test]
fn turn_matrix_restriction_and_via_way_restriction_are_honored() {
    // Simple via-node restriction: A -> B -> C is forbidden; detour via E.
    let mut b = PackBuilder::new();
    b.add_name(100, "AB");
    b.add_name(101, "BC");
    b.add_name(102, "BE");
    b.add_name(103, "EC");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5200, 13.4020);
    let c = b.add_node(3, 52.5210, 13.4020);
    let e = b.add_node(4, 52.5200, 13.4040);
    b.add_edge(EdgeSpec::new(10, a, bn, 100, 200));
    b.add_edge(EdgeSpec::new(11, bn, c, 101, 200));
    b.add_edge(EdgeSpec::new(12, bn, e, 102, 300));
    b.add_edge(EdgeSpec::new(13, e, c, 103, 300));
    b.set_turn(
        bn,
        10,
        11,
        TurnCell {
            turn_type: turn_type::RIGHT,
            stop_impact: 1,
            edge_to_right: false,
            edge_to_left: false,
            forbidden: true,
        },
    );
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4020));
    assert_firmware_route_contract(&value);
    let summary_len = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        summary_len > 0.7,
        "restricted direct turn should force BE+EC, got {summary_len}"
    );
    let pts = firmware_decode_polyline6(route_leg(&value)["shape"].as_str().unwrap());
    assert!(pts.iter().any(|p| (p.1 - 13.4040).abs() < 2e-6));

    // Via-way restriction: P->Q->R->S forbidden (from PQ via QR to RS); detour R->T->S.
    let mut b = PackBuilder::new();
    b.add_name(200, "PQ");
    b.add_name(201, "QR");
    b.add_name(202, "RS");
    b.add_name(203, "RT");
    b.add_name(204, "TS");
    let p = b.add_node(1, 52.5200, 13.4000);
    let q = b.add_node(2, 52.5205, 13.4000);
    let r = b.add_node(3, 52.5210, 13.4000);
    let s = b.add_node(4, 52.5215, 13.4000);
    let t = b.add_node(5, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(30, p, q, 200, 100));
    b.add_edge(EdgeSpec::new(31, q, r, 201, 100));
    b.add_edge(EdgeSpec::new(32, r, s, 202, 100));
    b.add_edge(EdgeSpec::new(33, r, t, 203, 200));
    b.add_edge(EdgeSpec::new(34, t, s, 204, 200));
    b.add_restriction(via_restriction_kind::NO, &[30], &[31], &[32]);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5215, 13.4000));
    assert_firmware_route_contract(&value);
    let summary_len = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        summary_len > 0.4,
        "via-way restriction should force RT+TS detour, got {summary_len}"
    );
    let pts = firmware_decode_polyline6(route_leg(&value)["shape"].as_str().unwrap());
    assert!(pts.iter().any(|pt| (pt.1 - 13.4020).abs() < 2e-6));

    // ONLY via-way restriction: from PQ via QR only RT is allowed, forcing R->T->S.
    let mut b = PackBuilder::new();
    b.add_name(210, "PQ");
    b.add_name(211, "QR");
    b.add_name(212, "RS");
    b.add_name(213, "RT");
    b.add_name(214, "TS");
    let p = b.add_node(1, 52.5200, 13.4000);
    let q = b.add_node(2, 52.5205, 13.4000);
    let r = b.add_node(3, 52.5210, 13.4000);
    let s = b.add_node(4, 52.5215, 13.4000);
    let t = b.add_node(5, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(40, p, q, 210, 100));
    b.add_edge(EdgeSpec::new(41, q, r, 211, 100));
    b.add_edge(EdgeSpec::new(42, r, s, 212, 100));
    b.add_edge(EdgeSpec::new(43, r, t, 213, 200));
    b.add_edge(EdgeSpec::new(44, t, s, 214, 200));
    b.add_restriction(via_restriction_kind::ONLY, &[40], &[41], &[43]);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5215, 13.4000));
    assert_firmware_route_contract(&value);
    let summary_len = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        summary_len > 0.4,
        "ONLY restriction should force RT+TS, got {summary_len}"
    );
    let pts = firmware_decode_polyline6(route_leg(&value)["shape"].as_str().unwrap());
    assert!(pts.iter().any(|pt| (pt.1 - 13.4020).abs() < 2e-6));
}

#[test]
fn via_way_connection_rejection_selects_cheaper_legal_detour() {
    let mut b = PackBuilder::new();
    for (key, name) in [
        (300, "PQ"),
        (301, "QR"),
        (302, "RS"),
        (303, "SD"),
        (304, "Cheap detour"),
        (305, "Expensive detour"),
    ] {
        b.add_name(key, name);
    }
    let p = b.add_node(1, 52.5200, 13.4000);
    let q = b.add_node(2, 52.5205, 13.4000);
    let r = b.add_node(3, 52.5210, 13.4000);
    let s = b.add_node(4, 52.5215, 13.4000);
    let d = b.add_node(5, 52.5220, 13.4000);
    let t = b.add_node(6, 52.5210, 13.4020);
    let u = b.add_node(7, 52.5210, 13.4040);
    b.add_edge(EdgeSpec::new(50, p, q, 300, 100));
    b.add_edge(EdgeSpec::new(51, q, r, 301, 100));
    b.add_edge(EdgeSpec::new(52, r, s, 302, 100));
    b.add_edge(EdgeSpec::new(53, s, d, 303, 100));
    b.add_edge(EdgeSpec::new(54, r, t, 304, 200));
    b.add_edge(EdgeSpec::new(55, t, s, 304, 200));
    b.add_edge(EdgeSpec::new(56, r, u, 305, 400));
    b.add_edge(EdgeSpec::new(57, u, s, 305, 400));
    b.add_restriction(via_restriction_kind::NO, &[50], &[51, 52], &[53]);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let costing = CostModel::new(CostingOptions::default());
    let candidate = |key: u64, fraction: f64| {
        let edge_idx = engine
            .graph
            .edges
            .iter()
            .position(|edge| edge.key == key)
            .unwrap() as u32;
        let edge = &engine.graph.edges[edge_idx as usize];
        let node = if fraction == 0.0 {
            &engine.graph.nodes[edge.from as usize]
        } else {
            &engine.graph.nodes[edge.to as usize]
        };
        SnapCandidate {
            edge_idx,
            fraction,
            distance_m: 0.0,
            snap_lat: node.lat(),
            snap_lon: node.lon(),
            snap_heading: 0.0,
        }
    };
    let starts = vec![candidate(50, 0.0)];
    let nearest_goals = vec![candidate(53, 1.0)];
    let full_goals = engine.graph.snap_candidates(
        52.5220,
        13.4000,
        150.0,
        None,
        180.0,
        |edge| costing.edge_allowed(&engine.graph, edge),
        0,
    );
    assert!(full_goals.len() > nearest_goals.len());

    for goals in [&nearest_goals, &full_goals] {
        let solution = search::find_route(&engine.graph, &costing, &starts, goals).unwrap();
        let keys = solution
            .steps
            .iter()
            .map(|step| engine.graph.edges[step.edge_idx as usize].key)
            .collect::<Vec<_>>();
        assert_eq!(keys, [50, 51, 54, 55, 53]);
    }
}

#[test]
fn roundabout_has_enter_and_exit_maneuvers_with_exit_count() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Approach Road");
    b.add_name(101, "Roundabout");
    b.add_name(102, "East Road");
    b.add_name(103, "Exit Road");
    let s0 = b.add_node(1, 52.5185, 13.4000);
    let s = b.add_node(2, 52.5192, 13.4000);
    let e = b.add_node(3, 52.5200, 13.4012);
    let n = b.add_node(4, 52.5208, 13.4000);
    let w = b.add_node(5, 52.5200, 13.3988);
    let e0 = b.add_node(6, 52.5200, 13.4024);
    let n0 = b.add_node(7, 52.5220, 13.4000);
    b.add_edge(EdgeSpec::new(10, s0, s, 100, 150));
    b.add_edge(EdgeSpec::new(11, e, e0, 102, 150));
    b.add_edge(EdgeSpec::new(12, n, n0, 103, 150));
    for (idx, (from, to)) in [(s, e), (e, n), (n, w), (w, s)].into_iter().enumerate() {
        let mut spec = EdgeSpec::new(20 + idx as u64, from, to, 101, 120);
        spec.flags = edge_flags::ROUNDABOUT;
        b.add_edge(spec);
    }
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5185, 13.4000), (52.5220, 13.4000));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let roundabout = maneuvers
        .iter()
        .find(|m| m["type"].as_i64() == Some(26))
        .expect("roundabout enter maneuver");
    assert_eq!(roundabout["roundabout_exit_count"].as_u64(), Some(2));
    let instruction = roundabout["instruction"].as_str().unwrap();
    assert!(instruction.to_lowercase().contains("roundabout"));
    assert!(instruction.contains("2nd exit"));
    assert!(instruction.contains("Exit Road"));
    assert!(maneuvers.iter().any(|m| m["type"].as_i64() == Some(27)));
}

#[test]
fn narrative_merges_same_street_refs_and_emits_valhalla_wording() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Startstraße");
    b.add_name(101, "Hauptstraße");
    b.add_name(102, "L 1");
    b.add_name(103, "Dorfstraße");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5208, 13.4000);
    let c = b.add_node(3, 52.5208, 13.4010);
    let d = b.add_node(4, 52.5209, 13.4015);
    let e = b.add_node(5, 52.5217, 13.4015);
    let mut e1 = EdgeSpec::new(10, a, bn, 100, 90);
    e1.flags = edge_flags::ONEWAY;
    let mut e2 = EdgeSpec::new(11, bn, c, 101, 70);
    e2.ref_key = 102;
    e2.flags = edge_flags::ONEWAY;
    let mut e3 = EdgeSpec::new(12, c, d, 0, 60);
    e3.ref_key = 102;
    e3.flags = edge_flags::ONEWAY;
    let mut e4 = EdgeSpec::new(13, d, e, 103, 90);
    e4.flags = edge_flags::ONEWAY;
    b.add_edge(e1);
    b.add_edge(e2);
    b.add_edge(e3);
    b.add_edge(e4);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5217, 13.4015));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let types: Vec<i64> = maneuvers
        .iter()
        .map(|m| m["type"].as_i64().unwrap())
        .collect();
    assert_eq!(types, vec![1, 10, 15, 4]);
    assert_eq!(
        maneuvers[0]["instruction"].as_str().unwrap(),
        "Drive north on Startstraße."
    );
    let merged = &maneuvers[1];
    assert_eq!(
        merged["instruction"].as_str().unwrap(),
        "Turn right onto Hauptstraße/L 1. Continue on L 1."
    );
    assert_eq!(
        merged["street_names"],
        json!(["L 1"]),
        "common ref should become the maneuver street name"
    );
    assert_eq!(merged["begin_street_names"], json!(["Hauptstraße", "L 1"]));
    assert_eq!(
        maneuvers[2]["instruction"].as_str().unwrap(),
        "Turn left onto Dorfstraße."
    );
    assert_eq!(
        maneuvers[3]["instruction"].as_str().unwrap(),
        "You have arrived at your destination."
    );
}

#[test]
fn node271768130_headings_produce_sharp_left_and_valhalla_transition_cost() {
    let mut b = PackBuilder::new();
    let a = b.add_node(10732421283, 52.5212022, 13.1879977);
    let n = b.add_node(271768130, 52.5213145, 13.1876227);
    let c = b.add_node(10732421278, 52.5211343, 13.1879125);
    let d = b.add_node(271768378, 52.5213647, 13.1873016);
    b.nodes.get_mut(&n).unwrap().density = 7;

    let mut incoming = EdgeSpec::new(1, a, n, 0, 28);
    incoming.way_id = 1153991025;
    incoming.geom_key = 3001;
    incoming.road_class = road_class::SERVICE_OTHER;
    incoming.use_type = use_type::SERVICE_ROAD;
    incoming.density = 7;
    b.add_edge(incoming);

    let mut outgoing = EdgeSpec::new(2, n, c, 0, 28);
    outgoing.way_id = 367327694;
    outgoing.geom_key = 3002;
    outgoing.road_class = road_class::SERVICE_OTHER;
    outgoing.use_type = use_type::SERVICE_ROAD;
    outgoing.density = 7;
    b.add_edge(outgoing);

    let mut reverse_incoming = EdgeSpec::new(3, n, a, 0, 28);
    reverse_incoming.way_id = 1153991025;
    reverse_incoming.geom_key = 3001;
    reverse_incoming.geom_reversed = true;
    reverse_incoming.points = Some(vec![
        Point::new(525_212_022, 131_879_977),
        Point::new(525_213_145, 131_876_227),
    ]);
    reverse_incoming.road_class = road_class::SERVICE_OTHER;
    reverse_incoming.use_type = use_type::SERVICE_ROAD;
    reverse_incoming.density = 7;
    b.add_edge(reverse_incoming);

    let mut third = EdgeSpec::new(4, n, d, 0, 23);
    third.way_id = 367327694;
    third.geom_key = 3003;
    third.geom_reversed = true;
    third.points = Some(vec![
        Point::new(525_213_647, 131_873_016),
        Point::new(525_213_593, 131_874_664),
        Point::new(525_213_145, 131_876_227),
    ]);
    third.road_class = road_class::SERVICE_OTHER;
    third.use_type = use_type::SERVICE_ROAD;
    third.density = 7;
    b.add_edge(third);

    let cell = TurnCell {
        turn_type: turn_type::SHARP_LEFT,
        stop_impact: 7,
        edge_to_right: true,
        edge_to_left: false,
        forbidden: false,
    };
    b.set_turn(n, 1, 2, cell);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let edge_idx = |key| {
        engine
            .graph
            .edges
            .iter()
            .position(|edge| edge.key == key)
            .unwrap() as u32
    };
    let incoming_idx = edge_idx(1);
    let outgoing_idx = edge_idx(2);
    assert_eq!(engine.graph.edge_start_heading(edge_idx(3)), 115.0);
    assert_eq!(engine.graph.edge_end_heading(incoming_idx), 295.0);
    assert_eq!(engine.graph.edge_start_heading(outgoing_idx), 137.0);
    let degree = engine.graph.turn_degree(incoming_idx, outgoing_idx);
    assert_eq!(degree, 202);
    assert_eq!(
        scootie_router::costing::turn_type_from_degree(degree),
        turn_type::SHARP_LEFT
    );

    let node_idx = engine
        .graph
        .nodes
        .iter()
        .position(|node| node.key == n)
        .unwrap() as u32;
    let transition = CostModel::new(CostingOptions::default()).transition_cost(
        &engine.graph,
        incoming_idx,
        outgoing_idx,
        node_idx,
        cell,
    );
    assert!((transition.cost - 31.85).abs() < 0.0001);
}

#[test]
fn narrative_uses_node_local_heading_over_first_segment() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Start Road");
    b.add_name(101, "Right Road");
    let a = b.add_node(1, 52.0, 13.0);
    let n = b.add_node(2, 52.0009, 13.0);
    let dest = b.add_node(4, 52.000904, 13.005);
    let mut incoming = EdgeSpec::new(10, a, n, 100, 100);
    incoming.flags = edge_flags::ONEWAY;
    b.add_edge(incoming);
    let mut outgoing = EdgeSpec::new(11, n, dest, 101, 400);
    outgoing.flags = edge_flags::ONEWAY;
    outgoing.points = Some(vec![
        Point::new(520009000, 130000000),
        Point::new(520009020, 130000000),
        Point::new(520009040, 130001460),
        Point::new(520009040, 130050000),
    ]);
    b.add_edge(outgoing);
    // A near-straight first segment that bends right within the node-local
    // heading offset must still read as a right turn, not straight.
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.0004, 13.0), (52.000904, 13.0045));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let right = maneuvers
        .iter()
        .find(|m| {
            m["instruction"]
                .as_str()
                .unwrap_or("")
                .contains("Right Road")
        })
        .expect("maneuver onto Right Road");
    assert_eq!(right["type"].as_i64(), Some(10));
    assert!(right["instruction"]
        .as_str()
        .unwrap()
        .starts_with("Turn right on"));
}

#[test]
fn narrative_collapses_bent_same_name_edges_without_keep_or_continue() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let pts = [
        (52.5200, 13.4000),
        (52.5210, 13.4000),
        (52.5220, 13.4001),
        (52.5230, 13.3999),
        (52.5240, 13.4000),
    ];
    let mut nodes = Vec::new();
    for (i, &(lat, lon)) in pts.iter().enumerate() {
        nodes.push(b.add_node((i + 1) as u64, lat, lon));
    }
    for i in 0..4 {
        let mut spec = EdgeSpec::new(10 + i as u64, nodes[i], nodes[i + 1], 100, 110);
        spec.flags = edge_flags::ONEWAY;
        b.add_edge(spec);
    }
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5240, 13.4000));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let types: Vec<i64> = maneuvers
        .iter()
        .map(|m| m["type"].as_i64().unwrap())
        .collect();
    assert_eq!(types, vec![1, 4]);
    assert_eq!(
        maneuvers[0]["instruction"].as_str().unwrap(),
        "Drive north on Main Street."
    );
    assert!(maneuvers.iter().all(|m| {
        let code = m["type"].as_i64().unwrap();
        !matches!(code, 7 | 8 | 23 | 24)
    }));
}

#[test]
fn narrative_combines_tiny_turn_into_valhalla_u_turn() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Landsberger Allee");
    b.add_name(101, "Richard-Sorge-Straße");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5210, 13.4000);
    let c = b.add_node(3, 52.5210, 13.3998);
    let d = b.add_node(4, 52.5200, 13.3998);
    let mut e1 = EdgeSpec::new(10, a, bn, 100, 111);
    e1.flags = edge_flags::ONEWAY;
    let mut e2 = EdgeSpec::new(11, bn, c, 101, 14);
    e2.flags = edge_flags::ONEWAY;
    let mut e3 = EdgeSpec::new(12, c, d, 100, 111);
    e3.flags = edge_flags::ONEWAY;
    b.add_edge(e1);
    b.add_edge(e2);
    b.add_edge(e3);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5200, 13.3998));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let types: Vec<i64> = maneuvers
        .iter()
        .map(|m| m["type"].as_i64().unwrap())
        .collect();
    assert_eq!(types, vec![1, 13, 4]);
    assert_eq!(
        maneuvers[1]["instruction"].as_str().unwrap(),
        "Make a left U-turn at Richard-Sorge-Straße to stay on Landsberger Allee."
    );
    assert_eq!(maneuvers[1]["street_names"], json!(["Landsberger Allee"]));
}

#[test]
fn narrative_internal_u_turn_uses_turn_counts_and_cross_street() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Alexanderstraße");
    b.add_name(101, "Holzmarktstraße");
    let a = b.add_node(1, 52.0000, 13.0000);
    let bn = b.add_node(2, 52.0005, 13.0000);
    let c = b.add_node(3, 52.0010, 13.0000);
    let d = b.add_node(4, 52.0010, 12.9998);
    let e = b.add_node(5, 52.0005, 12.99981);
    let f = b.add_node(6, 52.0000, 12.99982);
    for (key, from, to, name, length, internal) in [
        (10, a, bn, 100, 56, false),
        (11, bn, c, 101, 56, true),
        (12, c, d, 101, 14, true),
        (13, d, e, 101, 56, true),
        (14, e, f, 100, 56, false),
    ] {
        let mut spec = EdgeSpec::new(key, from, to, name, length);
        spec.flags = edge_flags::ONEWAY;
        if internal {
            spec.flags |= edge_flags::INTERNAL;
        }
        b.add_edge(spec);
    }
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.0000, 13.0000), (52.0000, 12.99982));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let types: Vec<i64> = maneuvers
        .iter()
        .map(|m| m["type"].as_i64().unwrap())
        .collect();
    assert_eq!(types, vec![1, 13, 4]);
    assert_eq!(
        maneuvers[1]["instruction"].as_str().unwrap(),
        "Make a left U-turn at Holzmarktstraße to stay on Alexanderstraße."
    );
}

#[test]
fn narrative_roundabout_uses_name_exit_count_and_split_refs() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Petersburger Straße");
    b.add_name(101, "Bersarinplatz");
    b.add_name(102, "Petersburger Straße");
    b.add_name(103, "B 96a");
    let s0 = b.add_node(1, 52.5185, 13.4000);
    let s = b.add_node(2, 52.5192, 13.4000);
    let e = b.add_node(3, 52.5200, 13.4012);
    let n = b.add_node(4, 52.5208, 13.4000);
    let w = b.add_node(5, 52.5200, 13.3988);
    let n0 = b.add_node(6, 52.5220, 13.4000);
    let mut app = EdgeSpec::new(10, s0, s, 100, 150);
    app.ref_key = 103;
    app.flags = edge_flags::ONEWAY;
    b.add_edge(app);
    let mut exit = EdgeSpec::new(11, n, n0, 102, 150);
    exit.ref_key = 103;
    exit.flags = edge_flags::ONEWAY;
    b.add_edge(exit);
    for (idx, (from, to)) in [(s, e), (e, n), (n, w), (w, s)].into_iter().enumerate() {
        let mut spec = EdgeSpec::new(20 + idx as u64, from, to, 101, 120);
        spec.flags = edge_flags::ROUNDABOUT | edge_flags::ONEWAY;
        b.add_edge(spec);
    }
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5185, 13.4000), (52.5220, 13.4000));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let enter = maneuvers
        .iter()
        .find(|m| m["type"].as_i64() == Some(26))
        .expect("roundabout enter maneuver");
    assert_eq!(enter["roundabout_exit_count"].as_u64(), Some(1));
    assert_eq!(enter["street_names"], json!(["Bersarinplatz"]));
    assert_eq!(
        enter["instruction"].as_str().unwrap(),
        "Enter Bersarinplatz and take the 1st exit onto Petersburger Straße/B 96a."
    );
    let exit = maneuvers
        .iter()
        .find(|m| m["type"].as_i64() == Some(27))
        .expect("roundabout exit maneuver");
    assert_eq!(
        exit["instruction"].as_str().unwrap(),
        "Exit the roundabout onto Petersburger Straße/B 96a."
    );
    assert_eq!(
        exit["street_names"],
        json!(["Petersburger Straße", "B 96a"])
    );
}

#[test]
fn surface_penalty_selects_smooth_detour_and_option_scales_it() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Cobble Street");
    b.add_name(101, "Smooth Detour");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5200, 13.4040);
    let c = b.add_node(3, 52.5215, 13.4020);
    let mut rough = EdgeSpec::new(10, a, bn, 100, 200);
    rough.surface = surface::PAVED_ROUGH;
    b.add_edge(rough);
    let mut first = EdgeSpec::new(11, a, c, 101, 300);
    first.surface = surface::PAVED_SMOOTH;
    b.add_edge(first);
    let mut second = EdgeSpec::new(12, c, bn, 101, 300);
    second.surface = surface::PAVED_SMOOTH;
    b.add_edge(second);
    let engine = Engine::from_records(b.build_records()).unwrap();

    let req = firmware_route_request((52.5200, 13.4000), (52.5200, 13.4040), None, Some(0.5));
    let value = engine.route_json(&req).unwrap();
    assert_firmware_route_contract(&value);
    let len_avoid = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        len_avoid > 0.55,
        "avoid should pick 600m smooth detour, got {len_avoid}"
    );

    let req = firmware_route_request((52.5200, 13.4000), (52.5200, 13.4040), None, Some(0.0));
    let value = engine.route_json(&req).unwrap();
    assert_firmware_route_contract(&value);
    let len_direct = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        len_direct < 0.25,
        "avoid=0 should pick 200m cobble road, got {len_direct}"
    );
}

#[test]
fn edge_speed_truncates_after_surface_factor_like_valhalla() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Compacted Road");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020).round() as u32;
    let mut edge = EdgeSpec::new(10, a, c, 100, len);
    edge.speed_kph = 26;
    edge.surface = surface::COMPACTED;
    b.add_edge(edge);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4020));
    assert_firmware_route_contract(&value);
    let time = route_leg(&value)["summary"]["time"].as_f64().unwrap();
    // Valhalla truncates 26 * 0.6 = 15.6 to 15 km/h before computing seconds.
    let expected = len as f64 * 3.6 / 15.0;
    assert!(
        (time - expected).abs() < 0.5,
        "expected {expected}s at truncated 15 km/h, got {time}s"
    );
}

#[test]
fn same_way_interior_split_has_no_transition_cost_or_signal_penalty() {
    fn build(with_branch: bool) -> Graph {
        let mut b = PackBuilder::new();
        b.add_name(100, "Straight Road");
        let a = b.add_node(1, 52.5200, 13.4000);
        let m = b.add_node(2, 52.5210, 13.4020);
        let c = b.add_node(3, 52.5220, 13.4040);
        let mut e1 = EdgeSpec::new(10, a, m, 100, 100);
        e1.way_id = 500;
        b.add_edge(e1);
        let mut e2 = EdgeSpec::new(11, m, c, 100, 100);
        e2.way_id = 500;
        b.add_edge(e2);
        b.nodes.get_mut(&m).unwrap().flags |= node_flags::TRAFFIC_SIGNAL;
        if with_branch {
            let d = b.add_node(4, 52.5220, 13.4000);
            let mut branch = EdgeSpec::new(12, m, d, 100, 100);
            branch.way_id = 501;
            b.add_edge(branch);
        }
        Graph::build(b.build_records()).expect("graph")
    }
    let cm = CostModel::new(CostingOptions::default());
    let graph = build(false);
    let e1 = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
    let e2 = graph.edges.iter().position(|e| e.key == 11).unwrap() as u32;
    let node_idx = graph.edges[e1 as usize].to;
    assert!(graph.nodes[node_idx as usize].synthetic_split);
    let node = &graph.nodes[node_idx as usize];
    let cell = node.turn_cell(
        graph.edges[e1 as usize].to_in_idx as usize,
        graph.edges[e2 as usize].from_out_idx as usize,
    );
    let trans = cm.transition_cost(&graph, e1, e2, node_idx, cell);
    assert_eq!(trans.time, 0.0);
    assert_eq!(trans.cost, 0.0);

    let graph = build(true);
    let e1 = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
    let e2 = graph.edges.iter().position(|e| e.key == 11).unwrap() as u32;
    let node_idx = graph.edges[e1 as usize].to;
    assert!(!graph.nodes[node_idx as usize].synthetic_split);
    let node = &graph.nodes[node_idx as usize];
    let cell = node.turn_cell(
        graph.edges[e1 as usize].to_in_idx as usize,
        graph.edges[e2 as usize].from_out_idx as usize,
    );
    let trans = cm.transition_cost(&graph, e1, e2, node_idx, cell);
    assert!(
        trans.time >= 2.0 - 1e-9,
        "traffic signal time {}",
        trans.time
    );
}

#[test]
fn tagged_access_and_private_gate_transition_costs() {
    fn build(flags: u32) -> Graph {
        let mut b = PackBuilder::new();
        b.add_name(100, "Main Street");
        let a = b.add_node(1, 52.5200, 13.4000);
        let m = b.add_node(2, 52.5210, 13.4000);
        let c = b.add_node(3, 52.5220, 13.4000);
        let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4000).round() as u32;
        b.add_two_way(10, 11, a, m, 100, len, 30);
        b.add_two_way(12, 13, m, c, 100, len, 30);
        b.nodes.get_mut(&m).unwrap().flags |= flags;
        Graph::build(b.build_records()).expect("graph")
    }
    let cm = CostModel::new(CostingOptions::default());
    let cases = [
        (node_flags::GATE, 330.0, 30.0),
        (
            node_flags::GATE | scootie_router::graph::TAGGED_ACCESS,
            0.0,
            0.0,
        ),
        (
            node_flags::GATE
                | scootie_router::graph::TAGGED_ACCESS
                | scootie_router::graph::PRIVATE_ACCESS,
            480.0,
            30.0,
        ),
        (
            scootie_router::graph::BOLLARD
                | scootie_router::graph::TAGGED_ACCESS
                | scootie_router::graph::PRIVATE_ACCESS,
            480.0,
            30.0,
        ),
    ];
    for (flags, expect_cost, expect_time) in cases {
        let graph = build(flags);
        let e1 = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
        let e2 = graph.edges.iter().position(|e| e.key == 12).unwrap() as u32;
        let node_idx = graph.edges[e1 as usize].to;
        let node = &graph.nodes[node_idx as usize];
        let cell = node.turn_cell(
            graph.edges[e1 as usize].to_in_idx as usize,
            graph.edges[e2 as usize].from_out_idx as usize,
        );
        let trans = cm.transition_cost(&graph, e1, e2, node_idx, cell);
        assert!(
            (trans.cost - expect_cost).abs() < 1e-6,
            "flags {flags:#x}: cost {} != {expect_cost}",
            trans.cost
        );
        assert!(
            (trans.time - expect_time).abs() < 1e-6,
            "flags {flags:#x}: time {} != {expect_time}",
            trans.time
        );
    }
}

#[test]
fn semicolon_names_and_refs_are_consistent_like_valhalla() {
    let mut b = PackBuilder::new();
    b.add_name(100, "B 1;B 5");
    b.add_name(101, "B 1");
    b.add_name(102, "Other Road");
    let a = b.add_node(1, 52.5200, 13.4000);
    let m = b.add_node(2, 52.5210, 13.4020);
    let c = b.add_node(3, 52.5220, 13.4040);
    b.add_edge(EdgeSpec::new(10, a, m, 100, 100));
    b.add_edge(EdgeSpec::new(11, m, c, 101, 100));
    let graph = Graph::build(b.build_records()).expect("graph");
    let e1 = &graph.edges[graph.edges.iter().position(|e| e.key == 10).unwrap()];
    let e2 = &graph.edges[graph.edges.iter().position(|e| e.key == 11).unwrap()];
    assert!(scootie_router::costing::names_consistent(&graph, e1, e2));
    let mut b2 = PackBuilder::new();
    b2.add_name(100, "B 1;B 5");
    b2.add_name(102, "Other Road");
    let a = b2.add_node(1, 52.5200, 13.4000);
    let m = b2.add_node(2, 52.5210, 13.4020);
    let c = b2.add_node(3, 52.5220, 13.4040);
    b2.add_edge(EdgeSpec::new(10, a, m, 100, 100));
    b2.add_edge(EdgeSpec::new(11, m, c, 102, 100));
    let graph = Graph::build(b2.build_records()).expect("graph");
    let e1 = &graph.edges[graph.edges.iter().position(|e| e.key == 10).unwrap()];
    let e2 = &graph.edges[graph.edges.iter().position(|e| e.key == 11).unwrap()];
    assert!(!scootie_router::costing::names_consistent(&graph, e1, e2));
}

#[test]
fn uturn_is_tried_after_other_outgoing_turns_are_forbidden() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5210, 13.4000);
    let c = b.add_node(3, 52.5220, 13.4000);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4000).round() as u32;
    b.add_two_way(10, 11, a, bn, 100, len, 30);
    b.add_two_way(12, 13, bn, c, 100, len, 30);
    // From C->B, forbid continuing B->A; only the U-turn B->C remains.
    b.set_turn(
        bn,
        13,
        11,
        TurnCell {
            turn_type: turn_type::LEFT,
            stop_impact: 3,
            edge_to_right: false,
            edge_to_left: false,
            forbidden: true,
        },
    );
    let engine = Engine::from_records(b.build_records()).unwrap();
    let c_to_b = engine.graph.edges.iter().position(|e| e.key == 13).unwrap() as u32;
    let b_to_c = engine.graph.edges.iter().position(|e| e.key == 12).unwrap() as u32;
    let starts = vec![SnapCandidate {
        edge_idx: c_to_b,
        fraction: 0.0,
        distance_m: 0.0,
        snap_lat: 52.5220,
        snap_lon: 13.4000,
        snap_heading: 180.0,
    }];
    let goals = vec![SnapCandidate {
        edge_idx: b_to_c,
        fraction: 0.5,
        distance_m: 0.0,
        snap_lat: 52.5215,
        snap_lon: 13.4000,
        snap_heading: 0.0,
    }];
    let costing = CostModel::new(CostingOptions::default());
    let solution = search::find_route(&engine.graph, &costing, &starts, &goals)
        .expect("U-turn should be tried when all other outgoing turns are forbidden");
    assert!(
        solution.distance_m > 150.0,
        "expected C->B plus half of B->C, got {} m",
        solution.distance_m
    );
    assert!(solution.steps.len() >= 2);
}

#[test]
fn barrier_node_allows_uturn_but_not_pass_through() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5210, 13.4000);
    let c = b.add_node(3, 52.5220, 13.4000);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4000).round() as u32;
    b.add_two_way(10, 11, a, bn, 100, len, 30);
    b.add_two_way(12, 13, bn, c, 100, len, 30);
    let blocked = TurnCell {
        turn_type: turn_type::STRAIGHT,
        stop_impact: 0,
        edge_to_right: false,
        edge_to_left: false,
        forbidden: true,
    };
    for in_key in [10u64, 13] {
        for out_key in [11u64, 12] {
            b.set_turn(bn, in_key, out_key, blocked);
        }
    }
    let engine = Engine::from_records(b.build_records()).unwrap();
    let c_to_b = engine.graph.edges.iter().position(|e| e.key == 13).unwrap() as u32;
    let b_to_c = engine.graph.edges.iter().position(|e| e.key == 12).unwrap() as u32;
    let starts = vec![SnapCandidate {
        edge_idx: c_to_b,
        fraction: 0.0,
        distance_m: 0.0,
        snap_lat: 52.5220,
        snap_lon: 13.4000,
        snap_heading: 180.0,
    }];
    let goals = vec![SnapCandidate {
        edge_idx: b_to_c,
        fraction: 0.5,
        distance_m: 0.0,
        snap_lat: 52.5215,
        snap_lon: 13.4000,
        snap_heading: 0.0,
    }];
    let costing = CostModel::new(CostingOptions::default());
    let solution = search::find_route(&engine.graph, &costing, &starts, &goals)
        .expect("barrier node should allow U-turn back along the incoming edge");
    assert!(
        solution.distance_m > 150.0,
        "expected U-turn route, got {} m",
        solution.distance_m
    );
    // Passing through the barrier from A toward C must remain impossible.
    let req = firmware_route_request((52.5200, 13.4000), (52.5220, 13.4000), None, Some(0.5));
    assert!(engine.route_json(&req).is_err());
}

#[test]
fn destination_snap_fraction_uses_valhalla_length_ratio_and_complements_opposing_edge() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Long Road");
    let a = b.add_node(1, 52.0, 13.0);
    let c = b.add_node(2, 52.0, 13.002);
    let full = geo::valhalla_distance_m((52.0, 13.0), (52.0, 13.002));
    let half = (full * 0.5).round() as u32;
    b.add_two_way(10, 11, a, c, 100, half, 30);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let costing = CostModel::new(CostingOptions::default());
    let candidates = engine.graph.snap_candidates(
        52.0,
        13.0005,
        100.0,
        None,
        180.0,
        |edge| costing.edge_allowed(&engine.graph, edge),
        8,
    );
    let edge = |key: u64| {
        candidates
            .iter()
            .find(|candidate| engine.graph.edges[candidate.edge_idx as usize].key == key)
            .unwrap()
    };
    let forward = edge(10);
    let reverse = edge(11);
    assert!((forward.snap_lat - reverse.snap_lat).abs() < 1e-12);
    assert!((forward.snap_lon - reverse.snap_lon).abs() < 1e-12);
    assert!(
        (forward.fraction - 0.5).abs() < 0.01,
        "Valhalla divides partial shape length by edge.length_m, got {}",
        forward.fraction
    );
    assert!(
        (forward.fraction + reverse.fraction - 1.0).abs() < 1e-12,
        "opposing fractions must complement from one projection: {} + {}",
        forward.fraction,
        reverse.fraction
    );
}

#[test]
fn narrative_start_heading_uses_offset_along_quantized_polyline() {
    let mut b = PackBuilder::new();
    b.add_name(100, "East Road");
    let a = b.add_node(1, 52.0, 13.0);
    let c = b.add_node(2, 52.0000045, 13.0015);
    let mut edge = EdgeSpec::new(10, a, c, 100, 110);
    edge.flags = edge_flags::ONEWAY;
    edge.points = Some(vec![
        Point::new(520_000_000, 130_000_000),
        Point::new(520_000_045, 130_000_000),
        Point::new(520_000_045, 130_015_000),
    ]);
    b.add_edge(edge);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.0, 13.0001), (52.0000045, 13.0015));
    assert_firmware_route_contract(&value);
    let maneuvers = route_leg(&value)["maneuvers"].as_array().unwrap();
    let first = &maneuvers[0];
    assert_eq!(
        first["instruction"].as_str().unwrap(),
        "Drive east on East Road."
    );
    let bearing_after = first["bearing_after"].as_i64().unwrap();
    assert!(
        (75..=105).contains(&bearing_after),
        "offset heading should point east, got {bearing_after}"
    );
    let shape = firmware_decode_polyline6(route_leg(&value)["shape"].as_str().unwrap());
    assert!(shape
        .iter()
        .all(|&(lat, lon)| (lat * 1e6).round() / 1e6 == lat && (lon * 1e6).round() / 1e6 == lon));
}

#[test]
fn first_pass_avoids_destination_only_and_second_pass_allows_it() {
    // A -> X, then a short destination-only X -> B vs a longer normal X -> C -> B.
    let mut b = PackBuilder::new();
    b.add_name(100, "AX");
    b.add_name(101, "XB");
    b.add_name(102, "XC");
    b.add_name(103, "CB");
    let a = b.add_node(1, 52.5200, 13.4000);
    let x = b.add_node(2, 52.5210, 13.4000);
    let dest = b.add_node(3, 52.5220, 13.4000);
    let c = b.add_node(4, 52.5215, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, x, 100, 150));
    let mut private = EdgeSpec::new(11, x, dest, 101, 100);
    private.flags = edge_flags::DESTINATION_ONLY;
    b.add_edge(private);
    b.add_edge(EdgeSpec::new(12, x, c, 102, 300));
    b.add_edge(EdgeSpec::new(13, c, dest, 103, 300));
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5220, 13.4000));
    assert_firmware_route_contract(&value);
    let summary_len = route_leg(&value)["summary"]["length"].as_f64().unwrap();
    assert!(
        summary_len > 0.5,
        "first pass should avoid the destination-only shortcut, got {summary_len}"
    );
    let pts = firmware_decode_polyline6(route_leg(&value)["shape"].as_str().unwrap());
    assert!(pts.iter().any(|p| (p.1 - 13.4020).abs() < 2e-6));

    // With no alternative, the second pass still reaches a destination-only edge.
    let mut b = PackBuilder::new();
    b.add_name(200, "Normal");
    b.add_name(201, "Private");
    let a = b.add_node(1, 52.5200, 13.4000);
    let x = b.add_node(2, 52.5210, 13.4000);
    let dest = b.add_node(3, 52.5220, 13.4000);
    b.add_edge(EdgeSpec::new(20, a, x, 200, 150));
    let mut private = EdgeSpec::new(21, x, dest, 201, 100);
    private.flags = edge_flags::DESTINATION_ONLY;
    b.add_edge(private);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let value = route_engine(&engine, (52.5200, 13.4000), (52.5220, 13.4000));
    assert_firmware_route_contract(&value);
}

#[test]
fn non_moped_edges_are_not_snapped_or_routed() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Auto only");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5200, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5200, 13.4020).round() as u32;
    let mut edge = EdgeSpec::new(10, a, bn, 100, len);
    edge.access_forward = 1;
    edge.access_reverse = 1;
    b.add_edge(edge);
    let engine = Engine::from_records(b.build_records()).unwrap();
    let located = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4010), None, 25.0))
        .unwrap();
    assert_eq!(located, json!([]));
    assert!(engine
        .route_json(&firmware_route_request(
            (52.5200, 13.4000),
            (52.5200, 13.4020),
            None,
            Some(0.5),
        ))
        .is_err());

    let mut b = PackBuilder::new();
    b.add_name(100, "Moped");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5200, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, bn, 100, len));
    let engine = Engine::from_records(b.build_records()).unwrap();
    let located = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4010), None, 25.0))
        .unwrap();
    let (name, _) = assert_firmware_locate_contract(&located).expect("located moped edge");
    assert_eq!(name.as_deref(), Some("Moped"));
    let routed = engine
        .route_json(&firmware_route_request(
            (52.5200, 13.4000),
            (52.5200, 13.4020),
            None,
            Some(0.5),
        ))
        .unwrap();
    assert_firmware_route_contract(&routed);
}

#[test]
fn route_snap_radius_expands_beyond_requested_radius_like_valhalla() {
    let engine = simple_two_way_engine();
    // Mid-edge around (52.5205, 13.4010); this point is well over 50 m away.
    let value = route_engine(&engine, (52.5215, 13.4010), (52.5210, 13.4020));
    assert_firmware_route_contract(&value);
}

#[test]
fn locate_returns_names_speed_limit_heading_filter_and_empty() {
    let engine = simple_two_way_engine();
    let req = firmware_locate_request((52.5205, 13.4010), Some(90.0), 25.0);
    let value = engine.locate_json(&req).unwrap();
    let (name, speed) = assert_firmware_locate_contract(&value).expect("located edge");
    assert_eq!(name.as_deref(), Some("Main Street"));
    assert_eq!(speed.as_deref(), Some("30"));

    // Reverse direction works through shared geom_reversed geometry.
    let value = engine
        .locate_json(&firmware_locate_request(
            (52.5205, 13.4010),
            Some(250.0),
            25.0,
        ))
        .unwrap();
    let (name, _) = assert_firmware_locate_contract(&value).unwrap();
    assert_eq!(name.as_deref(), Some("Main Street"));
    let rev = route_engine(&engine, (52.5210, 13.4020), (52.5200, 13.4000));
    assert_firmware_route_contract(&rev);
    let pts = firmware_decode_polyline6(route_leg(&rev)["shape"].as_str().unwrap());
    assert!((pts[0].0 - 52.5210).abs() < 2e-6);
    assert!((pts.last().unwrap().0 - 52.5200).abs() < 2e-6);

    // Far away returns top-level [].
    let req = firmware_locate_request((52.6000, 13.5000), None, 25.0);
    let far = engine.locate_json(&req).unwrap();
    assert_eq!(far, json!([]));

    // One-way edge heading filter falls back to unfiltered snapping.
    let mut b = PackBuilder::new();
    b.add_name(100, "Eastbound");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5200, 13.4020);
    let mut edge = EdgeSpec::new(10, a, bn, 100, 150);
    edge.flags = edge_flags::ONEWAY;
    edge.speed_limit_kph = 255;
    b.add_edge(edge);
    let oneway = Engine::from_records(b.build_records()).unwrap();
    let req = firmware_locate_request((52.5200, 13.4010), Some(90.0), 25.0);
    let v = oneway.locate_json(&req).unwrap();
    let (name, speed) = assert_firmware_locate_contract(&v).unwrap();
    assert_eq!(name.as_deref(), Some("Eastbound"));
    assert_eq!(speed.as_deref(), Some("none"));
    let req = firmware_locate_request((52.5200, 13.4010), Some(270.0), 25.0);
    let v = oneway.locate_json(&req).unwrap();
    let (name, speed) = assert_firmware_locate_contract(&v).unwrap();
    assert_eq!(name.as_deref(), Some("Eastbound"));
    assert_eq!(speed.as_deref(), Some("none"));
    // Perpendicular heading (diff 90 > tolerance 45) also falls back.
    let req = firmware_locate_request((52.5200, 13.4010), Some(0.0), 25.0);
    let v = oneway.locate_json(&req).unwrap();
    let (name, _) = assert_firmware_locate_contract(&v).unwrap();
    assert_eq!(name.as_deref(), Some("Eastbound"));

    // Route origin heading fallback: heading points opposite to the only edge.
    let req = firmware_route_request(
        (52.5200, 13.4010),
        (52.5200, 13.4020),
        Some(270.0),
        Some(0.5),
    );
    let routed = oneway.route_json(&req).unwrap();
    assert_firmware_route_contract(&routed);
}

#[test]
fn delta_layer_adds_modifies_deletes_and_updates_route_and_locate() {
    let dir = TempDir::new("delta");
    let base_pack = dir.path().join("base.pack");
    let layers = dir.path().join("layers");
    fs::create_dir_all(&layers).unwrap();

    let mut base = PackBuilder::new();
    base.add_name(100, "Old Road");
    base.add_name(105, "Deleted Road");
    let a = base.add_node(1, 52.5200, 13.4000);
    let bn = base.add_node(2, 52.5200, 13.4020);
    let d = base.add_node(3, 52.5300, 13.4100);
    let base_len = geo::haversine_m(52.5200, 13.4000, 52.5200, 13.4020).round() as u32;
    let mut e1 = EdgeSpec::new(100, a, bn, 100, base_len);
    e1.speed_limit_kph = 30;
    base.add_edge(e1);
    let mut deleted = EdgeSpec::new(110, a, d, 105, 80);
    deleted.speed_limit_kph = 25;
    base.add_edge(deleted);
    let base_records = base.build_records();
    let base_summary = write_base_pack(&base_pack, &base_records).unwrap();
    let base_manifest_path = dir.path().join("base-manifest.json");
    let base_manifest = manifest(
        "test",
        "A",
        "cfg",
        "input",
        &base_records,
        &hex(&base_summary.file_sha256),
    )
    .unwrap();
    write_manifest(&base_manifest_path, &base_manifest).unwrap();
    let base_engine = Engine::load(&base_pack, None, None).unwrap();
    let base_route = route_engine(&base_engine, (52.5200, 13.4000), (52.5200, 13.4020));
    assert_firmware_route_contract(&base_route);
    assert!(
        route_leg(&base_route)["summary"]["length"]
            .as_f64()
            .unwrap()
            > 0.1
    );
    let base_locate = base_engine
        .locate_json(&firmware_locate_request((52.5300, 13.4100), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&base_locate).unwrap();
    assert_eq!(name.as_deref(), Some("Deleted Road"));
    assert_eq!(speed.as_deref(), Some("25"));

    let mut next = PackBuilder::new();
    next.add_name(100, "New Road");
    next.add_name(101, "Shortcut");
    let a2 = next.add_node(1, 52.5200, 13.4000);
    let b2 = next.add_node(2, 52.5200, 13.4020);
    let _d2 = next.add_node(3, 52.5300, 13.4100);
    let m = next.add_node(4, 52.5230, 13.4010);
    let mut e1_new = EdgeSpec::new(100, a2, b2, 100, base_len);
    e1_new.speed_limit_kph = 50;
    next.add_edge(e1_new);
    let mut e2 = EdgeSpec::new(101, a2, m, 101, 40);
    e2.speed_limit_kph = 40;
    next.add_edge(e2);
    let mut e3 = EdgeSpec::new(102, m, b2, 101, 40);
    e3.speed_limit_kph = 40;
    next.add_edge(e3);
    let next_records = next.build_records();
    let delta = diff_records(&base_records, &next_records).unwrap();
    assert!(delta
        .ops
        .iter()
        .any(|op| matches!(op, DeltaOp::Delete { key: 110, .. })));
    write_delta(&layers.join("001.srdelta"), &delta).unwrap();

    // Base manifest + direct overlay chain succeeds (manifest describes base A,
    // overlay is a direct delta from A to target C; intermediate B is not needed).
    let engine = Engine::load(&base_pack, Some(&layers), Some(&base_manifest_path)).unwrap();
    assert_eq!(engine.layers_applied, 1);
    assert!(engine.graph.names.values().any(|n| n == "Shortcut"));
    // A manifest describing the final target also validates against final root/counts.
    let target_manifest_path = dir.path().join("target-manifest.json");
    let target_manifest = manifest("test", "C", "cfg", "input", &next_records, "").unwrap();
    write_manifest(&target_manifest_path, &target_manifest).unwrap();
    assert!(Engine::load(&base_pack, Some(&layers), Some(&target_manifest_path)).is_ok());
    let mut stale_manifest = target_manifest.clone();
    stale_manifest.root_hash = "f".repeat(64);
    write_manifest(&target_manifest_path, &stale_manifest).unwrap();
    assert!(Engine::load(&base_pack, Some(&layers), Some(&target_manifest_path)).is_err());
    let route = route_engine(&engine, (52.5200, 13.4000), (52.5200, 13.4020));
    assert_firmware_route_contract(&route);
    let len = route_leg(&route)["summary"]["length"].as_f64().unwrap();
    assert!(len < 0.1, "shortcut via M should win, got {len}");
    let maneuvers = route_leg(&route)["maneuvers"].as_array().unwrap();
    assert!(maneuvers.iter().any(|m| {
        m["street_names"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Shortcut")
    }));

    // New name/speed_limit on modified edge near B... query at point near M for shortcut.
    let at_m = engine
        .locate_json(&firmware_locate_request((52.5230, 13.4010), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&at_m).unwrap();
    assert_eq!(name.as_deref(), Some("Shortcut"));
    assert_eq!(speed.as_deref(), Some("40"));

    // Near B, the modified original edge is present with new name and speed limit.
    let near_b = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4020), None, 5.0))
        .unwrap();
    let arr = near_b.as_array().unwrap();
    let edges = arr[0]["edges"].as_array().unwrap();
    let original = edges
        .iter()
        .find(|e| e["edge"]["speed_limit"].as_u64() == Some(50))
        .expect("modified Old Road edge");
    assert_eq!(original["edge_info"]["names"][0], "New Road");

    // Deleted road no longer locates.
    let deleted = engine
        .locate_json(&firmware_locate_request((52.5300, 13.4100), None, 10.0))
        .unwrap();
    assert_eq!(deleted, json!([]));
}

#[test]
fn malformed_packs_layers_and_manifests_are_rejected() {
    let dir = TempDir::new("malformed");
    let mut b = PackBuilder::new();
    b.add_name(100, "Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, c, 100, 100));
    let records = b.build_records();
    let pack = write_engine_pack(dir.path(), "base.pack", &records);
    assert!(Engine::load(&pack, None, None).is_ok());

    // Bad magic.
    let bad_magic = dir.path().join("bad-magic.pack");
    fs::write(&bad_magic, b"NOTAPACK0123456789012345678901234567890").unwrap();
    assert!(Engine::load(&bad_magic, None, None).is_err());

    // Corrupted trailing SHA-256.
    let mut bytes = fs::read(&pack).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    let bad_hash = dir.path().join("bad-hash.pack");
    fs::write(&bad_hash, &bytes).unwrap();
    let err = Engine::load(&bad_hash, None, None).unwrap_err();
    assert!(
        err.contains("SHA-256") || err.contains("base pack"),
        "{err}"
    );

    // Truncated/corrupt delta layer.
    let layers = dir.path().join("bad-layers");
    fs::create_dir_all(&layers).unwrap();
    fs::write(layers.join("001.srdelta"), b"garbage delta").unwrap();
    let err = Engine::load(&pack, Some(&layers), None).unwrap_err();
    assert!(err.contains("delta layer"), "{err}");

    // Overlay source root does not match the base (stale layer after base swap).
    let mut other_builder = PackBuilder::new();
    other_builder.add_name(100, "Street");
    let oa = other_builder.add_node(1, 52.5200, 13.4000);
    let oc = other_builder.add_node(2, 52.5240, 13.4090);
    other_builder.add_edge(EdgeSpec::new(10, oa, oc, 100, 200));
    let other_records = other_builder.build_records();
    let other_delta = diff_records(&other_records, &other_records).unwrap();
    let mismatch_layers = dir.path().join("mismatch-layers");
    fs::create_dir_all(&mismatch_layers).unwrap();
    write_delta(&mismatch_layers.join("001.srdelta"), &other_delta).unwrap();
    let err = Engine::load(&pack, Some(&mismatch_layers), None).unwrap_err();
    assert!(
        err.contains("source root") || err.contains("overlay") || err.contains("base->target"),
        "{err}"
    );

    // More than one overlay in the directory is rejected.
    let double_layers = dir.path().join("double-layers");
    fs::create_dir_all(&double_layers).unwrap();
    let self_delta = diff_records(&records, &records).unwrap();
    write_delta(&double_layers.join("001.srdelta"), &self_delta).unwrap();
    write_delta(&double_layers.join("002.srdelta"), &self_delta).unwrap();
    let err = Engine::load(&pack, Some(&double_layers), None).unwrap_err();
    assert!(
        err.contains("only one direct") || err.contains("overlay"),
        "{err}"
    );

    // Manifest mismatch is rejected.
    let manifest_path = dir.path().join("manifest.json");
    let mut bad_manifest = manifest(
        "test",
        "v1",
        "cfg",
        "input",
        &records,
        &hex(&write_base_pack(&dir.path().join("tmp.pack"), &records)
            .unwrap()
            .file_sha256),
    )
    .unwrap();
    bad_manifest.root_hash = "0".repeat(64);
    write_manifest(&manifest_path, &bad_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&manifest_path)).is_err());

    // Valid manifest verifies successfully.
    let summary = write_base_pack(&dir.path().join("good.pack"), &records).unwrap();
    let good_manifest = manifest(
        "test",
        "v1",
        "cfg",
        "input",
        &records,
        &hex(&summary.file_sha256),
    )
    .unwrap();
    write_manifest(&manifest_path, &good_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&manifest_path)).is_ok());

    // Stale overlay with a base manifest is also rejected.
    let err = Engine::load(&pack, Some(&mismatch_layers), Some(&manifest_path)).unwrap_err();
    assert!(
        err.contains("source root") || err.contains("overlay"),
        "{err}"
    );

    // Graph-level malformed record: node references an edge that is absent.
    let mut broken = records.clone();
    broken.retain(|r| !(r.kind == RecordKind::Edge && r.key == 10));
    let broken_pack = write_engine_pack(dir.path(), "broken.pack", &broken);
    let err = Engine::load(&broken_pack, None, None).unwrap_err();
    assert!(
        err.contains("missing edge") || err.contains("edge"),
        "{err}"
    );

    // Out-of-range geometry coordinates are rejected before spatial indexing.
    let mut bad_geom = records.clone();
    bad_geom.push(
        GeometryRecord {
            points: vec![Point::new(2_000_000_000, 0)],
        }
        .raw(9_999_999),
    );
    let err = Engine::from_records(bad_geom).unwrap_err();
    assert!(
        err.contains("out of range") || err.contains("geometry"),
        "{err}"
    );
}

#[test]
fn pack3_base_loads_routes_locate_manifest_and_overlay() {
    let dir = TempDir::new("pack3");
    let mut base = PackBuilder::new();
    base.add_name(100, "Old Road");
    let a = base.add_node(1, 52.5200, 13.4000);
    let c = base.add_node(2, 52.5210, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020).round() as u32;
    base.add_two_way(10, 11, a, c, 100, len, 30);
    let base_records = base.build_records();

    let (pack, base_summary) = write_engine_pack3(dir.path(), "base.pack", &base_records);
    let engine = Engine::load(&pack, None, None).expect("load pack3 base");
    assert_eq!(engine.layers_applied, 0);
    let route = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4020));
    assert_firmware_route_contract(&route);
    assert!(route_leg(&route)["summary"]["length"].as_f64().unwrap() > 0.1);
    assert!(route_leg(&route)["maneuvers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["street_names"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Old Road")));

    let locate = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4000), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&locate).unwrap();
    assert_eq!(name.as_deref(), Some("Old Road"));
    assert_eq!(speed.as_deref(), Some("30"));

    // Pack3 base manifest verifies root, counts, and canonical chunk-stream sha.
    let base_manifest_path = dir.path().join("base-manifest.json");
    let base_manifest = manifest(
        "test",
        "A",
        "cfg",
        "input",
        &base_records,
        &hex(&base_summary.file_sha256),
    )
    .unwrap();
    write_manifest(&base_manifest_path, &base_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&base_manifest_path)).is_ok());
    let mut stale_manifest = base_manifest.clone();
    stale_manifest.root_hash = "f".repeat(64);
    write_manifest(&base_manifest_path, &stale_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&base_manifest_path)).is_err());

    // Corrupt or truncated pack3 files are rejected.
    let bytes = fs::read(&pack).unwrap();
    let mut corrupt = bytes.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    let corrupt_path = dir.path().join("corrupt.pack");
    fs::write(&corrupt_path, &corrupt).unwrap();
    assert!(Engine::load(&corrupt_path, None, None).is_err());
    let truncated_path = dir.path().join("truncated.pack");
    fs::write(&truncated_path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(Engine::load(&truncated_path, None, None).is_err());

    // Direct overlay applies on top of the decoded pack3 base.
    let layers = dir.path().join("layers");
    fs::create_dir_all(&layers).unwrap();
    let mut next = PackBuilder::new();
    next.add_name(100, "New Road");
    let a2 = next.add_node(1, 52.5200, 13.4000);
    let c2 = next.add_node(2, 52.5210, 13.4020);
    next.add_two_way(10, 11, a2, c2, 100, len, 50);
    let next_records = next.build_records();
    let delta = diff_records(&base_records, &next_records).unwrap();
    write_delta(&layers.join("001.srdelta"), &delta).unwrap();

    let engine = Engine::load(&pack, Some(&layers), None).expect("load pack3 + overlay");
    assert_eq!(engine.layers_applied, 1);
    let locate = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4000), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&locate).unwrap();
    assert_eq!(name.as_deref(), Some("New Road"));
    assert_eq!(speed.as_deref(), Some("50"));

    let target_manifest_path = dir.path().join("target-manifest.json");
    let target_manifest = manifest("test", "C", "cfg", "input", &next_records, "").unwrap();
    write_manifest(&target_manifest_path, &target_manifest).unwrap();
    assert!(Engine::load(&pack, Some(&layers), Some(&target_manifest_path)).is_ok());

    let mut other = PackBuilder::new();
    other.add_name(100, "Other Road");
    let oa = other.add_node(1, 52.5200, 13.4000);
    let oc = other.add_node(2, 52.5300, 13.4200);
    other.add_two_way(10, 11, oa, oc, 100, 200, 30);
    let other_records = other.build_records();
    let other_delta = diff_records(&other_records, &other_records).unwrap();
    let mismatch_layers = dir.path().join("mismatch-layers");
    fs::create_dir_all(&mismatch_layers).unwrap();
    write_delta(&mismatch_layers.join("001.srdelta"), &other_delta).unwrap();
    let err = Engine::load(&pack, Some(&mismatch_layers), None).unwrap_err();
    assert!(
        err.contains("source root") || err.contains("overlay") || err.contains("base->target"),
        "{err}"
    );
}

#[test]
fn row_pack_base_loads_routes_locate_manifest_and_overlay() {
    let dir = TempDir::new("row-pack");
    let mut base = PackBuilder::new();
    base.add_name(100, "Old Road");
    let a = base.add_node(1, 52.5200, 13.4000);
    let c = base.add_node(2, 52.5210, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020).round() as u32;
    base.add_two_way(10, 11, a, c, 100, len, 30);
    let base_records = base.build_records();

    let (pack, base_summary) = write_engine_row_pack(dir.path(), "base.rowpack", &base_records);
    let engine = Engine::load(&pack, None, None).expect("load row pack base");
    assert_eq!(engine.layers_applied, 0);
    let route = route_engine(&engine, (52.5200, 13.4000), (52.5210, 13.4020));
    assert_firmware_route_contract(&route);
    assert!(route_leg(&route)["summary"]["length"].as_f64().unwrap() > 0.1);
    assert!(route_leg(&route)["maneuvers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["street_names"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "Old Road")));

    let locate = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4000), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&locate).unwrap();
    assert_eq!(name.as_deref(), Some("Old Road"));
    assert_eq!(speed.as_deref(), Some("30"));

    // Row pack manifest verifies root, counts, and file sha.
    let base_manifest_path = dir.path().join("base-manifest.json");
    let base_manifest = manifest(
        "test",
        "A",
        "cfg",
        "input",
        &base_records,
        &hex(&base_summary.file_sha256),
    )
    .unwrap();
    write_manifest(&base_manifest_path, &base_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&base_manifest_path)).is_ok());
    let mut stale_manifest = base_manifest.clone();
    stale_manifest.root_hash = "f".repeat(64);
    write_manifest(&base_manifest_path, &stale_manifest).unwrap();
    assert!(Engine::load(&pack, None, Some(&base_manifest_path)).is_err());

    // Corrupt or truncated row packs are rejected.
    let bytes = fs::read(&pack).unwrap();
    let mut corrupt = bytes.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    let corrupt_path = dir.path().join("corrupt.rowpack");
    fs::write(&corrupt_path, &corrupt).unwrap();
    assert!(Engine::load(&corrupt_path, None, None).is_err());
    let truncated_path = dir.path().join("truncated.rowpack");
    fs::write(&truncated_path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(Engine::load(&truncated_path, None, None).is_err());

    // Direct overlay applies on top of the decoded row pack base.
    let layers = dir.path().join("layers");
    fs::create_dir_all(&layers).unwrap();
    let mut next = PackBuilder::new();
    next.add_name(100, "New Road");
    let a2 = next.add_node(1, 52.5200, 13.4000);
    let c2 = next.add_node(2, 52.5210, 13.4020);
    next.add_two_way(10, 11, a2, c2, 100, len, 50);
    let next_records = next.build_records();
    let delta = diff_records(&base_records, &next_records).unwrap();
    write_delta(&layers.join("001.srdelta"), &delta).unwrap();

    let engine = Engine::load(&pack, Some(&layers), None).expect("load row pack + overlay");
    assert_eq!(engine.layers_applied, 1);
    let locate = engine
        .locate_json(&firmware_locate_request((52.5200, 13.4000), None, 10.0))
        .unwrap();
    let (name, speed) = assert_firmware_locate_contract(&locate).unwrap();
    assert_eq!(name.as_deref(), Some("New Road"));
    assert_eq!(speed.as_deref(), Some("50"));

    let target_manifest_path = dir.path().join("target-manifest.json");
    let target_manifest = manifest("test", "C", "cfg", "input", &next_records, "").unwrap();
    write_manifest(&target_manifest_path, &target_manifest).unwrap();
    assert!(Engine::load(&pack, Some(&layers), Some(&target_manifest_path)).is_ok());

    let mut other = PackBuilder::new();
    other.add_name(100, "Other Road");
    let oa = other.add_node(1, 52.5200, 13.4000);
    let oc = other.add_node(2, 52.5300, 13.4200);
    other.add_two_way(10, 11, oa, oc, 100, 200, 30);
    let other_records = other.build_records();
    let other_delta = diff_records(&other_records, &other_records).unwrap();
    let mismatch_layers = dir.path().join("mismatch-layers");
    fs::create_dir_all(&mismatch_layers).unwrap();
    write_delta(&mismatch_layers.join("001.srdelta"), &other_delta).unwrap();
    let err = Engine::load(&pack, Some(&mismatch_layers), None).unwrap_err();
    assert!(
        err.contains("source root") || err.contains("overlay") || err.contains("base->target"),
        "{err}"
    );
}

#[test]
fn cli_check_and_bench_work_on_all_pack_formats() {
    let dir = TempDir::new("cli-pack3");
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    let len = geo::haversine_m(52.5200, 13.4000, 52.5210, 13.4020).round() as u32;
    b.add_two_way(10, 11, a, c, 100, len, 30);
    let records = b.build_records();
    let pack2 = write_engine_pack(dir.path(), "base2.pack", &records);
    let (pack3_path, _) = write_engine_pack3(dir.path(), "base3.pack", &records);
    let (row_pack_path, _) = write_engine_row_pack(dir.path(), "base.rowpack", &records);
    let pairs = dir.path().join("pairs.txt");
    fs::write(&pairs, "52.5200 13.4000 52.5210 13.4020\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_scootie-router");
    for pack in [&pack2, &pack3_path, &row_pack_path] {
        let check = Command::new(bin)
            .args(["check", "--pack"])
            .arg(pack)
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "check failed for {}: {}",
            pack.display(),
            String::from_utf8_lossy(&check.stderr)
        );
        assert!(String::from_utf8_lossy(&check.stdout).contains("ok "));

        let bench = Command::new(bin)
            .args(["bench", "--pack"])
            .arg(pack)
            .args(["--pairs"])
            .arg(&pairs)
            .output()
            .unwrap();
        assert!(
            bench.status.success(),
            "bench failed for {}: {}",
            pack.display(),
            String::from_utf8_lossy(&bench.stderr)
        );
        let stdout = String::from_utf8_lossy(&bench.stdout);
        assert!(stdout.contains("loaded "), "{stdout}");
        assert!(stdout.contains("routed 1/1 pairs"), "{stdout}");
    }
}

#[test]
fn cli_check_and_help_return_proper_exit_codes() {
    let dir = TempDir::new("cli");
    let mut b = PackBuilder::new();
    b.add_name(100, "Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, c, 100, 100));
    let pack = write_engine_pack(dir.path(), "base.pack", &b.build_records());

    let bin = env!("CARGO_BIN_EXE_scootie-router");
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("serve"));
    assert_eq!(scootie_router::applet_main(vec!["--help".to_string()]), 0);
    assert_eq!(
        scootie_router::applet_main(vec!["scootie-router".to_string(), "--help".to_string()]),
        0
    );

    let ok = Command::new(bin)
        .args(["check", "--pack"])
        .arg(&pack)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stdout).contains("ok "));

    let bad = Command::new(bin)
        .args(["check", "--pack"])
        .arg(dir.path().join("missing.pack"))
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

fn send_http_request(
    stream: &mut TcpStream,
    method: &str,
    path: &str,
    body: &str,
    connection: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    read_http_response(stream)
}

fn read_http_response(stream: &mut TcpStream) -> (u16, HashMap<String, String>, Vec<u8>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).expect("read response header");
        assert_eq!(n, 1, "unexpected EOF while reading response headers");
        head.push(byte[0]);
        assert!(head.len() < 64 * 1024);
    }
    let head_text = String::from_utf8_lossy(&head);
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .expect("Content-Length header")
        .parse()
        .unwrap();
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).unwrap();
    (status, headers, body)
}

#[test]
fn http_keep_alive_route_and_locate_match_contract() {
    let engine = Arc::new(simple_two_way_engine());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = Arc::clone(&shutdown);
    let engine_thread = Arc::clone(&engine);
    let handle = thread::spawn(move || {
        server::serve(listener, engine_thread, shutdown_thread).unwrap();
    });
    thread::sleep(Duration::from_millis(30));

    let mut stream = TcpStream::connect(addr).unwrap();
    let locate_body = firmware_locate_request((52.5205, 13.4010), Some(90.0), 25.0).to_string();
    let (status, headers, body) =
        send_http_request(&mut stream, "POST", "/locate", &locate_body, "keep-alive");
    assert_eq!(status, 200);
    assert!(headers
        .get("content-type")
        .unwrap()
        .contains("application/json"));
    let locate_json: Value = serde_json::from_slice(&body).unwrap();
    let (name, speed) = assert_firmware_locate_contract(&locate_json).unwrap();
    assert_eq!(name.as_deref(), Some("Main Street"));
    assert_eq!(speed.as_deref(), Some("30"));

    // Same TCP connection serves the route request.
    let route_body = firmware_route_request(
        (52.5200, 13.4000),
        (52.5210, 13.4020),
        Some(45.0),
        Some(0.5),
    )
    .to_string();
    let (status, headers, body) =
        send_http_request(&mut stream, "POST", "/route", &route_body, "keep-alive");
    assert_eq!(status, 200);
    assert!(headers.contains_key("content-length"));
    let route_json: Value = serde_json::from_slice(&body).unwrap();
    assert_firmware_route_contract(&route_json);

    // Malformed JSON returns a 4xx JSON error without panicking.
    let (status, _headers, body) =
        send_http_request(&mut stream, "POST", "/route", "{not json", "keep-alive");
    assert_eq!(status, 400);
    let err_json: Value = serde_json::from_slice(&body).unwrap();
    assert!(err_json["error"].is_string());

    // Unknown path returns 404.
    let (status, _headers, _body) = send_http_request(&mut stream, "POST", "/nope", "{}", "close");
    assert_eq!(status, 404);
    drop(stream);

    // A fresh connection also works (multiple clients).
    let mut stream2 = TcpStream::connect(addr).unwrap();
    let (status, _headers, body) =
        send_http_request(&mut stream2, "POST", "/locate", &locate_body, "close");
    assert_eq!(status, 200);
    let _: Value = serde_json::from_slice(&body).unwrap();
    drop(stream2);

    shutdown.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn http_slow_connections_do_not_block_new_requests_and_lines_are_bounded() {
    let engine = Arc::new(simple_two_way_engine());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_thread = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        server::serve(listener, engine, shutdown_thread).unwrap();
    });
    thread::sleep(Duration::from_millis(30));

    let mut slow = Vec::new();
    for _ in 0..3 {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .write_all(b"POST /route HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .unwrap();
        stream.flush().unwrap();
        slow.push(stream);
    }

    let locate_body = firmware_locate_request((52.5205, 13.4010), Some(90.0), 25.0).to_string();
    let started = Instant::now();
    let mut stream = TcpStream::connect(addr).unwrap();
    let (status, _headers, body) =
        send_http_request(&mut stream, "POST", "/locate", &locate_body, "close");
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "new request starved by slow connections: {:?}",
        started.elapsed()
    );
    let _: Value = serde_json::from_slice(&body).unwrap();

    // An oversized line without a newline is rejected without unbounded buffering.
    let mut huge = TcpStream::connect(addr).unwrap();
    huge.write_all(&vec![b'A'; 12_000]).unwrap();
    huge.flush().unwrap();
    let (status, _headers, _body) = read_http_response(&mut huge);
    assert_eq!(status, 400);

    drop(stream);
    drop(huge);
    drop(slow);
    shutdown.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn graph_rejects_inconsistent_node_adjacency() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Street");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, c, 100, 100));
    let mut records = b.build_records();
    // Remove the node record; edge references missing node.
    records.retain(|r| !(r.kind == RecordKind::Node && r.key == 1));
    assert!(Graph::build(records.clone()).is_err());
    let err = Engine::from_records(records).err().unwrap();
    assert!(err.contains("missing from node"), "{err}");
}

#[test]
fn graph_loads_edge_signs_for_base_edges() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Straight Road");
    let a = b.add_node(1, 52.5200, 13.4000);
    let c = b.add_node(2, 52.5210, 13.4020);
    b.add_edge(EdgeSpec::new(10, a, c, 100, 100));
    let signs = vec![
        EdgeSign {
            sign_type: sign_type::EXIT_NUMBER,
            is_route_number: false,
            tagged: false,
            text: "7".to_string(),
        },
        EdgeSign {
            sign_type: sign_type::GUIDE_TOWARD,
            is_route_number: false,
            tagged: false,
            text: "Erkner".to_string(),
        },
    ];
    let mut records = b.build_records();
    records.push(
        EdgeSignRecord {
            edge_key: 10,
            signs: signs.clone(),
        }
        .raw(),
    );
    let mut bad = records.clone();
    let graph = Graph::build(records).expect("graph with signs");
    let idx = graph.edges.iter().position(|e| e.key == 10).unwrap() as u32;
    assert_eq!(graph.signs_for_edge(idx), signs.as_slice());
    assert_eq!(graph.signs_for_edge(u32::MAX), &[]);
    assert!(graph.names.contains_key(&100));
    assert_eq!(graph.names.len(), 1);

    bad.push(
        EdgeSignRecord {
            edge_key: 999,
            signs,
        }
        .raw(),
    );
    let err = Graph::build(bad).err().unwrap();
    assert!(err.contains("missing edge"), "{err}");
}

fn not_thru_route_fixture(flags: u32) -> Graph {
    let mut b = PackBuilder::new();
    b.add_name(100, "Region Road");
    b.add_name(101, "Alternate Road");
    let n1 = b.add_node(1, 52.5200, 13.4000);
    let n2 = b.add_node(2, 52.5210, 13.4000);
    let n3 = b.add_node(3, 52.5220, 13.4000);
    let n4 = b.add_node(4, 52.5230, 13.4000);
    let n5 = b.add_node(5, 52.5215, 13.4100);
    let n6 = b.add_node(6, 52.5240, 13.4000);
    b.add_two_way(10, 11, n1, n2, 100, 100, 50);
    b.add_two_way(20, 21, n2, n3, 100, 100, 50);
    b.add_two_way(30, 31, n3, n4, 100, 100, 50);
    b.add_two_way(40, 41, n4, n6, 100, 100, 50);
    b.add_two_way(50, 51, n1, n5, 101, 400, 50);
    b.add_two_way(60, 61, n5, n6, 101, 400, 50);
    for edge in &mut b.edges {
        if matches!(edge.key, 20 | 21 | 30 | 31) {
            edge.flags = flags;
        }
    }
    Graph::build(b.build_records()).expect("not-thru graph")
}

fn route_between_fixture_edges(graph: &Graph, start_key: u64, goal_key: u64) -> Vec<u64> {
    let start = graph
        .edges
        .iter()
        .position(|edge| edge.key == start_key)
        .unwrap() as u32;
    let goal = graph
        .edges
        .iter()
        .position(|edge| edge.key == goal_key)
        .unwrap() as u32;
    let start_edge = &graph.edges[start as usize];
    let goal_edge = &graph.edges[goal as usize];
    let starts = vec![SnapCandidate {
        edge_idx: start,
        fraction: 0.0,
        distance_m: 0.0,
        snap_lat: graph.nodes[start_edge.from as usize].lat(),
        snap_lon: graph.nodes[start_edge.from as usize].lon(),
        snap_heading: start_edge.start_heading as f64,
    }];
    let goals = vec![SnapCandidate {
        edge_idx: goal,
        fraction: 1.0,
        distance_m: 0.0,
        snap_lat: graph.nodes[goal_edge.to as usize].lat(),
        snap_lon: graph.nodes[goal_edge.to as usize].lon(),
        snap_heading: goal_edge.end_heading as f64,
    }];
    let costing = CostModel::new(CostingOptions::default());
    search::find_route(graph, &costing, &starts, &goals)
        .expect("route")
        .steps
        .iter()
        .map(|step| graph.edges[step.edge_idx as usize].way_id)
        .collect()
}

#[test]
fn not_thru_pruning_selects_through_alternate_in_both_search_directions() {
    let plain = not_thru_route_fixture(0);
    assert_eq!(
        route_between_fixture_edges(&plain, 10, 40),
        [10, 20, 30, 40]
    );

    let pruned = not_thru_route_fixture(edge_flags::NOT_THRU);
    let path = route_between_fixture_edges(&pruned, 10, 40);
    assert!(!path.contains(&20) && !path.contains(&30), "{path:?}");
    assert!(path.contains(&50) && path.contains(&60), "{path:?}");
}

#[test]
fn not_thru_edge_can_settle_to_connect_search_trees() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Crossing Road");
    let n1 = b.add_node(1, 52.5200, 13.4000);
    let n2 = b.add_node(2, 52.5210, 13.4000);
    let n3 = b.add_node(3, 52.5220, 13.4000);
    let n4 = b.add_node(4, 52.5230, 13.4000);
    b.add_two_way(10, 11, n1, n2, 100, 100, 50);
    b.add_two_way(20, 21, n2, n3, 100, 100, 50);
    b.add_two_way(30, 31, n3, n4, 100, 100, 50);
    for edge in &mut b.edges {
        if matches!(edge.key, 20 | 21) {
            edge.flags = edge_flags::NOT_THRU;
        }
    }
    let graph = Graph::build(b.build_records()).expect("crossing graph");
    assert_eq!(route_between_fixture_edges(&graph, 10, 30), [10, 20, 30]);
}

#[test]
fn shortcut_contraction_uses_initial_restriction_anchors() {
    fn shortcut_count(flag_for: impl Fn(u64) -> u32) -> usize {
        let mut b = PackBuilder::new();
        b.add_name(100, "Arterial");
        let n1 = b.add_node(1, 52.5200, 13.4000);
        let n2 = b.add_node(2, 52.5210, 13.4000);
        let n3 = b.add_node(3, 52.5220, 13.4000);
        b.add_two_way(10, 11, n1, n2, 100, 100, 50);
        b.add_two_way(20, 21, n2, n3, 100, 100, 50);
        for edge in &mut b.edges {
            edge.road_class = road_class::SECONDARY;
            edge.flags = flag_for(edge.key);
        }
        let graph = Graph::build(b.build_records()).expect("shortcut graph");
        graph.edges.len() - graph.base_edge_count
    }

    let valid = edge_flags::INITIAL_RESTRICTIONS_VALID;
    // Way 1419698916 has initial end_res=truck and complex=1, although
    // GraphValidator later clears the final end anchor.
    assert_eq!(
        shortcut_count(|key| {
            valid
                | if key == 20 {
                    edge_flags::INITIAL_END_RESTRICTION | edge_flags::COMPLEX_RESTRICTION
                } else {
                    0
                }
        }),
        0
    );
    // A via-only complex edge has no initial start/end anchor and must contract.
    assert!(shortcut_count(|_| valid | edge_flags::COMPLEX_RESTRICTION) > 0);
    // Final routing anchors do not replace an authoritative initial zero.
    assert!(
        shortcut_count(|key| {
            valid
                | if key == 20 {
                    edge_flags::END_RESTRICTION
                } else {
                    0
                }
        }) > 0
    );
    // Initial anchors on opposing edges are not EdgesMatch inputs.
    assert!(
        shortcut_count(|key| {
            valid
                | if key == 21 {
                    edge_flags::INITIAL_END_RESTRICTION
                } else {
                    0
                }
        }) > 0
    );
    // Old packs have no validity bit and retain their final-flag behavior.
    assert_eq!(
        shortcut_count(|key| {
            if key == 20 {
                edge_flags::END_RESTRICTION
            } else {
                0
            }
        }),
        0
    );
}

#[test]
fn shortcut_not_thru_comes_only_from_its_first_directed_edge() {
    fn shortcut_flags(first_not_thru: bool, last_not_thru: bool) -> Vec<u32> {
        let mut b = PackBuilder::new();
        b.add_name(100, "Arterial");
        let n1 = b.add_node(1, 52.5200, 13.4000);
        let n2 = b.add_node(2, 52.5210, 13.4000);
        let n3 = b.add_node(3, 52.5220, 13.4000);
        b.add_two_way(10, 11, n1, n2, 100, 100, 50);
        b.add_two_way(20, 21, n2, n3, 100, 100, 50);
        for edge in &mut b.edges {
            edge.road_class = road_class::SECONDARY;
            if (edge.key == 10 && first_not_thru) || (edge.key == 20 && last_not_thru) {
                edge.flags = edge_flags::NOT_THRU;
            }
        }
        let graph = Graph::build(b.build_records()).expect("shortcut graph");
        graph.edges[graph.base_edge_count..]
            .iter()
            .map(|edge| edge.flags & edge_flags::NOT_THRU)
            .collect()
    }

    let first = shortcut_flags(true, false);
    assert_eq!(
        first
            .iter()
            .filter(|&&flag| flag & edge_flags::NOT_THRU != 0)
            .count(),
        1
    );
    assert!(shortcut_flags(false, true)
        .iter()
        .all(|&flag| flag & edge_flags::NOT_THRU == 0));
}

#[test]
fn loop_intersection_is_not_a_synthetic_split() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Loop Road");
    let a = b.add_node(1, 52.5200, 13.4000);
    let bn = b.add_node(2, 52.5210, 13.4000);
    let c = b.add_node(3, 52.5200, 13.4010);
    b.add_two_way(10, 11, a, bn, 100, 100, 50);
    b.add_two_way(20, 21, bn, c, 100, 100, 50);
    b.add_two_way(30, 31, c, a, 100, 100, 50);
    for edge in &mut b.edges {
        edge.way_id = 500;
    }
    b.set_turn(
        bn,
        10,
        20,
        TurnCell {
            turn_type: turn_type::RIGHT,
            stop_impact: 3,
            edge_to_right: false,
            edge_to_left: false,
            forbidden: false,
        },
    );

    let graph = Graph::build(b.build_records()).expect("graph");
    let node_idx = graph.nodes.iter().position(|node| node.key == bn).unwrap() as u32;
    assert!(!graph.nodes[node_idx as usize].synthetic_split);
    let incoming = graph.edges.iter().position(|edge| edge.key == 10).unwrap() as u32;
    let outgoing = graph.edges.iter().position(|edge| edge.key == 20).unwrap() as u32;
    let node = &graph.nodes[node_idx as usize];
    let cell = node.turn_cell(
        graph.edges[incoming as usize].to_in_idx as usize,
        graph.edges[outgoing as usize].from_out_idx as usize,
    );
    let costing = CostModel::new(CostingOptions::default());
    let transition = costing.transition_cost(&graph, incoming, outgoing, node_idx, cell);
    assert!(transition.cost > 0.0, "{transition:?}");
}

#[test]
fn local_order_uses_llindex_and_opposing_access_without_reindexing_turns() {
    let mut b = PackBuilder::new();
    b.add_name(100, "Main Street");
    let center = b.add_node(1, 52.5200, 13.4000);
    let a = b.add_node(2, 52.5210, 13.4000);
    let c = b.add_node(3, 52.5200, 13.4010);
    let d = b.add_node(4, 52.5190, 13.4000);
    b.add_two_way(10, 11, center, a, 100, 100, 50);
    b.add_two_way(20, 21, center, c, 100, 100, 50);
    b.add_two_way(30, 31, center, d, 100, 100, 50);
    for edge in &mut b.edges {
        edge.llindex = match edge.key {
            10 | 11 => 30,
            20 | 21 => 10,
            30 | 31 => 20,
            _ => unreachable!(),
        };
        if matches!(edge.key, 20 | 21) {
            if edge.key == 20 {
                edge.access_forward = 0;
            } else {
                edge.access_reverse = 0;
            }
        }
    }
    let graph = Graph::build(b.build_records()).expect("graph");
    let center_idx = graph
        .nodes
        .iter()
        .position(|node| node.key == center)
        .unwrap() as u32;
    let keys = |indices: &[u32]| {
        indices
            .iter()
            .map(|&idx| graph.edges[idx as usize].key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keys(&graph.nodes[center_idx as usize].outgoing),
        [10, 20, 30]
    );
    assert_eq!(keys(graph.ordered_outgoing(center_idx)), [30, 10, 20]);
    assert_eq!(keys(graph.ordered_incoming(center_idx)), [31, 11, 21]);
    let edge30 = graph.edges.iter().find(|edge| edge.key == 30).unwrap();
    assert_eq!(edge30.from_out_idx, 2);
}

#[allow(dead_code)]
fn _api_error_type_check(err: ApiError) -> (u16, String) {
    (err.status, err.message)
}
