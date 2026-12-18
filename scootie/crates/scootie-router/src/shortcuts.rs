//! Runtime emulation of Valhalla mjolnir/shortcutbuilder.cc for hierarchy levels 1 and 0.
//!
//! The flat pack has no shortcut edges. Valhalla contracts degree-2 chains on arterial and
//! highway tiles and replaces them at search time with shortcut edges whose cost/speed includes
//! embedded OSRM turn durations. We build equivalent edges in RAM from the base graph.

use std::cmp::Ordering;

use scootie_router_format as fmt;

use crate::costing::osrm_turn_duration_raw;
use crate::graph::{compare_local_edge_order, edge_has_names, Edge, Graph, ShortcutMeta, NONE_KEY};

const K_KPH_TO_MPS: f64 = 1000.0 / 3600.0;
const K_METERS_PER_SEC_TO_KPH: f64 = 3600.0 / 1000.0;
// Valhalla's kRadEarthMeters is a float constant (6378160.187f == 6378160.0).
const K_RAD_EARTH_METERS: f64 = 6_378_160.0;
const K_RAD_PER_DEG: f64 = std::f64::consts::PI / 180.0;
const K_MAX_ASSUMED_SPEED: u32 = 140;
const K_MAX_SHORTCUTS_FROM_NODE: u32 = 7;
// NodeInfo::set_heading stores round(heading * 255 / 359) in a byte and
// NodeInfo::heading expands it back with round(byte * 359 / 255).
const K_HEADING_SHRINK: f32 = 255.0 / 359.0;
const K_HEADING_EXPAND: f32 = 359.0 / 255.0;
const K_MAX_LOCAL_EDGES: usize = 8;

#[derive(Clone, Debug)]
struct VEdge {
    flat: u32,
    from: u32,
    to: u32,
    forward: bool,
    opp: u32,
    out_heading: u16,
}

#[derive(Clone, Copy, Debug)]
struct ContractPair {
    e1_in: u32,
    e1_out: u32,
    e2_in: u32,
    e2_out: u32,
}

fn compare_vedge_order(a: &VEdge, b: &VEdge, base: &[Edge]) -> Ordering {
    let a_edge = &base[a.flat as usize];
    let b_edge = &base[b.flat as usize];
    let a_access = if a.forward {
        a_edge.access_forward
    } else {
        a_edge.access_reverse
    };
    let b_access = if b.forward {
        b_edge.access_forward
    } else {
        b_edge.access_reverse
    };
    (b_access & 1 != 0)
        .cmp(&(a_access & 1 != 0))
        .then_with(|| a_edge.road_class.cmp(&b_edge.road_class))
        .then_with(|| edge_has_names(b_edge).cmp(&edge_has_names(a_edge)))
        .then_with(|| a_edge.llindex.cmp(&b_edge.llindex))
        .then_with(|| a.flat.cmp(&b.flat))
        .then_with(|| a.forward.cmp(&b.forward))
}

struct PendingShortcut {
    from: u32,
    first_ve: u32,
    last_ve: u32,
    first_base: u32,
    last_base: u32,
    chain: Vec<u32>,
    length_m: u32,
    speed_kph: u16,
    density: u8,
    flags: u32,
    fwd_mask: u32,
}

fn edge_level(edge: &Edge) -> u8 {
    if edge.road_class <= fmt::road_class::PRIMARY {
        0
    } else if edge.road_class <= fmt::road_class::TERTIARY {
        1
    } else {
        2
    }
}

#[derive(Clone, Copy, Debug)]
struct QPoint {
    lat: f64,
    lon: f64,
}

/// Quantize a pack point through Valhalla OSMNode::latlng() and 1e-6 shape
/// encoding. OSMNode stores whole 1e-7 degree offsets from (-180,-90) as
/// doubles and reconstructs lat/lng by multiplying by 1e-7 and subtracting
/// the offset; the rounding error at exact half-1e-6 boundaries is observable.
fn qpoint_coord_e7(v_e7: i32, offset_deg: f64) -> f64 {
    let units = (v_e7 as i64 + (offset_deg * 1e7) as i64) as f64;
    let ll = units * 1e-7 - offset_deg;
    let e6 = (ll * 1e6).round();
    e6 * 1e-6
}

