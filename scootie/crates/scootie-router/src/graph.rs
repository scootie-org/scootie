//! In-memory routing graph built from shared-format records, plus spatial snapping.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use scootie_router_format as fmt;

use crate::geo;

pub const NONE_KEY: u64 = fmt::NONE_KEY;
pub const CELL_SIZE_DEG_E7: i32 = fmt::CELL_SIZE_DEG_E7;

/// NodeRecord::flags bits mirroring Valhalla `NodeInfo` access and barrier state.
pub const TAGGED_ACCESS: u32 = 1 << 4;
pub const PRIVATE_ACCESS: u32 = 1 << 5;
pub const BOLLARD: u32 = 1 << 6;

#[derive(Clone, Debug)]
pub struct Node {
    pub key: u64,
    pub lat_e7: i32,
    pub lon_e7: i32,
    pub density: u8,
    pub flags: u32,
    pub incoming: Vec<u32>,
    pub outgoing: Vec<u32>,
    pub turn_matrix: Vec<u8>,
    /// Every transition cell is forbidden (a node-access barrier encoded by
    /// mapgen as an all-forbidden turn matrix). Valhalla allows a U-turn at
    /// such a node but no pass-through.
    pub barrier_blocked: bool,
    /// The pack splits a single OSM way at a tagged interior node (traffic
    /// signal, crossing, bus stop, ...), but Valhalla's graph builder keeps
    /// non-intersection tagged nodes inside the edge instead of creating a
    /// graph node. Transition costs, turn restrictions, and node flags at
    /// such a synthetic split do not exist in Valhalla.
    pub synthetic_split: bool,
}

impl Node {
    pub fn lat(&self) -> f64 {
        self.lat_e7 as f64 * 1e-7
    }

    pub fn lon(&self) -> f64 {
        self.lon_e7 as f64 * 1e-7
    }

    pub fn drive_on_right(&self) -> bool {
        self.flags & fmt::node_flags::DRIVE_ON_RIGHT != 0
    }

    pub fn is_motorway_junction(&self) -> bool {
        self.flags & fmt::node_flags::MOTORWAY_JUNCTION != 0
    }

    pub fn has_traffic_signal(&self) -> bool {
        self.flags & fmt::node_flags::TRAFFIC_SIGNAL != 0
    }

