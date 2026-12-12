//! On-device Valhalla turn-by-turn routing client and progress tracker.
//!
//! Queries the local Valhalla daemon (`http://127.0.0.1:8002/route`) off the UI
//! thread with `costing = "motor_scooter"` and `shape_format = "polyline6"`,
//! decodes the polyline6 geometry and maneuvers, tracks along-route progress,
//! triggers bounded off-route reroutes, and degrades cleanly when Valhalla or
//! `/data/valhalla/tiles.tar` is absent.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Default on-device Valhalla HTTP route endpoint.
pub const DEFAULT_VALHALLA_URL: &str = "http://127.0.0.1:8002/route";
/// Mounted `.scootiemap` Valhalla `tile_dir` (level 2 local tiles).
pub const VALHALLA_TILE_DIR: &str = "/run/maps/valhalla/2";
/// Legacy on-device Valhalla tile archive fallback.
pub const VALHALLA_TILES_PATH: &str = "/data/valhalla/tiles.tar";

/// True when either the mounted `.scootiemap` `tile_dir` or legacy `tiles.tar` is present.
pub fn valhalla_tiles_present() -> bool {
    std::fs::metadata(VALHALLA_TILE_DIR)
        .map(|m| m.is_dir())
        .unwrap_or(false)
        || std::fs::metadata(VALHALLA_TILES_PATH)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
}

/// Minimum movement (m) before re-querying Valhalla `/locate` for road/speed context.
const LOCATE_MIN_MOVE_M: f64 = 15.0;
/// Minimum interval between Valhalla `/locate` requests.
const LOCATE_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// Backoff when `/locate` fails (e.g. no maps installed -> Valhalla gated down).
const LOCATE_FAILURE_BACKOFF: Duration = Duration::from_secs(30);

/// Distance off the active route polyline before requesting a reroute.
pub const OFF_ROUTE_THRESHOLD_M: f64 = 50.0;
/// Remaining distance at which the rider is considered arrived.
pub const ARRIVAL_THRESHOLD_M: f64 = 25.0;
/// Minimum interval between automatic off-route reroutes.
pub const REROUTE_COOLDOWN: Duration = Duration::from_secs(10);
/// Initial retry backoff when Valhalla is unreachable or warming up.
const RETRY_BACKOFF_MIN: Duration = Duration::from_secs(5);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Short timeouts so a wedged or absent daemon never stalls routing recovery.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Geographic coordinate (WGS-84 degrees).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatLng {
    pub lat: f64,
    pub lon: f64,
}

impl LatLng {
    pub fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }

    pub fn is_valid(self) -> bool {
        self.lat.is_finite()
            && self.lon.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lon)
            && (self.lat != 0.0 || self.lon != 0.0)
    }

    /// Great-circle distance in metres (Haversine).
    pub fn distance_m(self, other: LatLng) -> f64 {
        const EARTH_RADIUS_M: f64 = 6_371_000.0;
        let lat1 = self.lat.to_radians();
        let lat2 = other.lat.to_radians();
        let d_lat = (other.lat - self.lat).to_radians();
        let d_lon = (other.lon - self.lon).to_radians();
        let a = (d_lat / 2.0).sin().powi(2)
            + lat1.cos() * lat2.cos() * (d_lon / 2.0).sin().powi(2);
        let c = 2.0 * a.max(0.0).sqrt().atan2((1.0 - a).max(0.0).sqrt());
        EARTH_RADIUS_M * c
    }
}

/// One parsed maneuver from a Valhalla trip leg.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteManeuver {
    /// UI maneuver kind matching `ui/map.slint::ManeuverGlyph`.
    pub kind: &'static str,
    pub distance_m: f64,
    pub duration_s: f64,
    pub begin_shape_index: usize,
    pub instruction: String,
    pub street_name: String,
    pub is_start: bool,
    pub roundabout_exit: Option<u32>,
}

/// One decoded single-leg Valhalla route.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub waypoints: Vec<LatLng>,
    pub maneuvers: Vec<RouteManeuver>,
    pub distance_m: f64,
    pub duration_s: f64,
    pub geojson: String,
}

