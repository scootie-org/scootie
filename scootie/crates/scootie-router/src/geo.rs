//! Coordinate math, polyline6 encoding, and geometry slicing helpers.

use scootie_router_format::Point;

pub const EARTH_RADIUS_M: f64 = 6_371_000.0;

/// Great-circle distance between two WGS-84 points in metres.
pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lon2 - lon1).to_radians();
    let a = (dp * 0.5).sin().powi(2) + p1.cos() * p2.cos() * (dl * 0.5).sin().powi(2);
    let c = 2.0 * a.max(0.0).sqrt().atan2((1.0 - a).max(0.0).sqrt());
    EARTH_RADIUS_M * c
}

/// Compass bearing in degrees clockwise from north (0..360).
pub fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dl = (lon2 - lon1).to_radians();
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    if y == 0.0 && x == 0.0 {
        0.0
    } else {
        y.atan2(x).to_degrees().rem_euclid(360.0)
    }
}

/// Smallest absolute difference between two headings, in degrees.
/// Valhalla `GetOffsetForHeading`: distance along the trip polyline used to
/// compute edge begin/end headings.
pub fn heading_offset_m(road_class: u8, _use_type: u8) -> f64 {
    let mut offset = 15.0_f32;
    if road_class < 2 {
        offset *= 1.6_f32;
    } else if road_class < 5 {
        offset *= 1.4_f32;
    }
    offset as f64
}

/// Quantize a rounded heading through NodeInfo's 8-bit heading storage.
pub(crate) fn quantize_node_heading(raw_deg: f64) -> u16 {
    const K_HEADING_SHRINK: f32 = 255.0 / 359.0;
    const K_HEADING_EXPAND: f32 = 359.0 / 255.0;
    let rounded = raw_deg.round() as u32 % 360;
    let stored = ((rounded as f32) * K_HEADING_SHRINK).round() as u32;
    (((stored as f32) * K_HEADING_EXPAND).round() as u32 % 360) as u16
}

/// Valhalla `kRadEarthMeters` used by `PointLL::Distance`.
pub fn valhalla_distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    if a == b {
        return 0.0;
    }
    // Valhalla's kRadEarthMeters is a float constant (6378160.187f == 6378160.0).
    const K_RAD_EARTH_METERS: f64 = 6_378_160.0;
    let p1 = a.0.to_radians();
    let p2 = b.0.to_radians();
    let dp = p2 - p1;
    let dl = (b.1 - a.1).to_radians();
    let h =
        ((dp * 0.5).sin().powi(2) + p1.cos() * p2.cos() * (dl * 0.5).sin().powi(2)).clamp(0.0, 1.0);
    K_RAD_EARTH_METERS * 2.0 * h.sqrt().asin()
}

/// Valhalla `PointLL::HeadingAlongPolyline` for points `idx0..=idx1`.
pub fn heading_along_polyline(pts: &[(f64, f64)], dist: f64, idx0: usize, idx1: usize) -> f64 {
    if idx1 <= idx0 || idx1 >= pts.len() {
        return 0.0;
    }
    if idx1 - idx0 > 1 {
        let mut d = 0.0_f64;
        let mut i0 = idx0;
        let mut i1 = idx0 + 1;
        while d < dist && i1 <= idx1 {
            let seg = valhalla_distance_m(pts[i0], pts[i1]);
            if seg > 0.0 && d + seg > dist {
                let pct = (dist - d) / seg;
                let ll = (
                    pts[i0].0 + (pts[i1].0 - pts[i0].0) * pct,
                    pts[i0].1 + (pts[i1].1 - pts[i0].1) * pct,
                );
                return bearing_deg(pts[idx0].0, pts[idx0].1, ll.0, ll.1);
            }
            d += seg;
            i0 += 1;
            i1 += 1;
        }
    }
    bearing_deg(pts[idx0].0, pts[idx0].1, pts[idx1].0, pts[idx1].1)
}

/// Valhalla `PointLL::HeadingAtEndOfPolyline` for points `idx0..=idx1`.
pub fn heading_at_end_of_polyline(pts: &[(f64, f64)], dist: f64, idx0: usize, idx1: usize) -> f64 {
    if idx1 <= idx0 || idx1 >= pts.len() {
        return 0.0;
    }
    if idx1 - idx0 > 1 {
        let mut d = 0.0_f64;
        let mut i1 = idx1;
        let mut i0 = idx1 - 1;
        while d < dist && i0 >= idx0 {
            let seg = valhalla_distance_m(pts[i0], pts[i1]);
            if seg > 0.0 && d + seg > dist {
                let pct = (dist - d) / seg;
                let ll = (
                    pts[i1].0 + (pts[i0].0 - pts[i1].0) * pct,
                    pts[i1].1 + (pts[i0].1 - pts[i1].1) * pct,
                );
                return bearing_deg(ll.0, ll.1, pts[idx1].0, pts[idx1].1);
            }
            if i0 == idx0 {
                break;
            }
            d += seg;
            i1 -= 1;
            i0 -= 1;
        }
    }
    bearing_deg(pts[idx0].0, pts[idx0].1, pts[idx1].0, pts[idx1].1)
}