/// Quantize a pack point to Valhalla's 1e-6 tile shape precision.
fn qpoint(p: fmt::Point) -> QPoint {
    QPoint {
        lat: qpoint_coord_e7(p.lat_e7, 90.0),
        lon: qpoint_coord_e7(p.lon_e7, 180.0),
    }
}

/// Valhalla midgard::PointLL::Distance on quantized tile coordinates.
fn qpoint_distance_m(a: QPoint, b: QPoint) -> f64 {
    if a.lat == b.lat && a.lon == b.lon {
        return 0.0;
    }
    let phi1 = a.lat * K_RAD_PER_DEG;
    let phi2 = b.lat * K_RAD_PER_DEG;
    let dphi = phi2 - phi1;
    let lambda1 = a.lon * K_RAD_PER_DEG;
    let lambda2 = b.lon * K_RAD_PER_DEG;
    let dlambda = lambda2 - lambda1;
    let c1 = phi1.cos();
    let c2 = phi2.cos();
    let sdphi2 = (dphi / 2.0).sin();
    let sdlmb2 = (dlambda / 2.0).sin();
    let h = (sdphi2 * sdphi2 + c1 * c2 * sdlmb2 * sdlmb2).clamp(0.0, 1.0);
    K_RAD_EARTH_METERS * (2.0 * h.sqrt().asin())
}

/// Append one oriented chain edge to the shortcut shape length, matching
/// Valhalla's shape concatenation (skip the first point of later edges).
fn chain_add_edge_len(
    e: &Edge,
    geom: &[fmt::Point],
    forward: bool,
    first: bool,
    prev: &mut Option<QPoint>,
    total: &mut f64,
) {
    let n = geom.len();
    if n == 0 {
        return;
    }
    let reverse = if forward {
        e.geom_reversed
    } else {
        !e.geom_reversed
    };
    let start = if first { 0 } else { 1 };
    for k in start..n {
        let idx = if reverse { n - 1 - k } else { k };
        let q = qpoint(geom[idx]);
        if let Some(pr) = *prev {
            *total += qpoint_distance_m(pr, q);
        }
        *prev = Some(q);
    }
}

/// Valhalla midgard::PointLL::Heading.
fn qpoint_heading_deg(a: QPoint, b: QPoint) -> f64 {
    if a.lat == b.lat && a.lon == b.lon {
        return 0.0;
    }
    let lat1 = a.lat * K_RAD_PER_DEG;
    let lat2 = b.lat * K_RAD_PER_DEG;
    let dlng = (b.lon - a.lon) * K_RAD_PER_DEG;
    let y = dlng.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * dlng.cos();
    let mut bearing = y.atan2(x).to_degrees();
    if bearing < 0.0 {
        bearing += 360.0;
    }
    bearing
}

fn offset_for_heading(road_class: u8, _use_type: u8) -> f32 {
    let mut offset = 15.0_f32;
    if road_class < 2 {
        offset *= 1.6_f32;
    } else if road_class < 5 {
        offset *= 1.4_f32;
    }
    offset
}

/// Quantize a rounded heading through NodeInfo's 8-bit heading storage.
fn quantize_node_heading(raw_deg: f64) -> u16 {
    let rounded = raw_deg.round() as u32 % 360;
    let stored = ((rounded as f32) * K_HEADING_SHRINK).round() as u32;
    (((stored as f32) * K_HEADING_EXPAND).round() as u32 % 360) as u16
}

/// Valhalla graphenhancer node heading for an oriented polyline starting at the node.
fn heading_for_oriented(flat: &Edge, geom: &[fmt::Point], forward: bool) -> u16 {
    let n = geom.len();
    if n < 2 {
        return 0;
    }
    let flat_q = |k: usize| -> QPoint {
        if flat.geom_reversed {
            qpoint(geom[n - 1 - k])
        } else {
            qpoint(geom[k])
        }
    };
    let at = |k: usize| -> QPoint {
        if forward {
            flat_q(k)
        } else {
            flat_q(n - 1 - k)
        }
    };
    let dist = offset_for_heading(flat.road_class, flat.use_type) as f64;
    if n > 2 {
        let mut d = 0.0_f64;
        let mut i = 0usize;
        let mut j = 1usize;
        while d < dist && j < n {
            let a = at(i);
            let b = at(j);
            let seg_len = qpoint_distance_m(a, b);
            if d + seg_len > dist {
                let pct = (dist - d) / seg_len;
                let ll = QPoint {
                    lat: a.lat + (b.lat - a.lat) * pct,
                    lon: a.lon + (b.lon - a.lon) * pct,
                };
                return quantize_node_heading(qpoint_heading_deg(at(0), ll));
            }
            d += seg_len;
            i += 1;
            j += 1;
        }
    }
    quantize_node_heading(qpoint_heading_deg(at(0), at(n - 1)))
}