impl Route {
    pub fn is_valid(&self) -> bool {
        self.waypoints.len() >= 2 && !self.maneuvers.is_empty()
    }
}

/// Evaluated live progress along an active [`Route`].
#[derive(Clone, Debug, PartialEq)]
pub struct RouteProgress {
    pub segment_idx: usize,
    pub off_route_m: f64,
    pub off_route: bool,
    pub remaining_m: f64,
    pub remaining_s: f64,
    pub maneuver: &'static str,
    pub maneuver_m: f64,
    pub instruction: String,
    pub street_name: String,
    pub arrived: bool,
}

/// Road name + speed limit snapped from local Valhalla `/locate`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoadContext {
    pub road_name: Option<String>,
    pub speed_limit: Option<String>,
}

/// Live navigation snapshot consumed by the UI and map worker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NavState {
    pub active: bool,
    pub route_geojson: Option<String>,
    pub maneuver: String,
    pub maneuver_m: i64,
    pub remaining_m: i64,
    pub remaining_s: i64,
    pub instruction: String,
    pub arrived: bool,
    pub routing_unavailable: bool,
    pub routing_status: String,
    pub current_road_name: Option<String>,
    pub current_speed_limit: Option<String>,
}

/// Input fed into [`RoutingWorker::submit`] whenever GPS or destination changes.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingInput {
    pub destination: Option<(LatLng, String)>,
    pub position: Option<LatLng>,
    pub heading: Option<f64>,
    pub has_fix: bool,
}

/// Decode a Google Polyline6 string (precision 6, used by Valhalla).
pub fn decode_polyline6(encoded: &str) -> Vec<LatLng> {
    let bytes = encoded.as_bytes();
    let len = bytes.len();
    let mut points = Vec::new();
    let mut index = 0usize;
    let mut lat: i64 = 0;
    let mut lon: i64 = 0;

    while index < len {
        let Some(d_lat) = decode_varint(bytes, &mut index) else {
            break;
        };
        let Some(d_lon) = decode_varint(bytes, &mut index) else {
            break;
        };
        lat += d_lat;
        lon += d_lon;
        points.push(LatLng {
            lat: lat as f64 / 1e6,
            lon: lon as f64 / 1e6,
        });
    }
    points
}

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

/// Map a Valhalla maneuver type code (1..=38) to the Slint `ManeuverGlyph` kind.
pub fn map_valhalla_maneuver(code: i64) -> &'static str {
    match code {
        // kStart / kStartRight / kStartLeft
        1 => "straight",
        2 => "turn-right",
        3 => "turn-left",
        // kDestination / kDestinationRight / kDestinationLeft
        4..=6 => "arrive",
        // kBecomes / kContinue / kRampStraight
        7 | 8 | 17 | 22 => "straight",
        9 => "turn-slight-right",
        10 | 18 => "turn-right",
        11 => "turn-sharp-right",
        12 => "u-turn-right",
        13 => "u-turn-left",
        14 => "turn-sharp-left",
        15 | 19 => "turn-left",
        16 => "turn-slight-left",
        20 => "turn-slight-right",
        21 => "turn-slight-left",
        23 => "keep-right",
        24 => "keep-left",
        25 | 37 | 38 => "merge",
        26 => "roundabout",
        27 => "roundabout-exit",
        _ => "straight",
    }
}

/// Build the Valhalla `/route` JSON request payload (`motor_scooter`, polyline6).
pub fn build_route_request(from: LatLng, to: LatLng, heading: Option<f64>) -> Value {
    let mut origin = json!({
        "lat": from.lat,
        "lon": from.lon,
        "radius": 50,
    });
    if let Some(h) = heading.filter(|h| h.is_finite() && *h >= 0.0) {
        origin["heading"] = json!(h.rem_euclid(360.0));
        origin["heading_tolerance"] = json!(45);
    }
    let destination = json!({
        "lat": to.lat,
        "lon": to.lon,
        "radius": 150,
        "type": "break",
    });
    json!({
        "costing": "motor_scooter",
        "costing_options": {
            "motor_scooter": {
                "avoid_bad_surfaces": 0.5
            }
        },
        "locations": [origin, destination],
        "units": "kilometers",
        "language": "en-US",
        "shape_format": "polyline6",
        "directions_options": {
            "units": "kilometers",
            "language": "en-US"
        }
    })
}