pub fn angular_diff_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).rem_euclid(360.0);
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

pub fn point_f64(p: Point) -> (f64, f64) {
    (p.lat(), p.lon())
}

pub fn points_f64(points: &[Point]) -> Vec<(f64, f64)> {
    points.iter().map(|p| (p.lat(), p.lon())).collect()
}

/// Quantize a pack point through Valhalla OSMNode::latlng() and 1e-6 shape
/// encoding. The offset reconstruction preserves rounding at half-1e-6 boundaries.
pub(crate) fn quantized_point(point: Point) -> (f64, f64) {
    fn coordinate(v_e7: i32, offset_deg: f64) -> f64 {
        let units = (v_e7 as i64 + (offset_deg * 1e7) as i64) as f64;
        let ll = units * 1e-7 - offset_deg;
        (ll * 1e6).round() * 1e-6
    }
    (
        coordinate(point.lat_e7, 90.0),
        coordinate(point.lon_e7, 180.0),
    )
}

/// Valhalla Loki's percent_along for an original query and stored edge shape.
/// Opposing directed edges complement the ratio from this same projection.
pub(crate) fn valhalla_edge_fraction(
    points: &[Point],
    length_m: u32,
    query: (f64, f64),
    reversed: bool,
) -> f64 {
    if points.len() < 2 || length_m == 0 {
        return 0.0;
    }
    let lon_scale = (query.0 * std::f64::consts::PI / 180.0).cos();
    let lng_scale = ((query.0 * (std::f32::consts::PI / 180.0) as f64) as f32).cos() as f64;
    let m_per_lng_degree = lng_scale * 110_567.0;
    let mut best_sq = f64::INFINITY;
    let mut best_index = 0;
    let mut best_point = quantized_point(points[0]);
    for index in 0..points.len() - 1 {
        let u = quantized_point(points[index]);
        let v = quantized_point(points[index + 1]);
        let point = if u == v {
            u
        } else {
            let bx = v.1 - u.1;
            let by = v.0 - u.0;
            let bx2 = bx * lon_scale;
            let sq = bx2 * bx2 + by * by;
            let mut scale = (query.1 - u.1) * lon_scale * bx2 + (query.0 - u.0) * by;
            if scale <= 0.0 {
                u
            } else if scale >= sq {
                v
            } else {
                scale /= sq;
                (u.0 + by * scale, u.1 + bx * scale)
            }
        };
        let lat_m = (point.0 - query.0) * 110_567.0;
        let lon_m = (point.1 - query.1) * m_per_lng_degree;
        let distance_sq = lat_m * lat_m + lon_m * lon_m;
        if distance_sq < best_sq {
            best_sq = distance_sq;
            best_index = index;
            best_point = point;
        }
    }
    let mut total_length = 0.0;
    let mut partial_length = 0.0;
    for index in 0..points.len() - 1 {
        let a = quantized_point(points[index]);
        let b = quantized_point(points[index + 1]);
        let segment = valhalla_distance_m(a, b);
        if index < best_index {
            partial_length += segment;
        }
        total_length += segment;
    }
    partial_length += valhalla_distance_m(quantized_point(points[best_index]), best_point);
    // Packs should carry the rounded shape length; synthetic packs may carry a
    // larger length_m, which must not pull an endpoint snap below fraction 1.
    let denominator = (length_m as f64).min(total_length.round()).max(1.0);
    let ratio = if best_index == points.len() - 2
        && best_point == quantized_point(points[points.len() - 1])
    {
        1.0
    } else {
        partial_length.min(denominator) / denominator
    };
    if reversed {
        1.0 - ratio
    } else {
        ratio
    }
}

/// TripLeg SetHeadings reads the six-digit trip shape without NodeInfo quantization.
pub(crate) fn trip_heading_point(point: (f64, f64)) -> (f64, f64) {
    (
        (point.0 * 1e6).round() * 1e-6,
        (point.1 * 1e6).round() * 1e-6,
    )
}

/// Project a point onto the segment a-b. Returns (t, snapped_lat, snapped_lon, distance_m).
pub fn project_segment(
    qlat: f64,
    qlon: f64,
    alat: f64,
    alon: f64,
    blat: f64,
    blon: f64,
) -> (f64, f64, f64, f64) {
    let cos_lat = ((alat + blat) * 0.5).to_radians().cos().max(1e-9);
    let dx = (blon - alon).to_radians() * cos_lat * EARTH_RADIUS_M;
    let dy = (blat - alat).to_radians() * EARTH_RADIUS_M;
    let px = (qlon - alon).to_radians() * cos_lat * EARTH_RADIUS_M;
    let py = (qlat - alat).to_radians() * EARTH_RADIUS_M;
    let len2 = dx * dx + dy * dy;
    let t = if len2 < 1e-18 {
        0.0
    } else {
        ((px * dx + py * dy) / len2).clamp(0.0, 1.0)
    };
    let slat = alat + t * (blat - alat);
    let slon = alon + t * (blon - alon);
    (t, slat, slon, haversine_m(qlat, qlon, slat, slon))
}