fn edge_duration_f32(length_m: u32, speed_kph: u32) -> f32 {
    (length_m as f64 / (speed_kph as f64 * K_KPH_TO_MPS)) as f32
}

fn vedge_access(v: &VEdge, base: &[Edge]) -> (u16, u16) {
    let e = &base[v.flat as usize];
    if v.forward {
        (e.access_forward, e.access_reverse)
    } else {
        (e.access_reverse, e.access_forward)
    }
}

/// Edge flags for the VEdge's recorded direction.
fn vedge_flags(v: &VEdge, base: &[Edge]) -> u32 {
    base[v.flat as usize].flags
}

fn contraction_restriction_flags(flags: u32) -> u32 {
    if flags & fmt::edge_flags::INITIAL_RESTRICTIONS_VALID != 0 {
        flags
            & (fmt::edge_flags::INITIAL_START_RESTRICTION
                | fmt::edge_flags::INITIAL_END_RESTRICTION)
    } else {
        // Packs written before initial anchors were stored only have final flags.
        flags & (fmt::edge_flags::START_RESTRICTION | fmt::edge_flags::END_RESTRICTION)
    }
}

fn conditional_restrictions_match(
    a: &[fmt::EdgeAccessRestriction],
    b: &[fmt::EdgeAccessRestriction],
) -> bool {
    let is_conditional = |r: &fmt::EdgeAccessRestriction| -> bool {
        matches!(
            r.restriction_type,
            fmt::access_type::TIMED_ALLOWED
                | fmt::access_type::TIMED_DENIED
                | fmt::access_type::DESTINATION_ALLOWED
        ) && (r.modes & fmt::access_mode::VEHICULAR) != 0
    };
    let mut ai = a.iter().filter(|r| is_conditional(r));
    let mut bi = b.iter().filter(|r| is_conditional(r));
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                if x.restriction_type != y.restriction_type
                    || x.modes != y.modes
                    || x.value != y.value
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

fn edges_match(
    ves: &[VEdge],
    base: &[Edge],
    ar_modes: &[u16],
    ar_lists: &[Vec<fmt::EdgeAccessRestriction>],
    v1_id: u32,
    v2_id: u32,
) -> bool {
    let v1 = &ves[v1_id as usize];
    let v2 = &ves[v2_id as usize];
    if v1.to == v2.to {
        return false;
    }
    let (f1, r1) = vedge_access(v1, base);
    let (f2, r2) = vedge_access(v2, base);
    if f1 != r2 || r1 != f2 {
        return false;
    }
    let e1 = &base[v1.flat as usize];
    let e2 = &base[v2.flat as usize];
    if e1.is_roundabout() || e2.is_roundabout() {
        return false;
    }
    let fl1 = vedge_flags(v1, base);
    let fl2 = vedge_flags(v2, base);
    if fl1 & fmt::edge_flags::HAS_SIGN != 0
        || fl2 & fmt::edge_flags::HAS_SIGN != 0
        || contraction_restriction_flags(fl1) != 0
        || contraction_restriction_flags(fl2) != 0
    {
        return false;
    }
    let flat1 = v1.flat as usize;
    let flat2 = v2.flat as usize;
    if (ar_modes[flat1] != 0 || ar_modes[flat2] != 0)
        && !conditional_restrictions_match(&ar_lists[flat1], &ar_lists[flat2])
    {
        return false;
    }
    let unpaved1 = e1.surface >= fmt::surface::COMPACTED;
    let unpaved2 = e2.surface >= fmt::surface::COMPACTED;
    !(e1.road_class != e2.road_class
        || e1.is_link() != e2.is_link()
        || e1.use_type != e2.use_type
        || (e1.flags & fmt::edge_flags::TOLL != 0) != (e2.flags & fmt::edge_flags::TOLL != 0)
        || e1.is_destination_only() != e2.is_destination_only()
        || (e1.flags & fmt::edge_flags::DESTINATION_ONLY_HGV != 0)
            != (e2.flags & fmt::edge_flags::DESTINATION_ONLY_HGV != 0)
        || unpaved1 != unpaved2
        || e1.surface != e2.surface
        || e1.is_roundabout() != e2.is_roundabout())
}

fn turn_forbidden(
    ves: &[VEdge],
    base: &[Edge],
    nodes: &[crate::graph::Node],
    in_ve: u32,
    out_ve: u32,
    node_idx: u32,
) -> bool {
    let iv = &ves[in_ve as usize];
    let ov = &ves[out_ve as usize];
    if !iv.forward || !ov.forward {
        return false;
    }
    let ie = &base[iv.flat as usize];
    let oe = &base[ov.flat as usize];
    if ie.to != node_idx || oe.from != node_idx {
        return false;
    }
    let cell = nodes[node_idx as usize].turn_cell(ie.to_in_idx as usize, oe.from_out_idx as usize);
    cell.forbidden
}

#[allow(clippy::too_many_arguments)]
fn can_contract_node(
    base: &[Edge],
    nodes: &[crate::graph::Node],
    ves: &[VEdge],
    ar_modes: &[u16],
    ar_lists: &[Vec<fmt::EdgeAccessRestriction>],
    node_level_mask: &[u8],
    node_local_counts: &[usize],
    node_ves: &[Vec<u32>],
    level_edges: &[u32],
    off: &[u32],
    node_idx: u32,
    level: u8,
) -> Option<ContractPair> {
    let a = off[node_idx as usize] as usize;
    let b = off[node_idx as usize + 1] as usize;
    let list = &level_edges[a..b];
    if list.len() != 2 {
        return None;
    }
    let node = &nodes[node_idx as usize];
    if node.flags
        & (fmt::node_flags::GATE
            | fmt::node_flags::FORK
            | fmt::node_flags::TOLL_BOOTH
            | fmt::node_flags::TOLL_GANTRY
            | fmt::node_flags::SUMP_BUSTER)
        != 0
    {
        return None;
    }
    if level == 1 && node_level_mask[node_idx as usize] & (1 << 0) != 0 {
        return None;
    }
    let v1 = list[0];
    let v2 = list[1];
    if !edges_match(ves, base, ar_modes, ar_lists, v1, v2) {
        return None;
    }
    let e1 = &base[ves[v1 as usize].flat as usize];
    let e2 = &base[ves[v2 as usize].flat as usize];
    if e1.is_link()
        && e2.is_link()
        && (node.flags & fmt::node_flags::TRAFFIC_SIGNAL != 0 || list.len() > 3)
    {
        return None;
    }
    let local_count = node_local_counts[node_idx as usize].min(K_MAX_LOCAL_EDGES);
    if local_count > 2 {
        let mut drivable = 0u32;
        for &vid in node_ves[node_idx as usize].iter().take(K_MAX_LOCAL_EDGES) {
            let (facc, racc) = vedge_access(&ves[vid as usize], base);
            if (facc | racc) & 1 != 0 {
                drivable += 1;
            }
        }
        if drivable > 2 {
            let heading1 = ((ves[v1 as usize].out_heading as u32 + 180) % 360) as i32;
            let heading2 = ves[v2 as usize].out_heading as i32;
            let turn_degree = ((heading2 - heading1 + 360) % 360) as u32;
            if turn_degree > 60 && turn_degree < 300 {
                return None;
            }
        }
    }
    let opp1 = ves[v1 as usize].opp;
    let opp2 = ves[v2 as usize].opp;
    let sign_or_restriction = fmt::edge_flags::HAS_SIGN
        | fmt::edge_flags::START_RESTRICTION
        | fmt::edge_flags::END_RESTRICTION;
    if vedge_flags(&ves[opp1 as usize], base) & fmt::edge_flags::HAS_SIGN != 0
        || vedge_flags(&ves[opp2 as usize], base) & fmt::edge_flags::HAS_SIGN != 0
    {
        return None;
    }
    // Valhalla's EdgesMatch rejects restriction-split edges at shortcut build time;
    // same-way splits are false intersections that still contract.
    let bidirectional_way_split =
        e1.way_id == e2.way_id && (e1.flags | e2.flags) & fmt::edge_flags::ONEWAY == 0;
    if !bidirectional_way_split
        && (vedge_flags(&ves[opp1 as usize], base) & sign_or_restriction != 0
            || vedge_flags(&ves[opp2 as usize], base) & sign_or_restriction != 0)
    {
        return None;
    }
    if turn_forbidden(ves, base, nodes, opp1, v2, node_idx)
        || turn_forbidden(ves, base, nodes, opp2, v1, node_idx)
    {
        return None;
    }
    Some(ContractPair {
        e1_in: opp1,
        e1_out: v2,
        e2_in: opp2,
        e2_out: v1,
    })
}

pub fn build_shortcuts(graph: &mut Graph) {
    if std::env::var_os("SCOOTIE_ROUTER_NO_SHORTCUTS").is_some() {
        return;
    }
    if graph.base_edge_count == 0 {
        return;
    }
    let base = std::mem::take(&mut graph.edges);
    let nodes = std::mem::take(&mut graph.nodes);
    let geometries = std::mem::take(&mut graph.geometries);
    let restrictions = std::mem::take(&mut graph.restrictions);
    let base_count = graph.base_edge_count;
    let mut new_edges: Vec<Edge> = Vec::new();
    let mut new_meta: Vec<ShortcutMeta> = Vec::new();
    let mut new_chain: Vec<u32> = Vec::new();
    let mut fwd_bits = vec![0u32; base_count];
    let mut rev_bits = vec![0u32; base_count];

    // Opposing base edge lookup matching GetOpposingEdge criteria.
    let mut reverse_edge: Vec<Option<u32>> = vec![None; base_count];
    for (ei, e) in base.iter().enumerate() {
        let end_node = &nodes[e.to as usize];
        for &cand in &end_node.outgoing {
            let c = &base[cand as usize];
            if c.from == e.to
                && c.to == e.from
                && c.way_id == e.way_id
                && c.road_class == e.road_class
                && c.length_m == e.length_m
                && ((c.is_link() && e.is_link()) || c.use_type == e.use_type)
            {
                reverse_edge[ei] = Some(cand);
                break;
            }
        }
    }

    // Build Valhalla-style directed physical edges at each node (accessible forward
    // traversal plus stub for one-way reverse traversal).
    let mut ves: Vec<VEdge> = Vec::with_capacity(base_count * 2);
    let mut ve_out = vec![u32::MAX; base_count];
    let mut node_ves: Vec<Vec<u32>> = vec![Vec::new(); nodes.len()];
    for (ei, e) in base.iter().enumerate() {
        let geom = &geometries[e.geom_idx as usize];
        let id = ves.len() as u32;
        ve_out[ei] = id;
        ves.push(VEdge {
            flat: ei as u32,
            from: e.from,
            to: e.to,
            forward: true,
            opp: u32::MAX,
            out_heading: heading_for_oriented(e, geom, true),
        });
        node_ves[e.from as usize].push(id);
    }
    for (ei, e) in base.iter().enumerate() {
        if reverse_edge[ei].is_none() {
            let geom = &geometries[e.geom_idx as usize];
            let id = ves.len() as u32;
            let fwd_id = ve_out[ei];
            ves.push(VEdge {
                flat: ei as u32,
                from: e.to,
                to: e.from,
                forward: false,
                opp: fwd_id,
                out_heading: heading_for_oriented(e, geom, false),
            });
            ves[fwd_id as usize].opp = id;
            node_ves[e.to as usize].push(id);
        }
    }
    for ei in 0..base_count {
        if let Some(re) = reverse_edge[ei] {
            let a = ve_out[ei];
            let b = ve_out[re as usize];
            if a != u32::MAX && b != u32::MAX {
                ves[a as usize].opp = b;
                ves[b as usize].opp = a;
            }
        }
    }
    if ves.iter().any(|v| v.opp == u32::MAX) {
        // A malformed segment; disable emulation to preserve base behaviour.
        return;
    }
    for list in &mut node_ves {
        list.sort_by(|&a, &b| compare_vedge_order(&ves[a as usize], &ves[b as usize], &base));
    }
    let node_local_counts: Vec<usize> = node_ves.iter().map(|l| l.len()).collect();

    let mut node_level_mask = vec![0u8; nodes.len()];
    for e in &base {
        let l = edge_level(e);
        node_level_mask[e.from as usize] |= 1 << l;
        node_level_mask[e.to as usize] |= 1 << l;
    }

    for &level in &[1u8, 0u8] {
        // CSR node -> level VEdges
        let mut off = vec![0u32; nodes.len() + 1];
        for list in &node_ves {
            for &vid in list {
                if edge_level(&base[ves[vid as usize].flat as usize]) == level {
                    off[ves[vid as usize].from as usize + 1] += 1;
                }
            }
        }
        for i in 0..nodes.len() {
            off[i + 1] += off[i];
        }
        let mut level_edges = vec![0u32; off[nodes.len()] as usize];
        let mut fill = off[..nodes.len()].to_vec();
        for list in &node_ves {
            for &vid in list {
                let v = &ves[vid as usize];
                if edge_level(&base[v.flat as usize]) == level {
                    let n = v.from as usize;
                    level_edges[fill[n] as usize] = vid;
                    fill[n] += 1;
                }
            }
        }

        let mut contract_map = vec![u32::MAX; nodes.len()];
        let mut pairs: Vec<ContractPair> = Vec::new();
        for node_idx in 0..nodes.len() as u32 {
            if let Some(p) = can_contract_node(
                &base,
                &nodes,
                &ves,
                &graph.edge_access_restriction_modes,
                &graph.edge_access_restrictions,
                &node_level_mask,
                &node_local_counts,
                &node_ves,
                &level_edges,
                &off,
                node_idx,
                level,
            ) {
                contract_map[node_idx as usize] = pairs.len() as u32;
                pairs.push(p);
            }
        }

        let mut first_ve_mask = vec![0u8; ves.len()];
        let mut pending: Vec<PendingShortcut> = Vec::new();

        for start_node in 0..nodes.len() as u32 {
            if contract_map[start_node as usize] != u32::MAX {
                continue;
            }
            let a = off[start_node as usize] as usize;
            let b = off[start_node as usize + 1] as usize;
            let mut shortcut_count = 0u32;
            for &e0 in &level_edges[a..b] {
                let end_node = ves[e0 as usize].to;
                let pi = contract_map[end_node as usize];
                if pi == u32::MAX {
                    continue;
                }
                let p = pairs[pi as usize];
                let next = if p.e1_in == e0 {
                    p.e1_out
                } else if p.e2_in == e0 {
                    p.e2_out
                } else {
                    continue;
                };
                shortcut_count += 1;
                let mask_bit = if shortcut_count <= K_MAX_SHORTCUTS_FROM_NODE {
                    1u8 << (shortcut_count - 1)
                } else {
                    0
                };
                first_ve_mask[e0 as usize] = mask_bit;
                // Legacy packs lack an inaccessible opposing directed edge; its synthetic
                // stub is skipped so it cannot create a non-traversable shortcut. Full
                // packs carry both directions as real edges and emit both shortcuts.
                if !ves[e0 as usize].forward {
                    continue;
                }
                let first_flat = ves[e0 as usize].flat;
                let first_edge = &base[first_flat as usize];
                let first_flags = vedge_flags(&ves[e0 as usize], &base);
                let mut chain_flat: Vec<u32> = vec![first_flat];
                let mut prev_pt: Option<QPoint> = None;
                let mut total_len = 0.0_f64;
                chain_add_edge_len(
                    first_edge,
                    &geometries[first_edge.geom_idx as usize],
                    ves[e0 as usize].forward,
                    true,
                    &mut prev_pt,
                    &mut total_len,
                );
                let mut avg_density =
                    first_edge.length_m.wrapping_mul(first_edge.density as u32) as f32;
                let mut total_duration =
                    edge_duration_f32(first_edge.length_m, first_edge.speed_kph as u32);
                let mut has_bridge = first_flags & fmt::edge_flags::BRIDGE != 0;
                let mut has_tunnel = first_flags & fmt::edge_flags::TUNNEL != 0;

                let mut prev_v = e0;
                let mut cur_v = next;
                let mut cur_node = end_node;
                let mut last_ve = e0;
                let mut steps = 0usize;
                let mut ok = true;
                loop {
                    steps += 1;
                    if steps > 4096 {
                        ok = false;
                        break;
                    }
                    let vv = &ves[cur_v as usize];
                    if !vv.forward || vv.from != cur_node {
                        ok = false;
                        break;
                    }
                    let opp_prev = ves[prev_v as usize].opp;
                    let in_heading = (ves[opp_prev as usize].out_heading as u32 + 180) % 360;
                    let out_heading = vv.out_heading as u32;
                    let turn_degree = (out_heading + 360 - in_heading) % 360;
                    let node_roads = node_local_counts[cur_node as usize].min(8);
                    let node = &nodes[cur_node as usize];
                    let turn = osrm_turn_duration_raw(
                        turn_degree,
                        node.flags & fmt::node_flags::DRIVE_ON_RIGHT != 0,
                        node.flags & fmt::node_flags::TRAFFIC_SIGNAL != 0,
                        node_roads,
                    ) as f32;
                    total_duration += turn;
                    let f = vv.flat;
                    let fe = &base[f as usize];
                    let edge_dur = fe.length_m as f64 / (fe.speed_kph as f64 * K_KPH_TO_MPS);
                    total_duration = (total_duration as f64 + edge_dur) as f32;
                    avg_density += fe.length_m.wrapping_mul(fe.density as u32) as f32;
                    chain_add_edge_len(
                        fe,
                        &geometries[fe.geom_idx as usize],
                        vv.forward,
                        false,
                        &mut prev_pt,
                        &mut total_len,
                    );
                    chain_flat.push(f);
                    has_bridge |= fe.flags & fmt::edge_flags::BRIDGE != 0;
                    has_tunnel |= fe.flags & fmt::edge_flags::TUNNEL != 0;
                    last_ve = cur_v;
                    let new_end = vv.to;
                    let pi2 = contract_map[new_end as usize];
                    if pi2 != u32::MAX {
                        let p2 = pairs[pi2 as usize];
                        let nx = if p2.e1_in == cur_v {
                            Some(p2.e1_out)
                        } else if p2.e2_in == cur_v {
                            Some(p2.e2_out)
                        } else {
                            None
                        };
                        if let Some(nx) = nx {
                            prev_v = cur_v;
                            cur_v = nx;
                            cur_node = new_end;
                            continue;
                        }
                    }
                    break;
                }
                if !ok {
                    continue;
                }
                let last_edge = &base[ves[last_ve as usize].flat as usize];
                let length_m = if total_len > 0.0 { total_len as u32 } else { 1 };
                let speed_kph = if total_duration > 0.0 {
                    let ratio = length_m as f32 / total_duration;
                    (((ratio as f64) * K_METERS_PER_SEC_TO_KPH).round() as u32)
                        .min(K_MAX_ASSUMED_SPEED)
                } else {
                    0
                };
                let density = ((avg_density / (length_m as f32)) as u32).min(15) as u8;
                // ShortcutBuilder copies the first DirectedEdge; ConnectEdges does not
                // merge not_thru from later edges in the contracted chain.
                let mut flags = first_flags;
                flags &= !fmt::edge_flags::INTERNAL;
                flags &= !(fmt::edge_flags::BRIDGE | fmt::edge_flags::TUNNEL);
                if has_bridge {
                    flags |= fmt::edge_flags::BRIDGE;
                }
                if has_tunnel {
                    flags |= fmt::edge_flags::TUNNEL;
                }
                // valhalla_assign_speeds runs after ShortcutBuilder and overwrites shortcut
                // speeds from the end-node density/config table. Since adjacent matched
                // edges share class/use/surface/link/roundabout and the last edge already
                // has that final assigned speed, this equals the last edge's pack speed.
                pending.push(PendingShortcut {
                    from: start_node,
                    first_ve: e0,
                    last_ve,
                    first_base: first_flat,
                    last_base: ves[last_ve as usize].flat,
                    chain: chain_flat,
                    length_m,
                    speed_kph: if last_edge.speed_kph != 0 {
                        last_edge.speed_kph
                    } else {
                        speed_kph as u16
                    },
                    density,
                    flags,
                    fwd_mask: mask_bit as u32,
                });
            }
        }

        for ps in pending {
            let rev_ve = ves[ps.last_ve as usize].opp;
            let rev_mask = first_ve_mask[rev_ve as usize] as u32;
            let first_edge = &base[ps.first_base as usize];
            let last_edge = &base[ps.last_base as usize];
            let first_v = &ves[ps.first_ve as usize];
            let last_v = &ves[ps.last_ve as usize];
            let (facc, racc) = vedge_access(first_v, &base);
            let chain_start = new_chain.len() as u32;
            let chain_len = ps.chain.len() as u32;
            new_chain.extend_from_slice(&ps.chain);
            new_meta.push(ShortcutMeta {
                first_base: ps.first_base,
                last_base: ps.last_base,
                chain_start,
                chain_len,
                fwd_mask: ps.fwd_mask,
                rev_mask,
            });
            let start_heading = if first_v.forward {
                first_edge.start_heading
            } else {
                (first_edge.end_heading + 180.0) % 360.0
            };
            let end_heading = if last_v.forward {
                last_edge.end_heading
            } else {
                (last_edge.start_heading + 180.0) % 360.0
            };
            new_edges.push(Edge {
                key: 0,
                from: ps.from,
                to: last_v.to,
                way_id: 0,
                llindex: first_edge.llindex,
                name_key: NONE_KEY,
                ref_key: NONE_KEY,
                names: Vec::new(),
                lane_count: 0,
                name_consistency: 0,
                geom_key: 0,
                speed_kph: ps.speed_kph,
                speed_limit_kph: first_edge.speed_limit_kph,
                length_m: ps.length_m,
                grade_index: fmt::FLAT_GRADE_INDEX,
                road_class: first_edge.road_class,
                use_type: first_edge.use_type,
                surface: first_edge.surface,
                density: ps.density,
                flags: ps.flags,
                access_forward: facc,
                access_reverse: racc,
                geom_reversed: if first_v.forward {
                    first_edge.geom_reversed
                } else {
                    !first_edge.geom_reversed
                },
                geom_idx: first_edge.geom_idx,
                start_heading,
                end_heading,
                from_out_idx: u32::MAX,
                to_in_idx: u32::MAX,
            });
            if ps.fwd_mask != 0 {
                fwd_bits[ps.first_base as usize] = ps.fwd_mask;
            }
            if rev_mask != 0 {
                rev_bits[ps.last_base as usize] = rev_mask;
            }
        }
    }

    graph.edges = base;
    graph.nodes = nodes;
    graph.geometries = geometries;
    graph.restrictions = restrictions;
    let shortcut_count = new_edges.len();
    let base_edge_count = graph.base_edge_count;
    graph.edges.extend(new_edges);
    let new_edges = &graph.edges[base_edge_count..];
    graph.shortcuts = new_meta;
    graph.shortcut_chain = new_chain;
    graph.fwd_supersede_bit = fwd_bits;
    graph.rev_supersede_bit = rev_bits;

    // CSR node -> shortcut edges
    if shortcut_count > 0 {
        let node_count = graph.nodes.len();
        let mut out_counts = vec![0u32; node_count];
        let mut in_counts = vec![0u32; node_count];
        for e in new_edges {
            out_counts[e.from as usize] += 1;
            in_counts[e.to as usize] += 1;
        }
        let mut out_off = vec![0u32; node_count + 1];
        let mut in_off = vec![0u32; node_count + 1];
        for i in 0..node_count {
            out_off[i + 1] = out_off[i] + out_counts[i];
            in_off[i + 1] = in_off[i] + in_counts[i];
        }
        let mut out_edges = vec![0u32; shortcut_count];
        let mut in_edges = vec![0u32; shortcut_count];
        let mut out_fill = out_off[..node_count].to_vec();
        let mut in_fill = in_off[..node_count].to_vec();
        for (i, e) in new_edges.iter().enumerate() {
            let idx = base_edge_count + i;
            let f = e.from as usize;
            out_edges[out_fill[f] as usize] = idx as u32;
            out_fill[f] += 1;
            let t = e.to as usize;
            in_edges[in_fill[t] as usize] = idx as u32;
            in_fill[t] += 1;
        }
        for node_idx in 0..node_count {
            let out_start = out_off[node_idx] as usize;
            let out_end = out_off[node_idx + 1] as usize;
            out_edges[out_start..out_end]
                .sort_by(|&a, &b| compare_local_edge_order(&graph.edges, a, b, false));
            let in_start = in_off[node_idx] as usize;
            let in_end = in_off[node_idx + 1] as usize;
            in_edges[in_start..in_end]
                .sort_by(|&a, &b| compare_local_edge_order(&graph.edges, a, b, true));
        }
        graph.shortcut_out_off = out_off;
        graph.shortcut_out_edges = out_edges;
        graph.shortcut_in_off = in_off;
        graph.shortcut_in_edges = in_edges;
    }
}