/// Serialize route waypoints as a GeoJSON FeatureCollection for `scootie_map::style::compose`.
pub fn route_to_geojson(waypoints: &[LatLng]) -> String {
    let coords: Vec<[f64; 2]> = waypoints.iter().map(|p| [p.lon, p.lat]).collect();
    json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "properties": {},
            "geometry": {
                "type": "LineString",
                "coordinates": coords
            }
        }]
    })
    .to_string()
}

/// Parse a Valhalla `/route` JSON response into a [`Route`].
pub fn parse_route_response(data: &[u8]) -> Result<Route, String> {
    let root: Value = serde_json::from_slice(data).map_err(|e| format!("invalid json: {e}"))?;
    let leg = root
        .get("trip")
        .and_then(|t| t.get("legs"))
        .and_then(|l| l.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| "missing trip.legs[0] in Valhalla response".to_string())?;

    let shape = leg
        .get("shape")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "missing leg shape".to_string())?;
    let waypoints = decode_polyline6(shape);
    if waypoints.len() < 2 {
        return Err("route shape has fewer than 2 points".to_string());
    }

    let summary = leg.get("summary");
    let distance_m = summary
        .and_then(|s| s.get("length"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        * 1000.0;
    let duration_s = summary
        .and_then(|s| s.get("time"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let mut maneuvers = Vec::new();
    if let Some(arr) = leg.get("maneuvers").and_then(|m| m.as_array()) {
        for obj in arr {
            let code = obj.get("type").and_then(|v| v.as_i64()).unwrap_or(0);
            let street_name = obj
                .get("street_names")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .or_else(|| {
                    obj.get("begin_street_names")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                })
                .unwrap_or("")
                .to_string();
            let instruction = obj
                .get("instruction")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let begin_shape_index = obj
                .get("begin_shape_index")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let roundabout_exit = if code == 26 {
                obj.get("roundabout_exit_count")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
            } else {
                None
            };
            maneuvers.push(RouteManeuver {
                kind: map_valhalla_maneuver(code),
                distance_m: obj.get("length").and_then(|v| v.as_f64()).unwrap_or(0.0) * 1000.0,
                duration_s: obj.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0),
                begin_shape_index,
                instruction,
                street_name,
                is_start: (1..=3).contains(&code),
                roundabout_exit,
            });
        }
    }

    let geojson = route_to_geojson(&waypoints);
    let route = Route {
        waypoints,
        maneuvers,
        distance_m,
        duration_s,
        geojson,
    };
    if !route.is_valid() {
        return Err("route has no maneuvers".to_string());
    }
    Ok(route)
}

/// Project `point` onto segment `[a, b]` using a local equirectangular frame
/// (`cos(lat)` longitude scaling), clamped to `[0, 1]`.
pub fn closest_point_on_segment(point: LatLng, a: LatLng, b: LatLng) -> LatLng {
    let cos_lat = point.lat.to_radians().cos().max(1e-6);
    let dx = (b.lon - a.lon) * cos_lat;
    let dy = b.lat - a.lat;
    let len_sq = dx * dx + dy * dy;
    if len_sq < 1e-18 {
        return a;
    }
    let px = (point.lon - a.lon) * cos_lat;
    let py = point.lat - a.lat;
    let t = ((px * dx + py * dy) / len_sq).clamp(0.0, 1.0);
    LatLng {
        lat: a.lat + t * dy,
        lon: a.lon + t * (dx / cos_lat),
    }
}

/// Find the closest snapped point on a route polyline: `(snapped, segment_idx, distance_m)`.
pub fn closest_point_on_route(pos: LatLng, waypoints: &[LatLng]) -> (LatLng, usize, f64) {
    if waypoints.len() < 2 {
        return (pos, 0, f64::INFINITY);
    }
    let mut best_pt = waypoints[0];
    let mut best_idx = 0usize;
    let mut best_dist = pos.distance_m(best_pt);

    for (i, pair) in waypoints.windows(2).enumerate() {
        let proj = closest_point_on_segment(pos, pair[0], pair[1]);
        let dist = pos.distance_m(proj);
        if dist < best_dist {
            best_dist = dist;
            best_pt = proj;
            best_idx = i;
        }
    }
    (best_pt, best_idx, best_dist)
}

/// Compute along-route distance from `snapped` on `segment_idx` to `target_shape_idx`.
fn along_route_distance(
    snapped: LatLng,
    waypoints: &[LatLng],
    segment_idx: usize,
    target_shape_idx: usize,
) -> f64 {
    if waypoints.len() < 2 || segment_idx >= waypoints.len() - 1 || target_shape_idx <= segment_idx
    {
        return 0.0;
    }
    let end = target_shape_idx.min(waypoints.len() - 1);
    let mut dist = snapped.distance_m(waypoints[segment_idx + 1]);
    for i in (segment_idx + 1)..end {
        dist += waypoints[i].distance_m(waypoints[i + 1]);
    }
    dist
}

/// Evaluate live turn-by-turn progress along `route` for `pos`.
pub fn evaluate_progress(route: &Route, pos: LatLng) -> RouteProgress {
    let (snapped, segment_idx, off_route_m) = closest_point_on_route(pos, &route.waypoints);
    let last_idx = route.waypoints.len().saturating_sub(1);
    let remaining_m = along_route_distance(snapped, &route.waypoints, segment_idx, last_idx);
    let remaining_s = if route.distance_m > 1.0 {
        (remaining_m / route.distance_m).clamp(0.0, 1.0) * route.duration_s
    } else {
        0.0
    };
    let arrived = remaining_m <= ARRIVAL_THRESHOLD_M;
    let off_route = off_route_m > OFF_ROUTE_THRESHOLD_M;
    let hide_start = segment_idx > 0;

    let upcoming = route
        .maneuvers
        .iter()
        .find(|m| m.begin_shape_index >= segment_idx && !(hide_start && m.is_start))
        .or_else(|| route.maneuvers.last());

    let (maneuver, maneuver_m, instruction, street_name) = match upcoming {
        Some(m) => {
            let dist = if m.begin_shape_index <= segment_idx {
                0.0
            } else {
                along_route_distance(snapped, &route.waypoints, segment_idx, m.begin_shape_index)
            };
            (
                m.kind,
                dist,
                m.instruction.clone(),
                m.street_name.clone(),
            )
        }
        None => ("straight", remaining_m, String::new(), String::new()),
    };

    RouteProgress {
        segment_idx,
        off_route_m,
        off_route,
        remaining_m,
        remaining_s,
        maneuver: if arrived { "arrive" } else { maneuver },
        maneuver_m: if arrived { 0.0 } else { maneuver_m },
        instruction,
        street_name,
        arrived,
    }
}

/// Format metres for the compact navigation HUD (`120 m`, `1.4 km`).
pub fn format_distance_m(meters: i64) -> String {
    let m = meters.max(0);
    if m >= 1000 {
        format!("{:.1} km", m as f64 / 1000.0)
    } else {
        format!("{m} m")
    }
}

/// Format remaining duration in seconds (`1 min`, `14 min`, `1 h 12 m`).
pub fn format_duration_s(seconds: i64) -> String {
    let s = seconds.max(0);
    if s == 0 {
        return String::new();
    }
    let mins = (s + 30) / 60;
    if mins < 1 {
        "1 min".to_string()
    } else if mins < 60 {
        format!("{mins} min")
    } else {
        let h = mins / 60;
        let rem = mins % 60;
        if rem == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {rem} m")
        }
    }
}

/// Parse an `http://host[:port][/path]` URL into `(host_port, host_header, path)`.
fn parse_http_url(url: &str) -> Result<(String, String, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported Valhalla URL scheme (expected http://): {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/route"),
    };
    if authority.is_empty() {
        return Err("empty Valhalla host".to_string());
    }
    let host_port = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let path = if path.is_empty() { "/route" } else { path };
    Ok((host_port, authority.to_string(), path.to_string()))
}

/// Upper bounds on Valhalla HTTP response sizes to prevent runaway allocations.
const MAX_RESPONSE_HEADERS_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Read one `\n`-terminated line from `reader`, bounded to `max_len` bytes.
fn read_http_line(reader: &mut impl BufRead, max_len: usize) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read response: {e}")),
        };
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(line))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len() + take > max_len {
                return Err("HTTP header line too long".to_string());
            }
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(line));
        }
        let take = available.len();
        if line.len() + take > max_len {
            return Err("HTTP header line too long".to_string());
        }
        line.extend_from_slice(available);
        reader.consume(take);
    }
}

