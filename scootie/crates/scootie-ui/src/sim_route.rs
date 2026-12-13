//! The simulator's distance cursor uses the same GeoJSON line drawn on the map.

#[derive(Clone, Debug)]
pub struct SimRoute {
    geojson: String,
    /// Latitude, longitude, cumulative metres from the start.
    points: Vec<(f64, f64, f64)>,
    shape_distances: Vec<f64>,
    maneuvers: Vec<Maneuver>,
}

#[derive(Clone, Debug)]
struct Maneuver {
    distance: f64,
    kind: &'static str,
    instruction: String,
    street: String,
}

pub(super) struct RouteProgress<'a> {
    pub road: &'a str,
    pub kind: &'a str,
    pub instruction: &'a str,
    pub next_street: &'a str,
    pub maneuver_m: f64,
    pub remaining_m: f64,
}

impl SimRoute {
    pub fn berlin() -> Self {
        let Ok(mut route) = Self::from_geojson(include_str!(
            "../../scootie-map/assets/routes/route1.geojson"
        )) else {
            return Self {
                geojson: String::new(),
                points: vec![(52.520008, 13.404954, 0.0), (52.520008, 13.404954, 1.0)],
                shape_distances: vec![0.0, 1.0],
                maneuvers: Vec::new(),
            };
        };
        if let Ok(data) = serde_json::from_str::<serde_json::Value>(include_str!(
            "../assets/simulator/route1-maneuvers.json"
        )) {
            if let Some(maneuvers) = data["maneuvers"].as_array() {
                for m in maneuvers {
                    let (Some(index), Some(kind_code), Some(instruction)) = (
                        m["begin_shape_index"].as_u64(),
                        m["type"].as_u64(),
                        m["instruction"].as_str(),
                    ) else {
                        continue;
                    };
                    let Some(&distance) = route.shape_distances.get(index as usize) else {
                        continue;
                    };
                    let kind = match kind_code {
                        5 => "arrive",
                        10 => "turn-right",
                        13 => "u-turn-left",
                        24 => "keep-left",
                        26 => "roundabout",
                        27 => "roundabout-exit",
                        _ => "straight",
                    };
                    route.maneuvers.push(Maneuver {
                        distance,
                        kind,
                        instruction: instruction.into(),
                        street: m["street_names"][0].as_str().unwrap_or("").into(),
                    });
                }
            }
        }
        route
    }

    pub fn from_geojson(source: &str) -> Result<Self, String> {
        let json: serde_json::Value = serde_json::from_str(source).map_err(|e| e.to_string())?;
        let geometry = match json["type"].as_str() {
            Some("LineString") => &json,
            Some("Feature") => &json["geometry"],
            Some("FeatureCollection") => json["features"]
                .as_array()
                .and_then(|features| {
                    features
                        .iter()
                        .map(|f| &f["geometry"])
                        .find(|g| g["type"] == "LineString")
                })
                .ok_or("route has no LineString")?,
            _ => return Err("route must contain a GeoJSON LineString".into()),
        };
        if geometry["type"] != "LineString" {
            return Err("route must contain a GeoJSON LineString".into());
        }
        let coordinates = geometry["coordinates"]
            .as_array()
            .ok_or("route has no coordinates")?;
        let mut points = Vec::new();
        let mut shape_distances = Vec::new();
        for coordinate in coordinates {
            let lon = coordinate[0]
                .as_f64()
                .ok_or("route longitude is not a number")?;
            let lat = coordinate[1]
                .as_f64()
                .ok_or("route latitude is not a number")?;
            if !lon.is_finite() || !lat.is_finite() || lon.abs() > 180.0 || lat.abs() > 90.0 {
                return Err("route coordinate is out of range".into());
            }
            let distance = match points.last().copied() {
                Some((a, b, distance)) => {
                    let segment = distance_m(a, b, lat, lon);
                    if segment < 0.001 {
                        shape_distances.push(distance);
                        continue;
                    }
                    distance + segment
                }
                None => 0.0,
            };
            points.push((lat, lon, distance));
            shape_distances.push(distance);
        }
        if points.len() < 2 {
            return Err("route needs two distinct coordinates".into());
        }
        Ok(Self {
            geojson: source.into(),
            points,
            shape_distances,
            maneuvers: Vec::new(),
        })
    }

    pub fn geojson(&self) -> &str {
        &self.geojson
    }

    pub fn length_m(&self) -> f64 {
        self.points.last().map_or(0.0, |p| p.2)
    }

    pub(super) fn progress(&self, distance: f64) -> RouteProgress<'_> {
        let remaining_m = (self.length_m() - distance).max(0.0);
        let current = self
            .maneuvers
            .partition_point(|m| m.distance <= distance)
            .saturating_sub(1);
        let next = self
            .maneuvers
            .get((current + 1).min(self.maneuvers.len().saturating_sub(1)));
        RouteProgress {
            road: self
                .maneuvers
                .get(current)
                .map_or("", |m| m.street.as_str()),
            kind: next.map_or(
                if remaining_m > 0.0 {
                    "straight"
                } else {
                    "arrive"
                },
                |m| m.kind,
            ),
            instruction: next.map_or("", |m| m.instruction.as_str()),
            next_street: next.map_or("", |m| m.street.as_str()),
            maneuver_m: next.map_or(remaining_m, |m| (m.distance - distance).max(0.0)),
            remaining_m,
        }
    }

    /// Position and forward course, clockwise degrees from north. At the end
    /// retain the final segment's course rather than falling back to north.
    pub fn position(&self, distance_m: f64) -> (f64, f64, f64) {
        let distance = distance_m.clamp(0.0, self.length_m());
        let end = self
            .points
            .partition_point(|p| p.2 <= distance)
            .clamp(1, self.points.len() - 1);
        let (a_lat, a_lon, a_m) = self.points[end - 1];
        let (b_lat, b_lon, b_m) = self.points[end];
        let fraction = (distance - a_m) / (b_m - a_m);
        let delta_lon = (b_lon - a_lon).to_radians();
        let a = a_lat.to_radians();
        let b = b_lat.to_radians();
        let y = delta_lon.sin() * b.cos();
        let x = a.cos() * b.sin() - a.sin() * b.cos() * delta_lon.cos();
        (
            a_lat + (b_lat - a_lat) * fraction,
            a_lon + (b_lon - a_lon) * fraction,
            y.atan2(x).to_degrees().rem_euclid(360.0),
        )
    }
}

fn distance_m(a_lat: f64, a_lon: f64, b_lat: f64, b_lon: f64) -> f64 {
    let d_lat = (b_lat - a_lat).to_radians();
    let d_lon = (b_lon - a_lon).to_radians();
    let h = (d_lat / 2.0).sin().powi(2)
        + a_lat.to_radians().cos() * b_lat.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    6_371_000.0 * 2.0 * h.sqrt().min(1.0).asin()
}

#[cfg(test)]
#[path = "../tests/unit/sim_route.rs"]
mod tests;