/// Cumulative geometric lengths (metres) for a polyline, one entry per point.
pub fn cumulative_lengths(points: &[(f64, f64)]) -> Vec<f64> {
    let mut cum = Vec::with_capacity(points.len());
    let mut total = 0.0;
    if points.is_empty() {
        return cum;
    }
    cum.push(0.0);
    for pair in points.windows(2) {
        total += haversine_m(pair[0].0, pair[0].1, pair[1].0, pair[1].1);
        cum.push(total);
    }
    cum
}

/// Point at a distance along a polyline.
pub fn point_at_distance(points: &[(f64, f64)], cum: &[f64], dist: f64) -> (f64, f64) {
    if points.is_empty() {
        return (0.0, 0.0);
    }
    if points.len() == 1 {
        return points[0];
    }
    let total = *cum.last().unwrap_or(&0.0);
    if dist <= 0.0 || total <= 0.0 {
        return points[0];
    }
    if dist >= total {
        return *points.last().unwrap();
    }
    let idx = match cum.partition_point(|&d| d <= dist) {
        0 => 0,
        n if n >= cum.len() => cum.len() - 2,
        n => n - 1,
    };
    let seg = cum[idx + 1] - cum[idx];
    let t = if seg > 0.0 {
        ((dist - cum[idx]) / seg).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let a = points[idx];
    let b = points[idx + 1];
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

pub fn point_at_fraction(points: &[(f64, f64)], cum: &[f64], fraction: f64) -> (f64, f64) {
    let total = cum.last().copied().unwrap_or(0.0);
    point_at_distance(points, cum, fraction.clamp(0.0, 1.0) * total)
}

/// Return the sub-polyline between fractions f_from and f_to (inclusive endpoints).
pub fn slice_polyline(
    points: &[(f64, f64)],
    cum: &[f64],
    f_from: f64,
    f_to: f64,
) -> Vec<(f64, f64)> {
    if points.is_empty() {
        return Vec::new();
    }
    let total = cum.last().copied().unwrap_or(0.0);
    let fraction_from = f_from.clamp(0.0, 1.0);
    let fraction_to = f_to.clamp(0.0, 1.0).max(fraction_from);
    if total <= 0.0 || points.len() == 1 {
        return vec![points[0]];
    }
    let d_from = fraction_from * total;
    let d_to = fraction_to * total;
    let start = point_at_distance(points, cum, d_from);
    let end = point_at_distance(points, cum, d_to);
    if (d_to - d_from).abs() < 1e-9 {
        return vec![start];
    }
    let mut out = Vec::new();
    out.push(start);
    let eps = 1e-7;
    for i in 1..points.len() - 1 {
        if cum[i] > d_from + eps && cum[i] < d_to - eps {
            out.push(points[i]);
        }
    }
    let last = *out.last().unwrap();
    if (last.0 - end.0).abs() > 1e-12 || (last.1 - end.1).abs() > 1e-12 {
        out.push(end);
    }
    out
}

fn encode_signed(v: i64, out: &mut String) {
    let mut x: u64 = if v < 0 {
        (!(v << 1)) as u64
    } else {
        (v << 1) as u64
    };
    loop {
        let mut chunk = (x & 0x1f) as u8;
        x >>= 5;
        if x != 0 {
            chunk |= 0x20;
        }
        out.push((chunk + 63) as char);
        if x == 0 {
            break;
        }
    }
}

/// Encode points as a Google polyline with precision 6 (`polyline6`).
pub fn encode_polyline6(points: &[(f64, f64)]) -> String {
    let mut out = String::with_capacity(points.len() * 12);
    let mut prev_lat = 0i64;
    let mut prev_lon = 0i64;
    for &(lat, lon) in points {
        let lat6 = (lat * 1e6).round() as i64;
        let lon6 = (lon * 1e6).round() as i64;
        encode_signed(lat6 - prev_lat, &mut out);
        encode_signed(lon6 - prev_lon, &mut out);
        prev_lat = lat6;
        prev_lon = lon6;
    }
    out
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
        result |= (b & 0x1f) << shift;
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

/// Decode a Google polyline6 string. Matches the firmware decoder byte for byte.
pub fn decode_polyline6(encoded: &str) -> Vec<(f64, f64)> {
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

pub fn cardinal_direction(heading_deg: f64) -> &'static str {
    // Valhalla Odin DetermineCardinalDirection uses integer-degree thresholds.
    let h = heading_deg.round().rem_euclid(360.0) as u32;
    if !(24..=336).contains(&h) {
        "north"
    } else if (24..=66).contains(&h) {
        "northeast"
    } else if (67..=113).contains(&h) {
        "east"
    } else if (114..=156).contains(&h) {
        "southeast"
    } else if (157..=203).contains(&h) {
        "south"
    } else if (204..=246).contains(&h) {
        "southwest"
    } else if (247..=293).contains(&h) {
        "west"
    } else {
        "northwest"
    }
}