/// Read an HTTP/1.1 `Transfer-Encoding: chunked` body without waiting for EOF.
fn read_chunked_body(reader: &mut impl BufRead, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(size_bytes) = read_http_line(reader, 4096)? else {
            return Err("truncated chunked response".to_string());
        };
        if !size_bytes.ends_with(b"\n") {
            return Err("truncated chunked response".to_string());
        }
        let size_line = std::str::from_utf8(trim_crlf(&size_bytes))
            .map_err(|_| "invalid chunk size encoding".to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16)
            .map_err(|_| format!("invalid chunk size: {size_line}"))?;
        if size == 0 {
            // Consume optional trailer headers and terminating blank line.
            loop {
                match read_http_line(reader, 8192)? {
                    None => break,
                    Some(trailer) if trim_crlf(&trailer).is_empty() => break,
                    Some(_) => {}
                }
            }
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err("Valhalla response too large".to_string());
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader
            .read_exact(&mut out[start..start + size])
            .map_err(|_| "truncated chunk payload".to_string())?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| "truncated chunk payload".to_string())?;
        if crlf != *b"\r\n" {
            return Err("malformed chunk terminator".to_string());
        }
    }
    Ok(out)
}

/// Read a single HTTP/1.1 response honoring `Content-Length` and chunked framing
/// so keep-alive servers (such as Valhalla's `prime_server`) do not stall until
/// `SO_RCVTIMEO` waiting for EOF.
fn read_http_response(reader: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let Some(status_bytes) = read_http_line(reader, MAX_RESPONSE_HEADERS_BYTES)? else {
        return Err("malformed HTTP response (missing headers)".to_string());
    };
    if !status_bytes.ends_with(b"\n") {
        return Err("malformed HTTP response (missing headers)".to_string());
    }
    let mut header_bytes = status_bytes.len();
    let status_line = String::from_utf8_lossy(trim_crlf(&status_bytes));
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);

    let mut chunked = false;
    let mut content_length: Option<usize> = None;

    loop {
        let remaining = MAX_RESPONSE_HEADERS_BYTES.saturating_sub(header_bytes);
        if remaining == 0 {
            return Err("HTTP response headers too large".to_string());
        }
        let Some(line) = read_http_line(reader, remaining)? else {
            return Err("malformed HTTP response (missing headers)".to_string());
        };
        if !line.ends_with(b"\n") {
            return Err("malformed HTTP response (missing headers)".to_string());
        }
        header_bytes += line.len();
        let trimmed = trim_crlf(&line);
        if trimmed.is_empty() {
            break;
        }
        let header_line = String::from_utf8_lossy(trimmed);
        if let Some((name, value)) = header_line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if name.eq_ignore_ascii_case("content-length") {
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid Content-Length: {value}"))?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err("conflicting Content-Length headers".to_string());
                    }
                }
                content_length = Some(parsed);
            }
        }
    }

    if status_code != 200 {
        return Err(format!("Valhalla HTTP {status_code}"));
    }

    if chunked {
        read_chunked_body(reader, MAX_RESPONSE_BODY_BYTES)
    } else if let Some(len) = content_length {
        if len > MAX_RESPONSE_BODY_BYTES {
            return Err("Valhalla response too large".to_string());
        }
        let mut body = vec![0u8; len];
        reader
            .read_exact(&mut body)
            .map_err(|e| format!("read response: {e}"))?;
        Ok(body)
    } else {
        let mut body = Vec::new();
        reader
            .take((MAX_RESPONSE_BODY_BYTES as u64) + 1)
            .read_to_end(&mut body)
            .map_err(|e| format!("read response: {e}"))?;
        if body.len() > MAX_RESPONSE_BODY_BYTES {
            return Err("Valhalla response too large".to_string());
        }
        Ok(body)
    }
}

