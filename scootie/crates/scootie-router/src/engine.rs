//! Engine loading (base pack + delta layers + manifest) and HTTP JSON handlers.

use std::fs;
use std::path::{Path, PathBuf};

use scootie_router_format::{
    apply_delta, hex, pack3, read_base_pack_files, read_delta, read_manifest, row, FormatError,
    PackSummary, RawRecord, RecordCounts,
};
use serde_json::{json, Map, Value};

use crate::costing::{CostModel, CostingOptions};
use crate::graph::{Graph, SnapCandidate};
use crate::narrative;
use crate::search;

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: 404,
            message: message.into(),
        }
    }

    pub fn method_not_allowed(message: impl Into<String>) -> Self {
        Self {
            status: 405,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            message: message.into(),
        }
    }
}

#[derive(Debug)]
pub struct Engine {
    pub graph: Graph,
    pub pack_summary: Option<PackSummary>,
    pub layers_applied: usize,
}

struct LocationParam {
    lat: f64,
    lon: f64,
    radius: f64,
    heading: Option<f64>,
    heading_tolerance: f64,
}

/// Keep only the nearest snap candidates (plus closely tied edges, such as the
/// opposite direction of a bidirectional road). A large search radius finds
/// the road; it must not make a farther road a valid destination alternative.
fn keep_nearest(mut candidates: Vec<SnapCandidate>) -> Vec<SnapCandidate> {
    if candidates.is_empty() {
        return candidates;
    }
    let best = candidates[0].distance_m;
    candidates.retain(|c| c.distance_m <= best + 5.0 + 1e-9);
    candidates
}

fn parse_location(value: &Value, default_radius: f64) -> Result<LocationParam, ApiError> {
    let obj = value
        .as_object()
        .ok_or_else(|| ApiError::bad_request("location must be a JSON object"))?;
    let lat = obj
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| ApiError::bad_request("location lat must be a number"))?;
    let lon = obj
        .get("lon")
        .and_then(Value::as_f64)
        .ok_or_else(|| ApiError::bad_request("location lon must be a number"))?;
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        return Err(ApiError::bad_request("location lat/lon out of range"));
    }
    let radius = match obj.get("radius") {
        None | Some(Value::Null) => default_radius,
        Some(v) => {
            let r = v
                .as_f64()
                .ok_or_else(|| ApiError::bad_request("location radius must be a number"))?;
            if !r.is_finite() || r < 0.0 {
                return Err(ApiError::bad_request(
                    "location radius must be non-negative",
                ));
            }
            r
        }
    };
    let heading = match obj.get("heading") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let h = v
                .as_f64()
                .ok_or_else(|| ApiError::bad_request("heading must be a number"))?;
            if !h.is_finite() {
                return Err(ApiError::bad_request("heading must be finite"));
            }
            Some(h.rem_euclid(360.0))
        }
    };
    let heading_tolerance = match obj.get("heading_tolerance") {
        None | Some(Value::Null) => 60.0,
        Some(v) => {
            let t = v
                .as_f64()
                .ok_or_else(|| ApiError::bad_request("heading_tolerance must be a number"))?;
            if !t.is_finite() || t < 0.0 {
                return Err(ApiError::bad_request(
                    "heading_tolerance must be non-negative",
                ));
            }
            t
        }
    };
    Ok(LocationParam {
        lat,
        lon,
        radius,
        heading,
        heading_tolerance,
    })
}