    pub fn turn_cell(&self, in_pos: usize, out_pos: usize) -> fmt::TurnCell {
        let out_count = self.outgoing.len();
        if in_pos >= self.incoming.len() || out_pos >= out_count || out_count == 0 {
            return fmt::TurnCell::default();
        }
        let offset = (in_pos * out_count + out_pos) * 2;
        if offset + 1 >= self.turn_matrix.len() {
            return fmt::TurnCell::default();
        }
        let lo = self.turn_matrix[offset];
        let hi = self.turn_matrix[offset + 1];
        fmt::TurnCell {
            turn_type: lo & 0x0f,
            stop_impact: (lo >> 4) & 0x0f,
            edge_to_right: hi & 0x01 != 0,
            edge_to_left: hi & 0x02 != 0,
            forbidden: hi & 0x04 != 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Edge {
    pub key: u64,
    pub from: u32,
    pub to: u32,
    pub way_id: u64,
    pub llindex: u32,
    pub name_key: u64,
    pub ref_key: u64,
    /// Ordered Valhalla `EdgeInfo::GetNames(false)` tokens.
    pub names: Vec<fmt::EdgeNameRef>,
    /// Valhalla `DirectedEdge::lanecount()`.
    pub lane_count: u8,
    /// Valhalla `DirectedEdge::name_consistency()` local-edge mask.
    pub name_consistency: u8,
    pub geom_key: u64,
    pub speed_kph: u16,
    pub speed_limit_kph: u8,
    pub length_m: u32,
    pub grade_index: u8,
    pub road_class: u8,
    pub use_type: u8,
    pub surface: u8,
    pub density: u8,
    pub flags: u32,
    pub access_forward: u16,
    pub access_reverse: u16,
    pub geom_reversed: bool,
    pub geom_idx: u32,
    pub start_heading: f32,
    pub end_heading: f32,
    pub from_out_idx: u32,
    pub to_in_idx: u32,
}

impl Edge {
    pub fn is_roundabout(&self) -> bool {
        self.flags & fmt::edge_flags::ROUNDABOUT != 0
    }

    pub fn is_ramp(&self) -> bool {
        self.use_type == fmt::use_type::RAMP || self.flags & fmt::edge_flags::RAMP != 0
    }

    pub fn is_turn_channel(&self) -> bool {
        self.use_type == fmt::use_type::TURN_CHANNEL
            || self.flags & fmt::edge_flags::TURN_CHANNEL != 0
    }

    pub fn is_link(&self) -> bool {
        self.is_ramp() || self.is_turn_channel()
    }

    pub fn is_ferry(&self) -> bool {
        self.use_type == fmt::use_type::FERRY || self.flags & fmt::edge_flags::FERRY != 0
    }

    pub fn is_destination_only(&self) -> bool {
        // Valhalla pbfgraphparser forces destination_only for these uses even
        // when the OSM way has no destination access tag.
        self.flags & fmt::edge_flags::DESTINATION_ONLY != 0
            || matches!(
                self.use_type,
                fmt::use_type::DRIVEWAY | fmt::use_type::PARKING_AISLE | fmt::use_type::DRIVE_THRU
            )
    }

    pub fn is_internal(&self) -> bool {
        self.flags & fmt::edge_flags::INTERNAL != 0
    }

    pub fn is_barrier(&self) -> bool {
        self.flags & fmt::edge_flags::BARRIER != 0
    }

    /// Valhalla `DirectedEdge::traffic_signal()` from an edge shape node.
    pub fn is_traffic_signal(&self) -> bool {
        self.flags & fmt::edge_flags::TRAFFIC_SIGNAL != 0
    }

    /// Valhalla `DirectedEdge::stop_sign()`.
    pub fn is_stop_sign(&self) -> bool {
        self.flags & fmt::edge_flags::STOP_SIGN != 0
    }

    /// Valhalla `DirectedEdge::yield_sign()`.
    pub fn is_yield_sign(&self) -> bool {
        self.flags & fmt::edge_flags::YIELD_SIGN != 0
    }

    /// Valhalla `DirectedEdge::not_thru()`.
    pub fn is_not_thru(&self) -> bool {
        self.flags & fmt::edge_flags::NOT_THRU != 0
    }

    pub fn has_name(&self) -> bool {
        self.name_key != NONE_KEY || self.ref_key != NONE_KEY || !self.names.is_empty()
    }

    pub fn name_consistency_with(&self, local_edge_index: usize) -> bool {
        local_edge_index < 8 && self.name_consistency & (1u8 << local_edge_index) != 0
    }
}

#[derive(Clone, Debug)]
pub struct Restriction {
    pub kind: u8,
    /// Concatenated from_edges + via_edges runtime edge indexes.
    pub pattern: Vec<u32>,
    pub to: Vec<u32>,
}

#[derive(Clone, Debug)]
pub struct SnapCandidate {
    pub edge_idx: u32,
    pub fraction: f64,
    pub distance_m: f64,
    pub snap_lat: f64,
    pub snap_lon: f64,
    pub snap_heading: f64,
}

#[derive(Clone, Debug, Default)]
pub struct ShortcutMeta {
    pub first_base: u32,
    pub last_base: u32,
    pub chain_start: u32,
    pub chain_len: u32,
    pub fwd_mask: u32,
    pub rev_mask: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    local_outgoing: Vec<Vec<u32>>,
    local_incoming: Vec<Vec<u32>>,
    /// Number of base edges from the pack; edges beyond this are runtime shortcuts.
    pub base_edge_count: usize,
    pub shortcuts: Vec<ShortcutMeta>,
    pub shortcut_chain: Vec<u32>,
    pub shortcut_out_off: Vec<u32>,
    pub shortcut_out_edges: Vec<u32>,
    pub shortcut_in_off: Vec<u32>,
    pub shortcut_in_edges: Vec<u32>,
    pub fwd_supersede_bit: Vec<u32>,
    pub rev_supersede_bit: Vec<u32>,
    pub names: HashMap<u64, String>,
    /// Valhalla-compatible sign lists per base edge index.
    pub edge_signs: Vec<Vec<fmt::EdgeSign>>,
    /// Valhalla `DirectedEdge::access_restriction()` mode masks per base edge index.
    pub edge_access_restriction_modes: Vec<u16>,
    /// Valhalla access restriction lists per base edge index.
    pub edge_access_restrictions: Vec<Vec<fmt::EdgeAccessRestriction>>,
    /// Shared edge geometry records in traversal order (forward geometry).
    pub geometries: Vec<Vec<fmt::Point>>,
    pub restrictions: Vec<Restriction>,
    /// Restriction-prefix automaton: index 0 is the empty history.
    pub restriction_prefixes: Vec<Vec<u32>>,
    pub restriction_prefix_map: HashMap<Vec<u32>, u32>,
    /// Fast path for an empty history plus a first restriction edge.
    pub restriction_single_prefix: HashMap<u32, u32>,
    /// For each prefix context id, restrictions whose full pattern is a suffix.
    pub restriction_matches: Vec<Vec<u32>>,
    /// Geometry-derived grid for cells not covered by SpatialRecords.
    pub grid: HashMap<(i32, i32), Vec<u32>>,
    /// Spatial records keyed by `spatial_key(lat_cell, lon_cell)`.
    pub spatial_by_key: HashMap<u64, Vec<u32>>,
    pub max_ferry_speed_kph: f64,
    /// Scale applied to straight-line A* distances so the heuristic remains
    /// admissible even if a pack's recorded edge lengths are shorter than the
    /// endpoint great-circle distance (for example in small synthetic packs).
    pub heuristic_scale: f64,
}

pub(crate) fn edge_has_names(edge: &Edge) -> bool {
    edge.name_key != NONE_KEY || edge.ref_key != NONE_KEY || !edge.names.is_empty()
}

pub(crate) fn compare_local_edge_order(edges: &[Edge], a: u32, b: u32, reverse: bool) -> Ordering {
    let a = &edges[a as usize];
    let b = &edges[b as usize];
    let a_access = if reverse {
        a.access_reverse
    } else {
        a.access_forward
    };
    let b_access = if reverse {
        b.access_reverse
    } else {
        b.access_forward
    };
    (b_access & 1 != 0)
        .cmp(&(a_access & 1 != 0))
        .then_with(|| a.road_class.cmp(&b.road_class))
        .then_with(|| edge_has_names(b).cmp(&edge_has_names(a)))
        .then_with(|| a.llindex.cmp(&b.llindex))
}

#[derive(Clone, Copy)]
struct PhysicalEdge {
    way_id: u64,
    from: u32,
    to: u32,
}

#[derive(Clone, Copy)]
struct DfsFrame {
    node: u32,
    parent_edge: usize,
    next_neighbor: usize,
}

/// Nodes on a same-way cycle are real loop intersections, not synthetic splits.
/// An undirected edge is on a cycle exactly when it is not a bridge.
fn loop_intersection_nodes(edges: &[Edge], node_count: usize) -> Vec<bool> {
    let mut physical = Vec::new();
    let mut seen = HashSet::new();
    for edge in edges {
        if edge.way_id == 0 {
            continue;
        }
        let from = edge.from.min(edge.to);
        let to = edge.from.max(edge.to);
        if seen.insert((edge.way_id, edge.geom_key, from, to)) {
            physical.push(PhysicalEdge {
                way_id: edge.way_id,
                from: edge.from,
                to: edge.to,
            });
        }
    }
    let mut by_way: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (idx, edge) in physical.iter().enumerate() {
        by_way.entry(edge.way_id).or_default().push(idx);
    }

    let mut result = vec![false; node_count];
    let mut discovery = vec![0u32; node_count];
    let mut low = vec![0u32; node_count];
    let mut bridge = vec![false; physical.len()];
    for (_, ids) in by_way {
        if ids.len() == 1 {
            let edge = physical[ids[0]];
            if edge.from == edge.to {
                result[edge.from as usize] = true;
            }
            continue;
        }
        let mut adjacency: HashMap<u32, Vec<(u32, usize)>> = HashMap::new();
        for &idx in &ids {
            bridge[idx] = false;
            let edge = physical[idx];
            adjacency.entry(edge.from).or_default().push((edge.to, idx));
            adjacency.entry(edge.to).or_default().push((edge.from, idx));
        }
        for &node in adjacency.keys() {
            discovery[node as usize] = 0;
            low[node as usize] = 0;
        }

        let mut time = 1u32;
        for &start in adjacency.keys() {
            if discovery[start as usize] != 0 {
                continue;
            }
            discovery[start as usize] = time;
            low[start as usize] = time;
            time += 1;
            let mut stack = vec![DfsFrame {
                node: start,
                parent_edge: usize::MAX,
                next_neighbor: 0,
            }];
            while !stack.is_empty() {
                let frame = *stack.last().unwrap();
                let node = frame.node as usize;
                let neighbors = &adjacency[&frame.node];
                if frame.next_neighbor < neighbors.len() {
                    stack.last_mut().unwrap().next_neighbor += 1;
                    let (to, edge_idx) = neighbors[frame.next_neighbor];
                    if edge_idx == frame.parent_edge {
                        continue;
                    }
                    if discovery[to as usize] == 0 {
                        discovery[to as usize] = time;
                        low[to as usize] = time;
                        time += 1;
                        stack.push(DfsFrame {
                            node: to,
                            parent_edge: edge_idx,
                            next_neighbor: 0,
                        });
                    } else {
                        low[node] = low[node].min(discovery[to as usize]);
                    }
                } else {
                    let finished = stack.pop().unwrap();
                    if let Some(parent) = stack.last_mut() {
                        let parent_idx = parent.node as usize;
                        let finished_idx = finished.node as usize;
                        low[parent_idx] = low[parent_idx].min(low[finished_idx]);
                        if low[finished_idx] > discovery[parent_idx] {
                            bridge[finished.parent_edge] = true;
                        }
                    }
                }
            }
        }
        for &idx in &ids {
            if !bridge[idx] {
                let edge = physical[idx];
                result[edge.from as usize] = true;
                result[edge.to as usize] = true;
            }
        }
    }
    result
}

fn record_decode_context(kind: &str, key: u64, err: fmt::FormatError) -> String {
    format!("malformed {kind} record {key:#x}: {err}")
}

impl Graph {
    pub fn build(records: Vec<fmt::RawRecord>) -> Result<Self, String> {
        let mut names: HashMap<u64, String> = HashMap::new();
        let mut sign_records: HashMap<u64, Vec<fmt::EdgeSign>> = HashMap::new();
        let mut access_restriction_records: HashMap<u64, fmt::EdgeAccessRestrictionRecord> =
            HashMap::new();
        let mut raw_nodes: Vec<fmt::NodeRecord> = Vec::new();
        let mut raw_edges: Vec<fmt::EdgeRecord> = Vec::new();
        let mut geoms: HashMap<u64, Vec<fmt::Point>> = HashMap::new();
        let mut raw_restrictions: Vec<fmt::ViaRestrictionRecord> = Vec::new();
        let mut restriction_keys: HashSet<u64> = HashSet::new();
        let mut raw_spatial: Vec<fmt::SpatialRecord> = Vec::new();

        for record in records {
            if record.key == NONE_KEY {
                return Err(format!(
                    "invalid zero key for record kind {}",
                    record.kind as u8
                ));
            }
            match record.kind {
                fmt::RecordKind::Name => {
                    let name = fmt::NameRecord::decode(&record.payload)
                        .map_err(|e| record_decode_context("name", record.key, e))?;
                    if let Some(sign_record) = fmt::EdgeSignRecord::decode_text(&name.text)
                        .map_err(|e| record_decode_context("sign", record.key, e))?
                    {
                        if sign_record.edge_key == NONE_KEY {
                            return Err(format!(
                                "sign record {:#x} references zero edge key",
                                record.key
                            ));
                        }
                        if sign_records
                            .insert(sign_record.edge_key, sign_record.signs)
                            .is_some()
                        {
                            return Err(format!(
                                "duplicate sign record for edge {:#x}",
                                sign_record.edge_key
                            ));
                        }
                    } else if let Some(ar_record) =
                        fmt::EdgeAccessRestrictionRecord::decode_text(&name.text).map_err(|e| {
                            record_decode_context("access restriction", record.key, e)
                        })?
                    {
                        if ar_record.edge_key == NONE_KEY {
                            return Err(format!(
                                "access restriction record {:#x} references zero edge key",
                                record.key
                            ));
                        }
                        let edge_key = ar_record.edge_key;
                        if access_restriction_records
                            .insert(edge_key, ar_record)
                            .is_some()
                        {
                            return Err(format!(
                                "duplicate access restriction record for edge {edge_key:#x}"
                            ));
                        }
                    } else if names.insert(record.key, name.text).is_some() {
                        return Err(format!("duplicate name record {:#x}", record.key));
                    }
                }
                fmt::RecordKind::Node => {
                    let node = fmt::NodeRecord::decode(record.key, &record.payload)
                        .map_err(|e| record_decode_context("node", record.key, e))?;
                    raw_nodes.push(node);
                }
                fmt::RecordKind::Edge => {
                    let edge = fmt::EdgeRecord::decode(record.key, &record.payload)
                        .map_err(|e| record_decode_context("edge", record.key, e))?;
                    raw_edges.push(edge);
                }
                fmt::RecordKind::Geometry => {
                    let geom = fmt::GeometryRecord::decode(&record.payload)
                        .map_err(|e| record_decode_context("geometry", record.key, e))?;
                    if geoms.insert(record.key, geom.points).is_some() {
                        return Err(format!("duplicate geometry record {:#x}", record.key));
                    }
                }
                fmt::RecordKind::ViaRestriction => {
                    let restriction =
                        fmt::ViaRestrictionRecord::decode(record.key, &record.payload)
                            .map_err(|e| record_decode_context("via restriction", record.key, e))?;
                    if !restriction_keys.insert(record.key) {
                        return Err(format!(
                            "duplicate via restriction record {:#x}",
                            record.key
                        ));
                    }
                    raw_restrictions.push(restriction);
                }
                fmt::RecordKind::Spatial => {
                    let spatial = fmt::SpatialRecord::decode(record.key, &record.payload)
                        .map_err(|e| record_decode_context("spatial", record.key, e))?;
                    raw_spatial.push(spatial);
                }
            }
        }

        // Stable runtime ordering by key; node adjacency order stays as recorded
        // because the turn matrix is indexed by that order. Packs are already
        // sorted, so avoid sorting multi-million-record vectors in the common case.
        if !raw_nodes.windows(2).all(|w| w[0].key <= w[1].key) {
            raw_nodes.sort_by_key(|n| n.key);
        }
        if !raw_edges.windows(2).all(|w| w[0].key <= w[1].key) {
            raw_edges.sort_by_key(|e| e.key);
        }
        for pair in raw_nodes.windows(2) {
            if pair[0].key == pair[1].key {
                return Err(format!("duplicate node record {:#x}", pair[0].key));
            }
        }
        for pair in raw_edges.windows(2) {
            if pair[0].key == pair[1].key {
                return Err(format!("duplicate edge record {:#x}", pair[0].key));
            }
        }

        for node in &raw_nodes {
            if node.lat_e7 < -900_000_000 || node.lat_e7 > 900_000_000 {
                return Err(format!("node {:#x} latitude out of range", node.key));
            }
            if node.lon_e7 < -1_800_000_000 || node.lon_e7 > 1_800_000_000 {
                return Err(format!("node {:#x} longitude out of range", node.key));
            }
            if node.density > 15 {
                return Err(format!(
                    "node {:#x} density {} out of range",
                    node.key, node.density
                ));
            }
            let expected = node
                .incoming
                .len()
                .checked_mul(node.outgoing.len())
                .and_then(|n| n.checked_mul(2))
                .ok_or_else(|| format!("node {:#x} turn matrix size overflow", node.key))?;
            if node.turn_matrix.len() != expected {
                return Err(format!(
                    "node {:#x} turn matrix has {} bytes, expected {expected}",
                    node.key,
                    node.turn_matrix.len()
                ));
            }
            validate_turn_matrix(node)?;
        }

        // Validate and freeze shared geometry storage before building edges/grids.
        let mut geom_entries: Vec<(u64, Vec<fmt::Point>)> = geoms.into_iter().collect();
        geom_entries.sort_by_key(|(k, _)| *k);
        let mut geometries: Vec<Vec<fmt::Point>> = Vec::with_capacity(geom_entries.len());
        let mut geometry_by_key: HashMap<u64, u32> = HashMap::with_capacity(geom_entries.len());
        for (key, points) in geom_entries {
            if points.is_empty() {
                return Err(format!("geometry {key:#x} is empty"));
            }
            for p in &points {
                if p.lat_e7 < -900_000_000 || p.lat_e7 > 900_000_000 {
                    return Err(format!(
                        "geometry {key:#x} latitude {}e-7 out of range",
                        p.lat_e7
                    ));
                }
                if p.lon_e7 < -1_800_000_000 || p.lon_e7 > 1_800_000_000 {
                    return Err(format!(
                        "geometry {key:#x} longitude {}e-7 out of range",
                        p.lon_e7
                    ));
                }
            }
            geometry_by_key.insert(key, geometries.len() as u32);
            geometries.push(points);
        }

        let mut node_by_key: HashMap<u64, u32> = HashMap::new();
        for (idx, node) in raw_nodes.iter().enumerate() {
            node_by_key.insert(node.key, idx as u32);
        }
        let mut edge_by_key: HashMap<u64, u32> = HashMap::new();
        for (idx, edge) in raw_edges.iter().enumerate() {
            edge_by_key.insert(edge.key, idx as u32);
        }

        let mut edges: Vec<Edge> = Vec::with_capacity(raw_edges.len());
        for raw in &raw_edges {
            let from = *node_by_key.get(&raw.from).ok_or_else(|| {
                format!(
                    "edge {:#x} references missing from node {:#x}",
                    raw.key, raw.from
                )
            })?;
            let to = *node_by_key.get(&raw.to).ok_or_else(|| {
                format!(
                    "edge {:#x} references missing to node {:#x}",
                    raw.key, raw.to
                )
            })?;
            let geom_idx = *geometry_by_key.get(&raw.geom_key).ok_or_else(|| {
                format!(
                    "edge {:#x} references missing geometry {:#x}",
                    raw.key, raw.geom_key
                )
            })?;
            if raw.surface > 7 {
                return Err(format!(
                    "edge {:#x} surface {} out of range",
                    raw.key, raw.surface
                ));
            }
            if raw.road_class > 7 {
                return Err(format!(
                    "edge {:#x} road_class {} out of range",
                    raw.key, raw.road_class
                ));
            }
            if raw.grade_index > 15 {
                return Err(format!(
                    "edge {:#x} grade_index {} out of range",
                    raw.key, raw.grade_index
                ));
            }
            if raw.density > 15 {
                return Err(format!(
                    "edge {:#x} density {} out of range",
                    raw.key, raw.density
                ));
            }
            if raw.lane_count > 15 {
                return Err(format!(
                    "edge {:#x} lane_count {} out of range",
                    raw.key, raw.lane_count
                ));
            }
            if raw.name_key != NONE_KEY && !names.contains_key(&raw.name_key) {
                return Err(format!(
                    "edge {:#x} references missing name {:#x}",
                    raw.key, raw.name_key
                ));
            }
            if raw.ref_key != NONE_KEY && !names.contains_key(&raw.ref_key) {
                return Err(format!(
                    "edge {:#x} references missing ref {:#x}",
                    raw.key, raw.ref_key
                ));
            }
            for name in &raw.names {
                if name.key == NONE_KEY || !names.contains_key(&name.key) {
                    return Err(format!(
                        "edge {:#x} references missing ordered name {:#x}",
                        raw.key, name.key
                    ));
                }
            }
            // Valhalla steadies edge headings over a road-class dependent
            // distance from the node (GetOffsetForHeading), not the immediate
            // geometry segment. Turn types and instructions depend on it.
            let geom = &geometries[geom_idx as usize];
            let start_heading = node_heading(raw, geom, raw.from) as f32;
            let end_heading = ((node_heading(raw, geom, raw.to) + 180) % 360) as f32;
            edges.push(Edge {
                key: raw.key,
                from,
                to,
                way_id: raw.way_id,
                llindex: raw.llindex,
                name_key: raw.name_key,
                ref_key: raw.ref_key,
                names: raw.names.clone(),
                lane_count: raw.lane_count,
                name_consistency: raw.name_consistency,
                geom_key: raw.geom_key,
                speed_kph: raw.speed_kph,
                speed_limit_kph: raw.speed_limit_kph,
                length_m: raw.length_m,
                grade_index: raw.grade_index,
                road_class: raw.road_class,
                use_type: raw.use_type,
                surface: raw.surface,
                density: raw.density,
                flags: raw.flags,
                access_forward: raw.access_forward,
                access_reverse: raw.access_reverse,
                geom_reversed: raw.geom_reversed,
                geom_idx,
                start_heading,
                end_heading,
                from_out_idx: u32::MAX,
                to_in_idx: u32::MAX,
            });
        }
        drop(raw_edges);
        drop(geometry_by_key);

        let loop_nodes = loop_intersection_nodes(&edges, raw_nodes.len());
        let mut nodes: Vec<Node> = Vec::with_capacity(raw_nodes.len());
        for raw in raw_nodes {
            let node_idx = *node_by_key.get(&raw.key).unwrap();
            let mut outgoing: Vec<u32> = Vec::with_capacity(raw.outgoing.len());
            for &key in &raw.outgoing {
                let eidx = *edge_by_key.get(&key).ok_or_else(|| {
                    format!(
                        "node {:#x} outgoing references missing edge {:#x}",
                        raw.key, key
                    )
                })?;
                let edge = &mut edges[eidx as usize];
                if edge.from != node_idx {
                    return Err(format!(
                        "node {:#x} outgoing edge {:#x} has different from node",
                        raw.key, key
                    ));
                }
                if edge.from_out_idx != u32::MAX {
                    return Err(format!("edge {:#x} listed twice in outgoing lists", key));
                }
                edge.from_out_idx = outgoing.len() as u32;
                outgoing.push(eidx);
            }
            let mut incoming: Vec<u32> = Vec::with_capacity(raw.incoming.len());
            for &key in &raw.incoming {
                let eidx = *edge_by_key.get(&key).ok_or_else(|| {
                    format!(
                        "node {:#x} incoming references missing edge {:#x}",
                        raw.key, key
                    )
                })?;
                let edge = &mut edges[eidx as usize];
                if edge.to != node_idx {
                    return Err(format!(
                        "node {:#x} incoming edge {:#x} has different to node",
                        raw.key, key
                    ));
                }
                if edge.to_in_idx != u32::MAX {
                    return Err(format!("edge {:#x} listed twice in incoming lists", key));
                }
                edge.to_in_idx = incoming.len() as u32;
                incoming.push(eidx);
            }
            let barrier_blocked = !raw.turn_matrix.is_empty()
                && raw
                    .turn_matrix
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|pair| pair[1] & 0x04 != 0);
            let has_forbidden = raw
                .turn_matrix
                .as_chunks::<2>()
                .0
                .iter()
                .any(|pair| pair[1] & 0x04 != 0);
            let mut synthetic_split = false;
            if !barrier_blocked
                && !has_forbidden
                && raw.flags & fmt::node_flags::GATE == 0
                && !incoming.is_empty()
                && !outgoing.is_empty()
            {
                let mut way_id: Option<u64> = None;
                let mut same_way = true;
                let mut neighbors = [u32::MAX; 3];
                let mut neighbor_count = 0usize;
                for eidx in incoming.iter().chain(outgoing.iter()) {
                    let edge = &edges[*eidx as usize];
                    if let Some(prev) = way_id {
                        if prev != edge.way_id {
                            same_way = false;
                            break;
                        }
                    } else {
                        way_id = Some(edge.way_id);
                    }
                    let other = if edge.from == node_idx {
                        edge.to
                    } else {
                        edge.from
                    };
                    if !neighbors[..neighbor_count].contains(&other) {
                        if neighbor_count == 3 {
                            neighbor_count = 4;
                            break;
                        }
                        neighbors[neighbor_count] = other;
                        neighbor_count += 1;
                    }
                }
                synthetic_split = same_way && neighbor_count == 2 && !loop_nodes[node_idx as usize];
            }
            nodes.push(Node {
                key: raw.key,
                lat_e7: raw.lat_e7,
                lon_e7: raw.lon_e7,
                density: raw.density,
                flags: raw.flags,
                incoming,
                outgoing,
                turn_matrix: raw.turn_matrix,
                barrier_blocked,
                synthetic_split,
            });
        }
        for edge in &edges {
            if edge.from_out_idx == u32::MAX {
                return Err(format!(
                    "edge {:#x} is not in its from node {:#x} outgoing list",
                    edge.key, nodes[edge.from as usize].key
                ));
            }
            if edge.to_in_idx == u32::MAX {
                return Err(format!(
                    "edge {:#x} is not in its to node {:#x} incoming list",
                    edge.key, nodes[edge.to as usize].key
                ));
            }
        }

        drop(node_by_key);
        let mut restrictions: Vec<Restriction> = Vec::new();
        let mut restriction_by_key: Vec<(u64, fmt::ViaRestrictionRecord)> =
            raw_restrictions.into_iter().map(|r| (r.key, r)).collect();
        restriction_by_key.sort_by_key(|(k, _)| *k);
        for (key, raw) in restriction_by_key {
            if raw.kind != fmt::via_restriction_kind::NO
                && raw.kind != fmt::via_restriction_kind::ONLY
            {
                return Err(format!(
                    "via restriction {:#x} has unknown kind {}",
                    key, raw.kind
                ));
            }
            let map_keys = |keys: &[u64], what: &str| -> Result<Vec<u32>, String> {
                keys.iter()
                    .map(|k| {
                        edge_by_key.get(k).copied().ok_or_else(|| {
                            format!(
                                "via restriction {:#x} references missing {what} edge {:#x}",
                                key, k
                            )
                        })
                    })
                    .collect()
            };
            let from = map_keys(&raw.from_edges, "from")?;
            let via = map_keys(&raw.via_edges, "via")?;
            let to = map_keys(&raw.to_edges, "to")?;
            let mut pattern = Vec::with_capacity(from.len() + via.len());
            pattern.extend_from_slice(&from);
            pattern.extend_from_slice(&via);
            if pattern.is_empty() || to.is_empty() {
                return Err(format!(
                    "via restriction {:#x} has an empty pattern or target list",
                    key
                ));
            }
            restrictions.push(Restriction {
                kind: raw.kind,
                pattern,
                to,
            });
        }

        // Build the restriction-prefix automaton. Prefixes are all non-empty
        // prefixes of restriction patterns; context id 0 means empty history.
        let mut restriction_prefixes: Vec<Vec<u32>> = vec![Vec::new()];
        let mut restriction_prefix_map: HashMap<Vec<u32>, u32> = HashMap::new();
        for restriction in &restrictions {
            for len in 1..=restriction.pattern.len() {
                let prefix = restriction.pattern[..len].to_vec();
                if !restriction_prefix_map.contains_key(&prefix) {
                    let id = restriction_prefixes.len() as u32;
                    restriction_prefix_map.insert(prefix.clone(), id);
                    restriction_prefixes.push(prefix);
                }
            }
        }
        let mut restriction_single_prefix: HashMap<u32, u32> = HashMap::new();
        for (id, prefix) in restriction_prefixes.iter().enumerate().skip(1) {
            if prefix.len() == 1 {
                restriction_single_prefix.insert(prefix[0], id as u32);
            }
        }
        let mut restriction_matches: Vec<Vec<u32>> = vec![Vec::new(); restriction_prefixes.len()];
        for (id, prefix) in restriction_prefixes.iter().enumerate().skip(1) {
            for (ridx, restriction) in restrictions.iter().enumerate() {
                let plen = restriction.pattern.len();
                if prefix.len() >= plen
                    && &prefix[prefix.len() - plen..] == restriction.pattern.as_slice()
                {
                    restriction_matches[id].push(ridx as u32);
                }
            }
        }

        let mut spatial_by_key: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut spatial_edge_covered: Vec<bool> = vec![false; edges.len()];
        let mut raw_spatial_sorted = raw_spatial;
        raw_spatial_sorted.sort_by_key(|s| s.key);
        for raw in raw_spatial_sorted {
            let mut list = Vec::with_capacity(raw.edges.len());
            for key in &raw.edges {
                let eidx = edge_by_key.get(key).copied().ok_or_else(|| {
                    format!(
                        "spatial record {:#x} references missing edge {:#x}",
                        raw.key, key
                    )
                })?;
                list.push(eidx);
                spatial_edge_covered[eidx as usize] = true;
            }
            list.sort_unstable();
            list.dedup();
            if spatial_by_key.insert(raw.key, list).is_some() {
                return Err(format!("duplicate spatial record {:#x}", raw.key));
            }
        }

        let mut edge_signs = vec![Vec::new(); edges.len()];
        for (edge_key, signs) in sign_records {
            let idx = *edge_by_key
                .get(&edge_key)
                .ok_or_else(|| format!("sign record references missing edge {edge_key:#x}"))?;
            edge_signs[idx as usize] = signs;
        }
        let mut edge_access_restriction_modes = vec![0u16; edges.len()];
        let mut edge_access_restrictions = vec![Vec::new(); edges.len()];
        for (edge_key, ar_record) in access_restriction_records {
            let idx = *edge_by_key.get(&edge_key).ok_or_else(|| {
                format!("access restriction record references missing edge {edge_key:#x}")
            })?;
            edge_access_restriction_modes[idx as usize] = ar_record.modes;
            edge_access_restrictions[idx as usize] = ar_record.restrictions;
        }
        drop(edge_by_key);
        // Only rasterize geometry into the fallback grid for edges not listed
        // in SpatialRecords; real packs cover all edges via spatial records.
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (eidx, edge) in edges.iter().enumerate() {
            if spatial_edge_covered[eidx] {
                continue;
            }
            let eidx = eidx as u32;
            let geom = &geometries[edge.geom_idx as usize];
            let get_point = |i: usize| -> fmt::Point {
                if edge.geom_reversed {
                    geom[geom.len() - 1 - i]
                } else {
                    geom[i]
                }
            };
            for i in 0..geom.len() {
                let p = get_point(i);
                let cell = fmt::spatial_cell(p.lat_e7, p.lon_e7);
                push_grid(&mut grid, cell, eidx);
            }
            for pair_i in 0..geom.len().saturating_sub(1) {
                let a = get_point(pair_i);
                let b = get_point(pair_i + 1);
                let (lat1, lon1) = fmt::spatial_cell(a.lat_e7, a.lon_e7);
                let (lat2, lon2) = fmt::spatial_cell(b.lat_e7, b.lon_e7);
                let lat_lo = lat1.min(lat2);
                let lat_hi = lat1.max(lat2);
                let lon_lo = lon1.min(lon2);
                let lon_hi = lon1.max(lon2);
                let cell_count = (lat_hi - lat_lo + 1) as u64 * (lon_hi - lon_lo + 1) as u64;
                if cell_count > 1_000_000 {
                    return Err(format!(
                        "edge {:#x} geometry segment spans {cell_count} spatial cells",
                        edge.key
                    ));
                }
                for latc in lat_lo..=lat_hi {
                    for lonc in lon_lo..=lon_hi {
                        push_grid(&mut grid, (latc, lonc), eidx);
                    }
                }
            }
        }
        for list in grid.values_mut() {
            list.sort_unstable();
            list.dedup();
        }

        let mut max_ferry_speed_kph: f64 = 0.0;
        let mut heuristic_scale = 1.0f64;
        for edge in &edges {
            if edge.is_ferry() {
                max_ferry_speed_kph = max_ferry_speed_kph.max(edge.speed_kph as f64);
            }
            let from_node = &nodes[edge.from as usize];
            let to_node = &nodes[edge.to as usize];
            let endpoint_distance = geo::haversine_m(
                from_node.lat(),
                from_node.lon(),
                to_node.lat(),
                to_node.lon(),
            );
            if endpoint_distance > 1e-6 {
                // Geometry length rounding can make a tiny edge's integer
                // length up to 0.5 m shorter than its endpoint chord. Add that
                // slack so a single tiny edge cannot collapse the global
                // heuristic scale to 2/3, while truly mismatched synthetic
                // lengths still scale the heuristic down.
                let ratio = ((edge.length_m as f64 + 0.5) / endpoint_distance).min(1.0);
                if ratio < heuristic_scale {
                    heuristic_scale = ratio;
                }
            }
        }
        heuristic_scale = heuristic_scale.clamp(0.0, 1.0);

        let base_edge_count = edges.len();
        let mut local_outgoing: Vec<Vec<u32>> =
            nodes.iter().map(|node| node.outgoing.clone()).collect();
        let mut local_incoming: Vec<Vec<u32>> =
            nodes.iter().map(|node| node.incoming.clone()).collect();
        for list in &mut local_outgoing {
            list.sort_by(|&a, &b| compare_local_edge_order(&edges, a, b, false));
        }
        for list in &mut local_incoming {
            list.sort_by(|&a, &b| compare_local_edge_order(&edges, a, b, true));
        }
        let mut graph = Self {
            nodes,
            edges,
            local_outgoing,
            local_incoming,
            base_edge_count,
            shortcuts: Vec::new(),
            shortcut_chain: Vec::new(),
            shortcut_out_off: Vec::new(),
            shortcut_out_edges: Vec::new(),
            shortcut_in_off: Vec::new(),
            shortcut_in_edges: Vec::new(),
            fwd_supersede_bit: vec![0; base_edge_count],
            rev_supersede_bit: vec![0; base_edge_count],
            names,
            edge_signs,
            edge_access_restriction_modes,
            edge_access_restrictions,
            geometries,
            restrictions,
            restriction_prefixes,
            restriction_prefix_map,
            restriction_single_prefix,
            restriction_matches,
            grid,
            spatial_by_key,
            max_ferry_speed_kph,
            heuristic_scale,
        };
        crate::shortcuts::build_shortcuts(&mut graph);
        Ok(graph)
    }

    pub fn edge_count(&self) -> usize {
        self.base_edge_count
    }

    pub fn shortcut_count(&self) -> usize {
        self.shortcuts.len()
    }

    pub fn is_shortcut_edge(&self, edge_idx: u32) -> bool {
        edge_idx as usize >= self.base_edge_count
    }

    pub fn edge_first_base(&self, edge_idx: u32) -> u32 {
        if edge_idx as usize >= self.base_edge_count {
            self.shortcuts[edge_idx as usize - self.base_edge_count].first_base
        } else {
            edge_idx
        }
    }

    pub fn edge_last_base(&self, edge_idx: u32) -> u32 {
        if edge_idx as usize >= self.base_edge_count {
            self.shortcuts[edge_idx as usize - self.base_edge_count].last_base
        } else {
            edge_idx
        }
    }

    pub fn shortcut_meta(&self, edge_idx: u32) -> Option<&ShortcutMeta> {
        if edge_idx as usize >= self.base_edge_count {
            Some(&self.shortcuts[edge_idx as usize - self.base_edge_count])
        } else {
            None
        }
    }

    pub fn shortcut_chain_slice(&self, edge_idx: u32) -> &[u32] {
        let m = &self.shortcuts[edge_idx as usize - self.base_edge_count];
        let start = m.chain_start as usize;
        &self.shortcut_chain[start..start + m.chain_len as usize]
    }

    pub fn ordered_outgoing(&self, node_idx: u32) -> &[u32] {
        &self.local_outgoing[node_idx as usize]
    }

    pub fn ordered_incoming(&self, node_idx: u32) -> &[u32] {
        &self.local_incoming[node_idx as usize]
    }

    pub fn shortcuts_out(&self, node_idx: u32) -> &[u32] {
        let i = node_idx as usize;
        if self.shortcut_out_off.is_empty() {
            return &[];
        }
        let a = self.shortcut_out_off[i] as usize;
        let b = self.shortcut_out_off[i + 1] as usize;
        &self.shortcut_out_edges[a..b]
    }

    pub fn shortcuts_in(&self, node_idx: u32) -> &[u32] {
        let i = node_idx as usize;
        if self.shortcut_in_off.is_empty() {
            return &[];
        }
        let a = self.shortcut_in_off[i] as usize;
        let b = self.shortcut_in_off[i + 1] as usize;
        &self.shortcut_in_edges[a..b]
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Snap a coordinate to candidate directed edges within radius, optionally
    /// filtered by heading and an edge allow predicate.
    #[allow(clippy::too_many_arguments)]
    pub fn snap_candidates<F: Fn(u32) -> bool>(
        &self,
        lat: f64,
        lon: f64,
        radius_m: f64,
        heading: Option<f64>,
        heading_tolerance: f64,
        allow: F,
        limit: usize,
    ) -> Vec<SnapCandidate> {
        if !lat.is_finite() || !lon.is_finite() || !radius_m.is_finite() || radius_m < 0.0 {
            return Vec::new();
        }
        let lat_e7_f = lat * 1e7;
        let lon_e7_f = lon * 1e7;
        let lat_e7 = lat_e7_f.round() as i64;
        let lon_e7 = lon_e7_f.round() as i64;
        if !(-900_000_000..=900_000_000).contains(&lat_e7)
            || !(-1_800_000_000..=1_800_000_000).contains(&lon_e7)
        {
            return Vec::new();
        }
        let (lat_cell, lon_cell) = fmt::spatial_cell(lat_e7 as i32, lon_e7 as i32);
        let cos_lat = lat.to_radians().cos().abs().max(0.01);
        // Valhalla treats `radius` as a preference radius and keeps searching
        // outward to loki.service_defaults.search_cutoff (35 km) until it finds
        // a reachable edge. The router's /locate contract keeps the 25 m
        // default strict, so only route-style radii expand.
        let search_cutoff = if radius_m > 25.0 + 1e-9 {
            radius_m.max(35_000.0)
        } else {
            radius_m
        };
        let mut search_radius = radius_m;
        let mut results: Vec<SnapCandidate> = Vec::new();
        loop {
            let dlat_cells = ((search_radius / 111_000.0) / 0.01).ceil() as i32;
            let dlon_cells = ((search_radius / (111_000.0 * cos_lat)) / 0.01).ceil() as i32;
            let dlat_cells = dlat_cells.clamp(0, 200);
            let dlon_cells = dlon_cells.clamp(0, 200);
            // Always include neighboring cells when a nonzero radius is searched.
            let dlat_cells = if search_radius > 0.0 {
                dlat_cells.max(1)
            } else {
                dlat_cells
            };
            let dlon_cells = if search_radius > 0.0 {
                dlon_cells.max(1)
            } else {
                dlon_cells
            };

            let mut candidate_edges: Vec<u32> = Vec::new();
            for dlat in -dlat_cells..=dlat_cells {
                for dlon in -dlon_cells..=dlon_cells {
                    let cell = (lat_cell + dlat, lon_cell + dlon);
                    if let Some(list) = self.grid.get(&cell) {
                        candidate_edges.extend_from_slice(list);
                    }
                    let key = fmt::spatial_key(cell.0, cell.1);
                    if let Some(list) = self.spatial_by_key.get(&key) {
                        candidate_edges.extend_from_slice(list);
                    }
                }
            }
            candidate_edges.sort_unstable();
            candidate_edges.dedup();

            let max_distance = search_radius + 1e-6;
            for eidx in candidate_edges {
                if !allow(eidx) {
                    continue;
                }
                let edge = &self.edges[eidx as usize];
                let points = self.edge_points(eidx);
                if points.is_empty() {
                    continue;
                }
                let pts = geo::points_f64(&points);
                let mut best: Option<(f64, f64, f64, usize)> = None; // dist, slat, slon, seg
                if pts.len() == 1 {
                    let d = geo::haversine_m(lat, lon, pts[0].0, pts[0].1);
                    if d <= max_distance {
                        best = Some((d, pts[0].0, pts[0].1, 0));
                    }
                } else {
                    for (seg, pair) in pts.windows(2).enumerate() {
                        let (_, slat, slon, d) = geo::project_segment(
                            lat, lon, pair[0].0, pair[0].1, pair[1].0, pair[1].1,
                        );
                        if best.is_none_or(|b| d < b.0) {
                            best = Some((d, slat, slon, seg));
                        }
                    }
                }
                let Some((distance_m, snap_lat, snap_lon, seg)) = best else {
                    continue;
                };
                let fraction = geo::valhalla_edge_fraction(
                    &self.geometries[edge.geom_idx as usize],
                    edge.length_m,
                    (lat, lon),
                    edge.geom_reversed,
                );
                if distance_m > max_distance {
                    continue;
                }
                let snap_heading = if pts.len() >= 2 {
                    let seg_end = (seg + 1).min(pts.len() - 1);
                    let a = pts[seg_end.saturating_sub(1)];
                    let b = pts[seg_end];
                    let mut h = geo::bearing_deg(a.0, a.1, b.0, b.1);
                    if geo::haversine_m(a.0, a.1, b.0, b.1) < 1e-6 {
                        h = edge.start_heading as f64;
                    }
                    h
                } else {
                    edge.start_heading as f64
                };
                if let Some(h) = heading {
                    if h.is_finite() {
                        let tol = heading_tolerance.max(0.0);
                        if tol < 180.0 && geo::angular_diff_deg(snap_heading, h) > tol + 1e-9 {
                            continue;
                        }
                    }
                }
                results.push(SnapCandidate {
                    edge_idx: eidx,
                    fraction,
                    distance_m,
                    snap_lat,
                    snap_lon,
                    snap_heading,
                });
            }
            if !results.is_empty() || search_radius >= search_cutoff {
                break;
            }
            search_radius = (search_radius.max(1.0) * 4.0).min(search_cutoff);
        }
        results.sort_by(|a, b| {
            a.distance_m
                .total_cmp(&b.distance_m)
                .then_with(|| a.edge_idx.cmp(&b.edge_idx))
        });
        if limit > 0 && results.len() > limit {
            results.truncate(limit);
        }
        results
    }

    /// Oriented geometry points for an edge (from -> to).
    pub fn edge_points(&self, edge_idx: u32) -> Vec<fmt::Point> {
        let edge = &self.edges[edge_idx as usize];
        let geom = &self.geometries[edge.geom_idx as usize];
        if edge.geom_reversed {
            geom.iter().rev().copied().collect()
        } else {
            geom.clone()
        }
    }

    pub fn signs_for_edge(&self, edge_idx: u32) -> &[fmt::EdgeSign] {
        self.edge_signs
            .get(edge_idx as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn edge_names(&self, edge_idx: u32) -> Vec<String> {
        let edge = &self.edges[edge_idx as usize];
        if !edge.names.is_empty() {
            return edge
                .names
                .iter()
                .filter_map(|name| self.names.get(&name.key))
                .map(|text| text.trim())
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .collect();
        }
        let mut out = Vec::new();
        if edge.name_key != NONE_KEY {
            if let Some(text) = self.names.get(&edge.name_key) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
        if edge.ref_key != NONE_KEY {
            if let Some(text) = self.names.get(&edge.ref_key) {
                let trimmed = text.trim();
                if !trimmed.is_empty() && !out.iter().any(|n| n == trimmed) {
                    out.push(trimmed.to_string());
                }
            }
        }
        out
    }

    /// Heading of the edge at its start, following the first distinct segment.
    pub fn edge_start_heading(&self, edge_idx: u32) -> f64 {
        self.edges[edge_idx as usize].start_heading as f64
    }

    /// Heading of the edge as it arrives at its end.
    pub fn edge_end_heading(&self, edge_idx: u32) -> f64 {
        self.edges[edge_idx as usize].end_heading as f64
    }

    /// Geometry-derived turn degree (0..359) from incoming to outgoing edge.
    pub fn turn_degree(&self, from_edge: u32, to_edge: u32) -> u32 {
        let in_heading = self.edge_end_heading(from_edge).round() as i64;
        let out_heading = self.edge_start_heading(to_edge).round() as i64;
        ((out_heading - in_heading + 360).rem_euclid(360)) as u32
    }
}

fn push_grid(grid: &mut HashMap<(i32, i32), Vec<u32>>, cell: (i32, i32), eidx: u32) {
    grid.entry(cell).or_default().push(eidx);
}

/// Heading of an edge's shape oriented outward from `node_key`, matching
/// Valhalla's node-local `node_heading` (`PointLL::HeadingAlongPolyline` with
/// `GetOffsetForHeading` over the edge shape).
fn node_heading(edge: &fmt::EdgeRecord, geom: &[fmt::Point], node_key: u64) -> u16 {
    let n = geom.len();
    if n < 2 {
        return 0;
    }
    let rev = if edge.from == node_key {
        edge.geom_reversed
    } else {
        !edge.geom_reversed
    };
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(n);
    if rev {
        for p in geom.iter().rev() {
            pts.push(geo::quantized_point(*p));
        }
    } else {
        for p in geom {
            pts.push(geo::quantized_point(*p));
        }
    }
    let dist = geo::heading_offset_m(edge.road_class, edge.use_type);
    let heading = geo::heading_along_polyline(&pts, dist, 0, n - 1);
    geo::quantize_node_heading(heading)
}

fn validate_turn_matrix(node: &fmt::NodeRecord) -> Result<(), String> {
    if !node.turn_matrix.len().is_multiple_of(2) {
        return Err(format!("node {:#x} has odd turn matrix length", node.key));
    }
    for i in (0..node.turn_matrix.len()).step_by(2) {
        let pair = &node.turn_matrix[i..i + 2];
        let turn_type = pair[0] & 0x0f;
        let stop_impact = (pair[0] >> 4) & 0x0f;
        if turn_type > 7 {
            return Err(format!(
                "node {:#x} has invalid turn type {}",
                node.key, turn_type
            ));
        }
        if stop_impact > 7 {
            return Err(format!(
                "node {:#x} has invalid stop impact {}",
                node.key, stop_impact
            ));
        }
    }
    Ok(())
}

/// True when the turn types/stop impact bytes are all zero.
pub fn turn_cell_is_default(cell: fmt::TurnCell) -> bool {
    cell.turn_type == fmt::turn_type::STRAIGHT
        && cell.stop_impact == 0
        && !cell.edge_to_right
        && !cell.edge_to_left
        && !cell.forbidden
}