/// Derive Valhalla's `/locate` URL from a `/route` endpoint URL.
pub fn locate_url_from_route_url(route_url: &str) -> String {
    if let Some(prefix) = route_url.strip_suffix("/route") {
        format!("{prefix}/locate")
    } else {
        format!("{}/locate", route_url.trim_end_matches('/'))
    }
}

/// Build the Valhalla `/locate` JSON request payload (`motor_scooter`, verbose).
pub fn build_locate_request(pos: LatLng, heading: Option<f64>) -> Value {
    let mut loc = json!({
        "lat": pos.lat,
        "lon": pos.lon,
        "radius": 25,
    });
    if let Some(h) = heading.filter(|h| h.is_finite() && *h >= 0.0) {
        loc["heading"] = json!(h.rem_euclid(360.0));
        loc["heading_tolerance"] = json!(45);
    }
    json!({
        "costing": "motor_scooter",
        "verbose": true,
        "locations": [loc],
    })
}

/// Parse a verbose Valhalla `/locate` response into road name and speed limit.
pub fn parse_locate_response(data: &[u8]) -> Result<RoadContext, String> {
    let root: Value = serde_json::from_slice(data).map_err(|e| format!("invalid json: {e}"))?;
    let first = root
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| "missing locate result array".to_string())?;
    let edge_entry = match first.get("edges").and_then(Value::as_array).and_then(|a| a.first()) {
        Some(e) => e,
        None => return Ok(RoadContext::default()),
    };

    let road_name = edge_entry
        .get("edge_info")
        .and_then(|ei| ei.get("names"))
        .and_then(Value::as_array)
        .and_then(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|s| !s.is_empty())
        })
        .map(ToString::to_string);

    let speed_limit = edge_entry
        .get("edge")
        .and_then(|e| e.get("speed_limit"))
        .and_then(Value::as_u64)
        .and_then(|v| match v {
            1..=130 => Some(v.to_string()),
            255 => Some("none".to_string()),
            _ => None,
        });

    Ok(RoadContext {
        road_name,
        speed_limit,
    })
}

