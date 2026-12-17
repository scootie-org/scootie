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
    const NAMES: [&str; 8] = [
        "north",
        "northeast",
        "east",
        "southeast",
        "south",
        "southwest",
        "west",
        "northwest",
    ];
    let h = heading_deg.rem_euclid(360.0);
    let idx = (((h + 22.5) / 45.0).floor() as usize) % 8;
    NAMES[idx]
}