fn parse_avoid_bad_surfaces(req: &Map<String, Value>) -> f64 {
    req.get("costing_options")
        .and_then(Value::as_object)
        .and_then(|co| co.get("motor_scooter"))
        .and_then(Value::as_object)
        .and_then(|ms| ms.get("avoid_bad_surfaces"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 1.0)
        .unwrap_or(0.5)
}

fn read_pack_file(
    path: &Path,
) -> Result<(Vec<RawRecord>, PackSummary), scootie_router_format::FormatError> {
    let mut magic = [0u8; 8];
    let read_magic = fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
        .is_ok();
    if read_magic && magic == *pack3::PACK3_MAGIC {
        pack3::read_pack3_file(path)
    } else if read_magic && magic == *row::ROW_PACK_MAGIC {
        let data = fs::read(path).map_err(|e| FormatError::new(format!("read row pack: {e}")))?;
        row::decode_row_pack(&data)
    } else {
        read_base_pack_files(path)
    }
}

impl Engine {
    pub fn from_records(records: Vec<RawRecord>) -> Result<Self, String> {
        let graph = Graph::build(records)?;
        Ok(Self {
            graph,
            pack_summary: None,
            layers_applied: 0,
        })
    }

    pub fn load(
        pack: &Path,
        layers: Option<&Path>,
        manifest: Option<&Path>,
    ) -> Result<Self, String> {
        let (base_records, base_summary) = read_pack_file(pack)
            .map_err(|e| format!("failed to load base pack {}: {e}", pack.display()))?;
        let base_root_hex = hex(&base_summary.root_hash);
        let base_counts = base_summary.counts.clone();

        let manifest_data = match manifest {
            Some(path) => Some((
                path,
                read_manifest(path)
                    .map_err(|e| format!("failed to read manifest {}: {e}", path.display()))?,
            )),
            None => None,
        };

        let manifest_matched_base = manifest_data
            .as_ref()
            .is_some_and(|(_, m)| m.root_hash == base_root_hex && m.counts == base_counts);
        if let Some((path, m)) = &manifest_data {
            if manifest_matched_base
                && !m.base_sha256.is_empty()
                && m.base_sha256 != hex(&base_summary.file_sha256)
            {
                return Err(format!(
                    "manifest {} base_sha256 does not match base pack {}",
                    path.display(),
                    pack.display()
                ));
            }
        }

        // Direct overlay protocol: the mounted base pack A is immutable and
        // the layers directory holds at most one active direct A -> C overlay
        // delta (assembled locally or delivered as an optional fast-path
        // artifact, never stored as a per-version-pair server delta). Chained
        // layers A->B->C are not supported; a newer target replaces the overlay
        // against A. apply_delta validates source_root against A and
        // target_root against the resulting record set.
        let layer_path = collect_single_overlay(layers)?;
        let mut records = base_records;
        let mut applied = 0usize;
        let mut final_root_hex = base_root_hex.clone();
        if let Some(path) = &layer_path {
            let delta = read_delta(path)
                .map_err(|e| format!("failed to read delta layer {}: {e}", path.display()))?;
            if hex(&delta.source_root) != base_root_hex {
                return Err(format!(
                    "overlay {} source root {} does not match base pack root {}; only a direct base->target overlay is supported",
                    path.display(),
                    hex(&delta.source_root),
                    base_root_hex
                ));
            }
            records = apply_delta(&records, &delta)
                .map_err(|e| format!("failed to apply delta layer {}: {e}", path.display()))?;
            final_root_hex = hex(&delta.target_root);
            applied = 1;
            log::info!(
                "applied direct overlay {} ({} ops), target root {}",
                path.display(),
                delta.ops.len(),
                final_root_hex
            );
        }

        if let Some((_, m)) = &manifest_data {
            if manifest_matched_base {
                // The manifest describes the mounted base bundle. With an
                // overlay present the delta chain above validated the overlay
                // source against the base and its target against the result.
                if applied == 1 {
                    log::info!(
                        "manifest matches base bundle; accepted direct overlay final root {}",
                        final_root_hex
                    );
                }
            } else {
                let final_counts = if applied == 1 {
                    RecordCounts::from_records(&records)
                } else {
                    base_counts.clone()
                };
                if m.root_hash != final_root_hex || m.counts != final_counts {
                    return Err(format!(
                        "manifest root/counts do not match loaded pack (manifest root {}, loaded root {})",
                        m.root_hash, final_root_hex
                    ));
                }
            }
        }

        let graph =
            Graph::build(records).map_err(|e| format!("failed to build routing graph: {e}"))?;
        Ok(Self {
            graph,
            pack_summary: Some(base_summary),
            layers_applied: applied,
        })
    }

    pub fn stats_string(&self) -> String {
        format!(
            "nodes={} edges={} names={} restrictions={} spatial_cells={} layers={}",
            self.graph.node_count(),
            self.graph.edge_count(),
            self.graph.names.len(),
            self.graph.restrictions.len(),
            self.graph.spatial_by_key.len(),
            self.layers_applied
        )
    }

    fn snap_for_route(
        &self,
        loc: &LocationParam,
        default_radius: f64,
        costing: &CostModel,
    ) -> Result<Vec<SnapCandidate>, ApiError> {
        let radius = if loc.radius > 0.0 {
            loc.radius
        } else {
            default_radius
        };
        let mut candidates = keep_nearest(self.graph.snap_candidates(
            loc.lat,
            loc.lon,
            radius,
            loc.heading,
            loc.heading_tolerance,
            |e| costing.edge_allowed(&self.graph, e),
            8,
        ));
        if candidates.is_empty() && loc.heading.is_some() {
            candidates = keep_nearest(self.graph.snap_candidates(
                loc.lat,
                loc.lon,
                radius,
                None,
                loc.heading_tolerance,
                |e| costing.edge_allowed(&self.graph, e),
                8,
            ));
        }
        if candidates.is_empty() {
            return Err(ApiError::bad_request(format!(
                "No suitable edges near location ({:.6}, {:.6})",
                loc.lat, loc.lon
            )));
        }
        Ok(candidates)
    }

    /// All routable snap candidates inside the location radius, mirroring
    /// Valhalla's candidate set before it applies the snap distance penalty.
    fn snap_for_route_all(
        &self,
        loc: &LocationParam,
        default_radius: f64,
        costing: &CostModel,
    ) -> Result<Vec<SnapCandidate>, ApiError> {
        let radius = if loc.radius > 0.0 {
            loc.radius
        } else {
            default_radius
        };
        let mut candidates = self.graph.snap_candidates(
            loc.lat,
            loc.lon,
            radius,
            loc.heading,
            loc.heading_tolerance,
            |e| costing.edge_allowed(&self.graph, e),
            0,
        );
        if candidates.is_empty() && loc.heading.is_some() {
            candidates = self.graph.snap_candidates(
                loc.lat,
                loc.lon,
                radius,
                None,
                loc.heading_tolerance,
                |e| costing.edge_allowed(&self.graph, e),
                0,
            );
        }
        if candidates.is_empty() {
            return Err(ApiError::bad_request(format!(
                "No suitable edges near location ({:.6}, {:.6})",
                loc.lat, loc.lon
            )));
        }
        let best = candidates[0].distance_m;
        candidates.retain(|c| c.distance_m <= best + 10.0 + 1e-9);
        Ok(candidates)
    }

    pub fn route_json(&self, request: &Value) -> Result<Value, ApiError> {
        let obj = request
            .as_object()
            .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;
        match obj.get("costing") {
            Some(Value::String(s)) if s == "motor_scooter" => {}
            Some(Value::String(s)) => {
                return Err(ApiError::bad_request(format!(
                    "unsupported costing {s:?}; only motor_scooter is supported"
                )))
            }
            Some(_) => return Err(ApiError::bad_request("costing must be a string")),
            None => return Err(ApiError::bad_request("missing costing")),
        }
        let locations = obj
            .get("locations")
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::bad_request("locations must be an array"))?;
        if locations.len() < 2 {
            return Err(ApiError::bad_request("at least two locations are required"));
        }
        let origin = parse_location(&locations[0], 50.0)?;
        let destination = parse_location(&locations[locations.len() - 1], 150.0)?;
        let opts = CostingOptions {
            avoid_bad_surfaces: parse_avoid_bad_surfaces(obj),
            ..CostingOptions::default()
        };
        let costing = CostModel::new(opts);
        let starts = self.snap_for_route(&origin, 50.0, &costing)?;
        let goals = self.snap_for_route(&destination, 150.0, &costing)?;
        let mut solution = search::find_route(&self.graph, &costing, &starts, &goals)
            .map_err(ApiError::bad_request)?;
        // Valhalla correlates every edge within the location radius before the
        // first (destination-only-disabled) pass. Our nearest-only snap can
        // force that pass to fail and fall back to a destination-only entry.
        // When that happened, retry with the full radius candidate set and
        // destination-only entry disabled.
        let used_destination_only = solution.steps.iter().enumerate().any(|(i, s)| {
            i > 0
                && i + 1 < solution.steps.len()
                && self.graph.edges[s.edge_idx as usize].is_destination_only()
        });
        if used_destination_only {
            if let (Ok(all_starts), Ok(all_goals)) = (
                self.snap_for_route_all(&origin, 50.0, &costing),
                self.snap_for_route_all(&destination, 150.0, &costing),
            ) {
                if let Ok(strict) =
                    search::find_route_strict(&self.graph, &costing, &all_starts, &all_goals)
                {
                    solution = strict;
                }
            }
        }
        let origin_side = narrative::side_of_street(
            &self.graph,
            solution.steps[0].edge_idx,
            origin.lat,
            origin.lon,
        );
        let destination_side = narrative::side_of_street(
            &self.graph,
            solution.steps[solution.steps.len() - 1].edge_idx,
            destination.lat,
            destination.lon,
        );
        narrative::build_route_json_with_sides(
            &self.graph,
            &solution,
            origin_side,
            destination_side,
        )
        .map_err(ApiError::internal)
    }

    pub fn locate_json(&self, request: &Value) -> Result<Value, ApiError> {
        let obj = request
            .as_object()
            .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;
        let locations = obj
            .get("locations")
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::bad_request("locations must be an array"))?;
        if locations.is_empty() {
            return Ok(json!([]));
        }
        let costing = CostModel::new(CostingOptions::default());
        let mut responses = Vec::new();
        for value in locations {
            let loc = parse_location(value, 25.0)?;
            let radius = if loc.radius > 0.0 { loc.radius } else { 25.0 };
            let mut candidates = keep_nearest(self.graph.snap_candidates(
                loc.lat,
                loc.lon,
                radius,
                loc.heading,
                loc.heading_tolerance,
                |e| costing.edge_allowed(&self.graph, e),
                8,
            ));
            if candidates.is_empty() && loc.heading.is_some() {
                candidates = keep_nearest(self.graph.snap_candidates(
                    loc.lat,
                    loc.lon,
                    radius,
                    None,
                    loc.heading_tolerance,
                    |e| costing.edge_allowed(&self.graph, e),
                    8,
                ));
            }
            if candidates.is_empty() {
                if locations.len() == 1 {
                    return Ok(json!([]));
                }
                responses.push(json!({ "edges": [] }));
                continue;
            }
            let mut edges = Vec::new();
            for candidate in candidates {
                let edge = &self.graph.edges[candidate.edge_idx as usize];
                edges.push(json!({
                    "edge_info": {
                        "names": self.graph.edge_names(candidate.edge_idx),
                    },
                    "edge": {
                        "speed_limit": edge.speed_limit_kph,
                    },
                }));
            }
            responses.push(json!({ "edges": edges }));
        }
        Ok(Value::Array(responses))
    }

    pub fn route_body(&self, body: &[u8]) -> Result<Vec<u8>, ApiError> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON: {e}")))?;
        let response = self.route_json(&value)?;
        serde_json::to_vec(&response)
            .map_err(|e| ApiError::internal(format!("serialize route: {e}")))
    }

    pub fn locate_body(&self, body: &[u8]) -> Result<Vec<u8>, ApiError> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON: {e}")))?;
        let response = self.locate_json(&value)?;
        serde_json::to_vec(&response)
            .map_err(|e| ApiError::internal(format!("serialize locate: {e}")))
    }
}

fn collect_single_overlay(layers: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let Some(path) = layers else {
        return Ok(None);
    };
    if !path.exists() {
        log::warn!(
            "layers directory {} does not exist; using base pack only",
            path.display()
        );
        return Ok(None);
    }
    let meta = fs::metadata(path)
        .map_err(|e| format!("failed to stat layers path {}: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("layers path {} is not a directory", path.display()));
    }
    let mut out = Vec::new();
    let entries = fs::read_dir(path)
        .map_err(|e| format!("failed to read layers directory {}: {e}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read layers entry: {e}"))?;
        let file_path = entry.path();
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        if file_path.extension().and_then(|s| s.to_str()) == Some("srdelta") {
            out.push(file_path);
        }
    }
    out.sort_by(|a, b| a.file_name().cmp(&b.file_name()).then_with(|| a.cmp(b)));
    if out.len() > 1 {
        return Err(format!(
            "layers directory {} contains {} .srdelta overlays; only one direct base->target overlay is supported (consolidate/replace prior overlays with a direct delta)",
            path.display(),
            out.len()
        ));
    }
    Ok(out.pop())
}