fn post_valhalla_json(
    endpoint_url: &str,
    payload: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<Vec<u8>, String> {
    let (host_port, host_header, path) = parse_http_url(endpoint_url)?;
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host_port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {host_port}"))?;

    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("connect {host_port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write request: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    read_http_response(&mut reader)
}

/// Query Valhalla `/route` over local HTTP/1.1 with strict connect & I/O timeouts.
pub fn query_valhalla(
    endpoint_url: &str,
    from: LatLng,
    to: LatLng,
    heading: Option<f64>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<Route, String> {
    let payload = build_route_request(from, to, heading).to_string();
    let body = post_valhalla_json(endpoint_url, &payload, connect_timeout, io_timeout)?;
    parse_route_response(&body)
}

/// Query Valhalla `/locate` over local HTTP/1.1 for current road name & speed limit.
pub fn query_valhalla_locate(
    locate_url: &str,
    pos: LatLng,
    heading: Option<f64>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<RoadContext, String> {
    let payload = build_locate_request(pos, heading).to_string();
    let body = post_valhalla_json(locate_url, &payload, connect_timeout, io_timeout)?;
    parse_locate_response(&body)
}

/// Non-blocking background Valhalla routing worker.
///
/// The UI and bus threads call [`RoutingWorker::submit`] without ever blocking
/// on HTTP I/O, and read the latest [`NavState`] from [`RoutingWorker::latest`].
pub struct RoutingWorker {
    wake: mpsc::SyncSender<()>,
    pending: Arc<Mutex<Option<RoutingInput>>>,
    state: Arc<Mutex<NavState>>,
}

impl RoutingWorker {
    pub fn start(
        endpoint_url: String,
        on_update: impl Fn(NavState) + Send + 'static,
    ) -> RoutingWorker {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let pending = Arc::new(Mutex::new(None::<RoutingInput>));
        let state = Arc::new(Mutex::new(NavState {
            routing_status: "Idle".into(),
            ..NavState::default()
        }));
        let worker_pending = Arc::clone(&pending);
        let worker_state = Arc::clone(&state);

        let _ = thread::Builder::new()
            .name("valhalla-router".to_string())
            .spawn(move || {
                routing_loop(endpoint_url, rx, worker_pending, worker_state, on_update);
            });

        RoutingWorker {
            wake: tx,
            pending,
            state,
        }
    }

    pub fn submit(&self, input: RoutingInput) {
        if let Ok(mut slot) = self.pending.lock() {
            *slot = Some(input);
        }
        let _ = self.wake.try_send(());
    }

    pub fn latest(&self) -> NavState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }
}

fn routing_loop(
    endpoint_url: String,
    rx: mpsc::Receiver<()>,
    pending: Arc<Mutex<Option<RoutingInput>>>,
    shared_state: Arc<Mutex<NavState>>,
    on_update: impl Fn(NavState) + Send + 'static,
) {
    let locate_url = locate_url_from_route_url(&endpoint_url);
    let mut current_dest: Option<(LatLng, String)> = None;
    let mut active_route: Option<Route> = None;
    let mut last_reroute_at: Option<Instant> = None;
    let mut next_retry_at: Option<Instant> = None;
    let mut retry_backoff = RETRY_BACKOFF_MIN;
    let mut last_input: Option<RoutingInput> = None;
    let mut road_ctx = RoadContext::default();
    let mut last_locate_pos: Option<LatLng> = None;
    let mut last_locate_at: Option<Instant> = None;
    let mut locate_backoff_until: Option<Instant> = None;

    let publish = |next: NavState| {
        let changed = {
            let mut guard = shared_state.lock().unwrap();
            if *guard == next {
                false
            } else {
                *guard = next.clone();
                true
            }
        };
        if changed {
            on_update(next);
        }
    };

    loop {
        let wait = next_retry_at.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        match wait {
            Some(dur) => match rx.recv_timeout(dur) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
            None => {
                if rx.recv().is_err() {
                    return;
                }
            }
        }
        while rx.try_recv().is_ok() {}

        if let Some(incoming) = pending.lock().unwrap().take() {
            last_input = Some(incoming);
        }
        let Some(input) = last_input.clone() else {
            continue;
        };

        // Update live road name + speed limit via Valhalla `/locate` when GPS
        // has a recent fix (works both while free-riding and while navigating).
        // Degrades silently with 30 s backoff when Valhalla is gated down (no maps).
        if let Some(pos) = input.position.filter(|p| p.is_valid() && input.has_fix) {
            let moved_enough = last_locate_pos
                .is_none_or(|prev| prev.distance_m(pos) >= LOCATE_MIN_MOVE_M);
            let interval_ok =
                last_locate_at.is_none_or(|t| t.elapsed() >= LOCATE_MIN_INTERVAL);
            let not_backed_off =
                locate_backoff_until.is_none_or(|until| Instant::now() >= until);
            if moved_enough && interval_ok && not_backed_off {
                last_locate_at = Some(Instant::now());
                match query_valhalla_locate(
                    &locate_url,
                    pos,
                    input.heading,
                    CONNECT_TIMEOUT,
                    IO_TIMEOUT,
                ) {
                    Ok(ctx) => {
                        road_ctx = ctx;
                        last_locate_pos = Some(pos);
                        locate_backoff_until = None;
                    }
                    Err(_) => {
                        locate_backoff_until = Some(Instant::now() + LOCATE_FAILURE_BACKOFF);
                    }
                }
            }
        } else {
            road_ctx = RoadContext::default();
            last_locate_pos = None;
        }

        // Destination cleared: drop active route and reset backoff.
        let Some((dest_pos, dest_label)) = input.destination.filter(|(p, _)| p.is_valid()) else {
            current_dest = None;
            active_route = None;
            next_retry_at = None;
            retry_backoff = RETRY_BACKOFF_MIN;
            publish(NavState {
                active: false,
                routing_status: "Idle".into(),
                current_road_name: road_ctx.road_name.clone(),
                current_speed_limit: road_ctx.speed_limit.clone(),
                ..NavState::default()
            });
            continue;
        };

        // Destination changed: invalidate previous route immediately.
        let dest_changed = current_dest
            .as_ref()
            .is_none_or(|(prev, _)| prev.distance_m(dest_pos) > 2.0);
        if dest_changed {
            current_dest = Some((dest_pos, dest_label.clone()));
            active_route = None;
            next_retry_at = None;
            retry_backoff = RETRY_BACKOFF_MIN;
        }

        // Wait for a valid GPS fix before querying Valhalla.
        let Some(pos) = input.position.filter(|p| p.is_valid() && input.has_fix) else {
            publish(NavState {
                active: true,
                maneuver: "straight".into(),
                instruction: if dest_label.is_empty() {
                    "Waiting for GPS fix".into()
                } else {
                    dest_label.clone()
                },
                routing_status: "Waiting for GPS".into(),
                current_road_name: road_ctx.road_name.clone(),
                current_speed_limit: road_ctx.speed_limit.clone(),
                ..NavState::default()
            });
            continue;
        };

        let mut need_query = active_route.is_none();
        if let Some(ref route) = active_route {
            let prog = evaluate_progress(route, pos);
            if prog.off_route
                && last_reroute_at.is_none_or(|t| t.elapsed() >= REROUTE_COOLDOWN)
            {
                need_query = true;
            }
        }

        if need_query && next_retry_at.is_none_or(|deadline| Instant::now() >= deadline) {
            match query_valhalla(
                &endpoint_url,
                pos,
                dest_pos,
                input.heading,
                CONNECT_TIMEOUT,
                IO_TIMEOUT,
            ) {
                Ok(route) => {
                    active_route = Some(route);
                    last_reroute_at = Some(Instant::now());
                    next_retry_at = None;
                    retry_backoff = RETRY_BACKOFF_MIN;
                }
                Err(e) => {
                    eprintln!("scootie-ui: valhalla route failed: {e}");
                    next_retry_at = Some(Instant::now() + retry_backoff);
                    retry_backoff = (retry_backoff * 2).min(RETRY_BACKOFF_MAX);
                    if active_route.is_none() {
                        // Graceful map-only fallback with straight-line distance.
                        let direct_m = pos.distance_m(dest_pos).round() as i64;
                        publish(NavState {
                            active: true,
                            route_geojson: None,
                            maneuver: "straight".into(),
                            maneuver_m: direct_m,
                            remaining_m: direct_m,
                            remaining_s: 0,
                            instruction: "Routing unavailable".into(),
                            arrived: direct_m <= ARRIVAL_THRESHOLD_M as i64,
                            routing_unavailable: true,
                            routing_status: "Unavailable".into(),
                            current_road_name: road_ctx.road_name.clone(),
                            current_speed_limit: road_ctx.speed_limit.clone(),
                        });
                        continue;
                    }
                }
            }
        }

        if let Some(ref route) = active_route {
            let prog = evaluate_progress(route, pos);
            let instruction = if prog.arrived {
                if dest_label.is_empty() {
                    "Arrived".to_string()
                } else {
                    dest_label.clone()
                }
            } else if !prog.street_name.is_empty() {
                prog.street_name
            } else if !prog.instruction.is_empty() {
                prog.instruction
            } else {
                dest_label.clone()
            };
            publish(NavState {
                active: true,
                route_geojson: Some(route.geojson.clone()),
                maneuver: prog.maneuver.to_string(),
                maneuver_m: prog.maneuver_m.round() as i64,
                remaining_m: prog.remaining_m.round() as i64,
                remaining_s: prog.remaining_s.round() as i64,
                instruction,
                arrived: prog.arrived,
                routing_unavailable: false,
                routing_status: "Ready".into(),
                current_road_name: road_ctx.road_name.clone(),
                current_speed_limit: road_ctx.speed_limit.clone(),
            });
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/routing.rs"]
mod tests;
