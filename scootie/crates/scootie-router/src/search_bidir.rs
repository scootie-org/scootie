//! Bidirectional A* search modelling Valhalla's BidirectionalAStar:
//! independent forward/reverse hierarchy transition budgets, frontier
//! selection by sort cost with hierarchy-limit forcing, edge-overlap
//! connection detection, and a 420 s post-connection cost threshold.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{LazyLock, Mutex};

use scootie_router_format as fmt;

use crate::costing::CostModel;
use crate::graph::{Edge, Graph, SnapCandidate};
use crate::search::{next_hist_context, PathStep, RouteSolution};

// Valhalla defaults from hierarchy_limits.h for bidirectional A*.
const K_MAX_UP_TRANSITIONS: [u64; 3] = [0, 400, 100];
const K_SCALE: [u64; 3] = [1, 1, 1];
const K_EXPAND_WITHIN_M: [f64; 3] = [1.0e8, 20_000.0, 5_000.0];
const K_THRESHOLD_DELTA: f64 = 420.0;

fn edge_level(edge: &Edge) -> usize {
    if edge.road_class <= fmt::road_class::PRIMARY {
        0
    } else if edge.road_class <= fmt::road_class::TERTIARY {
        1
    } else {
        2
    }
}

fn stop_expanding(level: usize, up: &[u64; 3], dist: f64, relax: bool) -> bool {
    // RelaxHierarchyLimits for bidirectional search: 8x transitions, 2x distance.
    let (max_scale, dist_scale) = if relax { (8, 2.0) } else { (1, 1.0) };
    up[level] > K_MAX_UP_TRANSITIONS[level] * K_SCALE[level] * max_scale
        && dist > K_EXPAND_WITHIN_M[level] * dist_scale
}

fn bucket_of(cost: f64) -> i64 {
    cost.floor() as i64
}

const STATUS_UNREACHED: u8 = 0;
const STATUS_TEMPORARY: u8 = 1;
const STATUS_PERMANENT: u8 = 2;
const STATUS_SKIPPED: u8 = 3;

fn turn_cell_between(graph: &Graph, incoming: u32, outgoing: u32, node_idx: u32) -> fmt::TurnCell {
    let in_base = graph.edge_last_base(incoming) as usize;
    let out_base = graph.edge_first_base(outgoing) as usize;
    let ie = &graph.edges[in_base];
    let oe = &graph.edges[out_base];
    if ie.to != node_idx || oe.from != node_idx {
        return fmt::TurnCell::default();
    }
    graph.nodes[node_idx as usize].turn_cell(ie.to_in_idx as usize, oe.from_out_idx as usize)
}

fn is_forward_uturn(graph: &Graph, incoming: u32, candidate: u32, node_idx: u32) -> bool {
    let in_base = graph.edge_last_base(incoming) as usize;
    let out_base = graph.edge_first_base(candidate) as usize;
    let a = &graph.edges[in_base];
    let b = &graph.edges[out_base];
    b.from == node_idx && b.to == a.from && b.way_id == a.way_id && b.geom_key == a.geom_key
}

fn is_reverse_uturn(graph: &Graph, cur: u32, candidate: u32, node_idx: u32) -> bool {
    let cur_first = graph.edge_first_base(cur) as usize;
    let cand_last = graph.edge_last_base(candidate) as usize;
    let c = &graph.edges[cur_first];
    let p = &graph.edges[cand_last];
    if p.to != node_idx || c.from != node_idx {
        return false;
    }
    if graph.is_shortcut_edge(cur) || graph.is_shortcut_edge(candidate) {
        let c_sc = graph.is_shortcut_edge(cur);
        let p_sc = graph.is_shortcut_edge(candidate);
        if c_sc && p_sc {
            let cc = graph.shortcut_chain_slice(cur);
            let pc = graph.shortcut_chain_slice(candidate);
            if cc.len() != pc.len() {
                return false;
            }
            for i in 0..cc.len() {
                let a = &graph.edges[cc[i] as usize];
                let b = &graph.edges[pc[pc.len() - 1 - i] as usize];
                if a.from != b.to
                    || a.to != b.from
                    || a.way_id != b.way_id
                    || a.geom_key != b.geom_key
                {
                    return false;
                }
            }
            return true;
        }
        return false;
    }
    p.from == c.to && p.to == c.from && p.way_id == c.way_id && p.geom_key == c.geom_key
}

// Valhalla midgard::DistanceApproximator: pythagorean approximation using
// kMetersPerDegreeLat and cosf of the test point latitude. Asymmetric when the
// two points differ in latitude; the asymmetry is what Valhalla's cost_diff_
// compensates for between the forward and reverse searches.
const K_METERS_PER_DEG_LAT: f64 = 110567.0;

fn approx_distance_m(center_lat: f64, center_lon: f64, lat: f64, lon: f64) -> f64 {
    let lng_scale = ((center_lat.to_radians()) as f32).cos() as f64;
    let dy = (lat - center_lat) * K_METERS_PER_DEG_LAT;
    let dx = (lon - center_lon) * lng_scale * K_METERS_PER_DEG_LAT;
    (dy * dy + dx * dx).sqrt()
}

fn node_distance_to_points(graph: &Graph, node_idx: u32, points: &[(f64, f64)]) -> f64 {
    if points.is_empty() {
        return 0.0;
    }
    let node = &graph.nodes[node_idx as usize];
    let lat = node.lat();
    let lon = node.lon();
    points
        .iter()
        .map(|&(tlat, tlon)| approx_distance_m(tlat, tlon, lat, lon))
        .fold(f64::INFINITY, f64::min)
}

fn heuristic_m(graph: &Graph, node_idx: u32, target_points: &[(f64, f64)]) -> f64 {
    node_distance_to_points(graph, node_idx, target_points)
}

// Level presence mask for a node, mirroring Valhalla's node existing on every
// level touched by any incident edge (including one-way edges whose opposing
// directed edge exists in Valhalla but not in the flat pack).
fn node_level_mask(graph: &Graph, node_idx: u32) -> u8 {
    let node = &graph.nodes[node_idx as usize];
    let mut mask = 0u8;
    for &e in node.incoming.iter().chain(node.outgoing.iter()) {
        mask |= 1 << edge_level(&graph.edges[e as usize]);
    }
    mask
}

#[derive(Clone, Copy, Debug)]
struct FLabel {
    edge: u32,
    parent: Option<u32>,
    from_frac: f64,
    to_frac: f64,
    g: f64,
    time: f64,
    dist: f64,
    hist_id: u32,
    limit_dist: f64,
}

#[derive(Clone, Copy, Debug)]
struct RLabel {
    edge: u32,
    next: Option<u32>,
    to_frac: f64,
    g: f64,
    time: f64,
    dist: f64,
    limit_dist: f64,
}

#[derive(Clone, Copy, Debug)]
struct FOpen {
    bucket: i64,
    sortcost: f64,
    seq: u64,
    label: u32,
}
impl PartialEq for FOpen {
    fn eq(&self, other: &Self) -> bool {
        self.bucket == other.bucket
            && self.sortcost.to_bits() == other.sortcost.to_bits()
            && self.seq == other.seq
            && self.label == other.label
    }
}
impl Eq for FOpen {}
impl PartialOrd for FOpen {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for FOpen {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .bucket
            .cmp(&self.bucket)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

#[derive(Clone, Copy, Debug)]
struct ROpen {
    bucket: i64,
    sortcost: f64,
    seq: u64,
    label: u32,
}
impl PartialEq for ROpen {
    fn eq(&self, other: &Self) -> bool {
        self.bucket == other.bucket
            && self.sortcost.to_bits() == other.sortcost.to_bits()
            && self.seq == other.seq
            && self.label == other.label
    }
}
impl Eq for ROpen {}
impl PartialOrd for ROpen {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ROpen {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .bucket
            .cmp(&self.bucket)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

#[derive(Clone, Debug)]
enum BestConn {
    Direct {
        edge: u32,
        from_frac: f64,
        to_frac: f64,
        g: f64,
    },
    Edge {
        fwd_label: u32,
        rev_label: u32,
        g: f64,
    },
}

struct Scratch {
    fwd_best: Vec<f64>,
    fwd_stamps: Vec<u32>,
    rev_best: Vec<f64>,
    rev_stamps: Vec<u32>,
    fwd_edge_g: Vec<f64>,
    fwd_edge_stamp: Vec<u32>,
    fwd_edge_label: Vec<u32>,
    rev_edge_label: Vec<u32>,
    fwd_state: Vec<u8>,
    fwd_state_stamp: Vec<u32>,
    rev_state: Vec<u8>,
    rev_state_stamp: Vec<u32>,
    generation: u32,
    hist_best: HashMap<(u32, u32), f64>,
    f_labels: Vec<FLabel>,
    r_labels: Vec<RLabel>,
    f_heap: BinaryHeap<FOpen>,
    r_heap: BinaryHeap<ROpen>,
    seq_f: u64,
    seq_r: u64,
    up_fwd: [u64; 3],
    up_rev: [u64; 3],
    relax: bool,
}

impl Scratch {
    fn new() -> Self {
        Self {
            fwd_best: Vec::new(),
            fwd_stamps: Vec::new(),
            rev_best: Vec::new(),
            rev_stamps: Vec::new(),
            fwd_edge_g: Vec::new(),
            fwd_edge_stamp: Vec::new(),
            fwd_edge_label: Vec::new(),
            rev_edge_label: Vec::new(),
            fwd_state: Vec::new(),
            fwd_state_stamp: Vec::new(),
            rev_state: Vec::new(),
            rev_state_stamp: Vec::new(),
            generation: 0,
            hist_best: HashMap::new(),
            f_labels: Vec::new(),
            r_labels: Vec::new(),
            f_heap: BinaryHeap::new(),
            r_heap: BinaryHeap::new(),
            seq_f: 0,
            seq_r: 0,
            up_fwd: [0; 3],
            up_rev: [0; 3],
            relax: false,
        }
    }

    fn prepare(&mut self, edge_count: usize) {
        if self.fwd_best.len() < edge_count {
            self.fwd_best.resize(edge_count, f64::INFINITY);
            self.fwd_stamps.resize(edge_count, 0);
            self.rev_best.resize(edge_count, f64::INFINITY);
            self.rev_stamps.resize(edge_count, 0);
            self.fwd_edge_g.resize(edge_count, f64::INFINITY);
            self.fwd_edge_stamp.resize(edge_count, 0);
            self.fwd_edge_label.resize(edge_count, u32::MAX);
            self.rev_edge_label.resize(edge_count, u32::MAX);
            self.fwd_state.resize(edge_count, 0);
            self.fwd_state_stamp.resize(edge_count, 0);
            self.rev_state.resize(edge_count, 0);
            self.rev_state_stamp.resize(edge_count, 0);
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.fwd_stamps.fill(0);
            self.rev_stamps.fill(0);
            self.fwd_edge_stamp.fill(0);
            self.fwd_state_stamp.fill(0);
            self.rev_state_stamp.fill(0);
            self.generation = 1;
        }
        self.hist_best.clear();
        self.f_labels.clear();
        self.r_labels.clear();
        self.f_heap.clear();
        self.r_heap.clear();
        self.seq_f = 0;
        self.seq_r = 0;
        self.up_fwd = [0; 3];
        self.up_rev = [0; 3];
    }

    fn fwd_state(&self, edge: u32) -> u8 {
        let i = edge as usize;
        if self.fwd_state_stamp[i] == self.generation {
            self.fwd_state[i]
        } else {
            STATUS_UNREACHED
        }
    }
    fn rev_state(&self, edge: u32) -> u8 {
        let i = edge as usize;
        if self.rev_state_stamp[i] == self.generation {
            self.rev_state[i]
        } else {
            STATUS_UNREACHED
        }
    }
    fn set_fwd_state(&mut self, edge: u32, state: u8) {
        let i = edge as usize;
        self.fwd_state_stamp[i] = self.generation;
        self.fwd_state[i] = state;
    }
    fn set_rev_state(&mut self, edge: u32, state: u8) {
        let i = edge as usize;
        self.rev_state_stamp[i] = self.generation;
        self.rev_state[i] = state;
    }
    fn mark_fwd_temp(&mut self, edge: u32) {
        let st = self.fwd_state(edge);
        if st != STATUS_PERMANENT {
            self.set_fwd_state(edge, STATUS_TEMPORARY);
        }
    }
    fn mark_rev_temp(&mut self, edge: u32) {
        let st = self.rev_state(edge);
        if st != STATUS_PERMANENT {
            self.set_rev_state(edge, STATUS_TEMPORARY);
        }
    }
    fn mark_fwd_skipped(&mut self, edge: u32) {
        let st = self.fwd_state(edge);
        if st == STATUS_UNREACHED || st == STATUS_SKIPPED {
            self.set_fwd_state(edge, STATUS_SKIPPED);
        }
    }
    fn mark_rev_skipped(&mut self, edge: u32) {
        let st = self.rev_state(edge);
        if st == STATUS_UNREACHED || st == STATUS_SKIPPED {
            self.set_rev_state(edge, STATUS_SKIPPED);
        }
    }

    fn fwd_get(&self, edge: u32, hist_id: u32) -> f64 {
        if hist_id == 0 {
            let idx = edge as usize;
            if self.fwd_stamps[idx] == self.generation {
                self.fwd_best[idx]
            } else {
                f64::INFINITY
            }
        } else {
            self.hist_best
                .get(&(edge, hist_id))
                .copied()
                .unwrap_or(f64::INFINITY)
        }
    }

    fn fwd_update(&mut self, edge: u32, hist_id: u32, g: f64) -> bool {
        if hist_id == 0 {
            let idx = edge as usize;
            if self.fwd_stamps[idx] != self.generation {
                self.fwd_stamps[idx] = self.generation;
                self.fwd_best[idx] = g;
                true
            } else if g + 1e-9 < self.fwd_best[idx] {
                self.fwd_best[idx] = g;
                true
            } else {
                false
            }
        } else {
            let key = (edge, hist_id);
            let old = self.hist_best.get(&key).copied().unwrap_or(f64::INFINITY);
            if g + 1e-9 < old {
                self.hist_best.insert(key, g);
                true
            } else {
                false
            }
        }
    }

    fn rev_get(&self, edge: u32) -> f64 {
        let idx = edge as usize;
        if self.rev_stamps[idx] == self.generation {
            self.rev_best[idx]
        } else {
            f64::INFINITY
        }
    }

    fn rev_update(&mut self, edge: u32, g: f64) -> bool {
        let idx = edge as usize;
        if self.rev_stamps[idx] != self.generation {
            self.rev_stamps[idx] = self.generation;
            self.rev_best[idx] = g;
            true
        } else if g + 1e-9 < self.rev_best[idx] {
            self.rev_best[idx] = g;
            true
        } else {
            false
        }
    }

    fn fwd_edge_record(&mut self, edge: u32, g: f64, label: u32) {
        let idx = edge as usize;
        if self.fwd_edge_stamp[idx] != self.generation {
            self.fwd_edge_stamp[idx] = self.generation;
            self.fwd_edge_g[idx] = g;
            self.fwd_edge_label[idx] = label;
        } else if g + 1e-9 < self.fwd_edge_g[idx] {
            self.fwd_edge_g[idx] = g;
            self.fwd_edge_label[idx] = label;
        }
    }

    fn fwd_edge_best(&self, edge: u32) -> Option<(f64, u32)> {
        let idx = edge as usize;
        if self.fwd_edge_stamp[idx] == self.generation {
            Some((self.fwd_edge_g[idx], self.fwd_edge_label[idx]))
        } else {
            None
        }
    }

    fn rev_edge_label_idx(&self, edge: u32) -> Option<u32> {
        let idx = edge as usize;
        if self.rev_stamps[idx] == self.generation {
            let l = self.rev_edge_label[idx];
            if l != u32::MAX {
                Some(l)
            } else {
                None
            }
        } else {
            None
        }
    }
}

static SCRATCH_POOL: LazyLock<Mutex<Vec<Scratch>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn take_scratch() -> Scratch {
    if let Ok(mut guard) = SCRATCH_POOL.lock() {
        if let Some(s) = guard.pop() {
            return s;
        }
    }
    Scratch::new()
}

fn return_scratch(s: Scratch) {
    if let Ok(mut guard) = SCRATCH_POOL.lock() {
        if guard.len() < 8 {
            guard.push(s);
        }
    }
}

fn reverse_restrictions_forbid(
    graph: &Graph,
    pred_edge: u32,
    label_idx: u32,
    r_labels: &[RLabel],
    max_pat: usize,
) -> bool {
    if graph.restrictions.is_empty() || max_pat == 0 {
        return false;
    }
    if !graph.restrictions.iter().any(|r| r.pattern[0] == pred_edge) {
        return false;
    }
    // Gather [pred_edge, current, next, ...] up to max_pat + 1 edges.
    let mut seq = [0u32; 12];
    let mut len = 0usize;
    seq[len] = pred_edge;
    len += 1;
    let mut cur = Some(label_idx);
    let need = (max_pat + 1).min(seq.len());
    while let Some(ci) = cur {
        if len >= need {
            break;
        }
        let l = &r_labels[ci as usize];
        seq[len] = l.edge;
        len += 1;
        cur = l.next;
    }
    let mut any_only = false;
    let mut allowed_by_only = false;
    for r in &graph.restrictions {
        let plen = r.pattern.len();
        if plen + 1 > len || r.pattern[0] != pred_edge {
            continue;
        }
        if r.pattern.as_slice() != &seq[..plen] {
            continue;
        }
        let next_edge = seq[plen];
        match r.kind {
            fmt::via_restriction_kind::NO => {
                if r.to.contains(&next_edge) {
                    return true;
                }
            }
            fmt::via_restriction_kind::ONLY => {
                any_only = true;
                if r.to.contains(&next_edge) {
                    allowed_by_only = true;
                }
            }
            _ => {}
        }
    }
    any_only && !allowed_by_only
}

#[allow(clippy::too_many_arguments)]
fn expand_fwd_successor(
    graph: &Graph,
    costing: &CostModel,
    scratch: &mut Scratch,
    parent_idx: u32,
    parent: FLabel,
    node_idx: u32,
    to_edge_idx: u32,
    cell: fmt::TurnCell,
    ignore_forbidden: bool,
    allow_destination_only: bool,
    origin_points: &[(f64, f64)],
    target_points: &[(f64, f64)],
    heur_speed_mps: f64,
    heur_scale: f64,
) -> bool {
    if scratch.fwd_state(to_edge_idx) == STATUS_PERMANENT {
        return true;
    }
    if !costing.edge_allowed(graph, to_edge_idx) {
        return false;
    }
    let to_edge = &graph.edges[to_edge_idx as usize];
    if !allow_destination_only
        && to_edge.is_destination_only()
        && !parent_edge_is_destonly(graph, parent.edge)
    {
        return false;
    }
    if cell.forbidden && !ignore_forbidden {
        return false;
    }
    if !graph.restriction_matches.is_empty()
        && crate::search::restrictions_forbid_graph(graph, parent.hist_id, to_edge_idx)
    {
        return false;
    }
    let trans = costing.transition_cost(graph, parent.edge, to_edge_idx, node_idx, cell);
    let ec = costing.edge_cost(graph, to_edge_idx);
    let new_g = parent.g + trans.cost + ec.cost;
    let new_time = parent.time + trans.time + ec.time;
    let new_dist = parent.dist + ec.distance_m;
    let new_hist = next_hist_context(graph, parent.hist_id, to_edge_idx);
    if scratch.fwd_update(to_edge_idx, new_hist, new_g) {
        let limit_dist = node_distance_to_points(graph, to_edge.to, origin_points);
        let label_idx = scratch.f_labels.len() as u32;
        scratch.f_labels.push(FLabel {
            edge: to_edge_idx,
            parent: Some(parent_idx),
            from_frac: 0.0,
            to_frac: 1.0,
            g: new_g,
            time: new_time,
            dist: new_dist,
            hist_id: new_hist,
            limit_dist,
        });
        scratch.mark_fwd_temp(to_edge_idx);
        scratch.fwd_edge_record(to_edge_idx, new_g, label_idx);
        let h = heuristic_m(graph, to_edge.to, target_points) * heur_scale / heur_speed_mps;
        let sortcost = new_g + h;
        scratch.f_heap.push(FOpen {
            bucket: bucket_of(sortcost),
            sortcost,
            seq: scratch.seq_f,
            label: label_idx,
        });
        scratch.seq_f += 1;
    }
    true
}

fn parent_edge_is_destonly(graph: &Graph, edge_idx: u32) -> bool {
    graph.edges[edge_idx as usize].is_destination_only()
}

#[allow(clippy::too_many_arguments)]
fn expand_rev_successor(
    graph: &Graph,
    costing: &CostModel,
    scratch: &mut Scratch,
    cur_idx: u32,
    cur: RLabel,
    node_idx: u32,
    pred_edge_idx: u32,
    cell: fmt::TurnCell,
    ignore_forbidden: bool,
    allow_destination_only: bool,
    origin_points: &[(f64, f64)],
    target_points: &[(f64, f64)],
    heur_speed_mps: f64,
    heur_scale: f64,
    max_pat: usize,
) -> bool {
    if scratch.rev_state(pred_edge_idx) == STATUS_PERMANENT {
        return true;
    }
    if !costing.edge_allowed(graph, pred_edge_idx) {
        return false;
    }
    let cur_edge = &graph.edges[cur.edge as usize];
    let pred_edge = &graph.edges[pred_edge_idx as usize];
    if !allow_destination_only && pred_edge.is_destination_only() && !cur_edge.is_destination_only()
    {
        return false;
    }
    if cell.forbidden && !ignore_forbidden {
        return false;
    }
    if reverse_restrictions_forbid(graph, pred_edge_idx, cur_idx, &scratch.r_labels, max_pat) {
        return false;
    }
    let trans = costing.transition_cost(graph, pred_edge_idx, cur.edge, node_idx, cell);
    let ec = costing.edge_cost(graph, pred_edge_idx);
    let new_g = ec.cost + trans.cost + cur.g;
    let new_time = ec.time + trans.time + cur.time;
    let new_dist = ec.distance_m + cur.dist;
    if scratch.rev_update(pred_edge_idx, new_g) {
        let limit_dist = node_distance_to_points(graph, pred_edge.from, target_points);
        let label_idx = scratch.r_labels.len() as u32;
        scratch.r_labels.push(RLabel {
            edge: pred_edge_idx,
            next: Some(cur_idx),
            to_frac: 1.0,
            g: new_g,
            time: new_time,
            dist: new_dist,
            limit_dist,
        });
        scratch.mark_rev_temp(pred_edge_idx);
        scratch.rev_edge_label[pred_edge_idx as usize] = label_idx;
        let h = heuristic_m(graph, pred_edge.from, origin_points) * heur_scale / heur_speed_mps;
        let sortcost = new_g + h;
        scratch.r_heap.push(ROpen {
            bucket: bucket_of(sortcost),
            sortcost,
            seq: scratch.seq_r,
            label: label_idx,
        });
        scratch.seq_r += 1;
    }
    true
}

fn validate_path_restrictions(graph: &Graph, steps: &[PathStep]) -> bool {
    if graph.restrictions.is_empty() || steps.is_empty() {
        return true;
    }
    let mut hist = next_hist_context(graph, 0, steps[0].edge_idx);
    for st in steps.iter().skip(1) {
        if crate::search::restrictions_forbid_graph(graph, hist, st.edge_idx) {
            return false;
        }
        hist = next_hist_context(graph, hist, st.edge_idx);
    }
    true
}

#[derive(Clone, Copy)]
struct BaseSeg {
    edge: u32,
    from_frac: f64,
    to_frac: f64,
}

fn expand_label_seg(
    graph: &Graph,
    out: &mut Vec<BaseSeg>,
    edge: u32,
    from_frac: f64,
    to_frac: f64,
) {
    if graph.is_shortcut_edge(edge) {
        for &base_edge in graph.shortcut_chain_slice(edge) {
            out.push(BaseSeg {
                edge: base_edge,
                from_frac: 0.0,
                to_frac: 1.0,
            });
        }
    } else {
        out.push(BaseSeg {
            edge,
            from_frac,
            to_frac,
        });
    }
}

fn recost_base_segments(
    graph: &Graph,
    costing: &CostModel,
    segs: &[BaseSeg],
) -> Result<RouteSolution, String> {
    if segs.is_empty() {
        return Err("empty path".to_string());
    }
    let mut steps = Vec::with_capacity(segs.len());
    let mut total_cost = 0.0_f64;
    let mut total_time = 0.0_f64;
    let mut total_dist = 0.0_f64;
    let mut prev_edge: Option<u32> = None;
    for seg in segs {
        let edge = &graph.edges[seg.edge as usize];
        let ec = costing.edge_cost(graph, seg.edge);
        let frac = (seg.to_frac - seg.from_frac).max(0.0);
        let mut step_time = ec.time * frac;
        let step_dist = ec.distance_m * frac;
        let mut step_cost = ec.cost * frac;
        if let Some(pe) = prev_edge {
            if graph.edges[pe as usize].to == edge.from {
                let cell = turn_cell_between(graph, pe, seg.edge, edge.from);
                let trans = costing.transition_cost(graph, pe, seg.edge, edge.from, cell);
                step_time += trans.time;
                step_cost += trans.cost;
            }
        }
        total_time += step_time;
        total_dist += step_dist;
        total_cost += step_cost;
        prev_edge = Some(seg.edge);
        steps.push(PathStep {
            edge_idx: seg.edge,
            from_frac: seg.from_frac,
            to_frac: seg.to_frac,
            distance_m: step_dist,
            time: step_time.max(0.0),
        });
    }
    if !validate_path_restrictions(graph, &steps) {
        return Err("route violates turn restriction".to_string());
    }
    Ok(RouteSolution {
        steps,
        cost: total_cost,
        time: total_time,
        distance_m: total_dist,
    })
}

fn build_solution(
    graph: &Graph,
    costing: &CostModel,
    scratch: &Scratch,
    best: &BestConn,
) -> Result<RouteSolution, String> {
    let mut segs: Vec<BaseSeg> = Vec::new();
    match *best {
        BestConn::Direct {
            edge,
            from_frac,
            to_frac,
            ..
        } => {
            expand_label_seg(graph, &mut segs, edge, from_frac, to_frac);
        }
        BestConn::Edge {
            fwd_label,
            rev_label,
            ..
        } => {
            let fl = &scratch.f_labels[fwd_label as usize];
            let mut fchain = Vec::new();
            let mut cur = fl.parent;
            while let Some(ci) = cur {
                fchain.push(ci);
                cur = scratch.f_labels[ci as usize].parent;
            }
            fchain.reverse();
            for &ci in &fchain {
                let l = &scratch.f_labels[ci as usize];
                expand_label_seg(graph, &mut segs, l.edge, l.from_frac, l.to_frac);
            }
            let mut rchain = Vec::new();
            let mut cur = Some(rev_label);
            while let Some(ci) = cur {
                rchain.push(ci);
                cur = scratch.r_labels[ci as usize].next;
            }
            for (i, &ci) in rchain.iter().enumerate() {
                let rl = &scratch.r_labels[ci as usize];
                // When the forward label is an origin seed on the connection
                // edge, the leading edge starts at the origin fraction, not at
                // the edge's start node.
                let from_frac = if i == 0 && fl.parent.is_none() && fl.edge == rl.edge {
                    fl.from_frac
                } else {
                    0.0
                };
                expand_label_seg(graph, &mut segs, rl.edge, from_frac, rl.to_frac);
            }
        }
    }
    recost_base_segments(graph, costing, &segs)
}

fn shortcut_fwd_allowed(graph: &Graph, scratch: &mut Scratch, sidx: u32, limit_dist: f64) -> bool {
    let se = &graph.edges[sidx as usize];
    let lvl = edge_level(se);
    let opp = scratch.rev_state(sidx);
    let stop = stop_expanding(lvl + 1, &scratch.up_fwd, limit_dist, scratch.relax);
    let allow =
        opp == STATUS_TEMPORARY || opp == STATUS_PERMANENT || (opp != STATUS_SKIPPED && stop);
    if !allow {
        scratch.mark_fwd_skipped(sidx);
    }
    allow
}

fn shortcut_rev_allowed(graph: &Graph, scratch: &mut Scratch, sidx: u32, limit_dist: f64) -> bool {
    let se = &graph.edges[sidx as usize];
    let lvl = edge_level(se);
    let opp = scratch.fwd_state(sidx);
    let stop = stop_expanding(lvl + 1, &scratch.up_rev, limit_dist, scratch.relax);
    let allow =
        opp == STATUS_TEMPORARY || opp == STATUS_PERMANENT || (opp != STATUS_SKIPPED && stop);
    if !allow {
        scratch.mark_rev_skipped(sidx);
    }
    allow
}

#[allow(clippy::too_many_arguments)]
fn find_route_bidir_inner(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
    origin_points: &[(f64, f64)],
    allow_destination_only: bool,
    relax: bool,
    scratch: &mut Scratch,
) -> Result<RouteSolution, String> {
    if starts.is_empty() {
        return Err("no suitable edges near origin".to_string());
    }
    if goals.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }
    scratch.prepare(graph.edges.len());
    scratch.relax = relax;

    // Valhalla initializes the forward A* heuristic with the first correlated
    // destination edge point before SetDestination filters candidates.
    let target_points: Vec<(f64, f64)> = goals
        .first()
        .map(|g| vec![(g.snap_lat, g.snap_lon)])
        .unwrap_or_default();

    let has_origin_outbound = starts
        .iter()
        .any(|s| s.fraction.clamp(0.0, 1.0) < 1.0 - 1e-9);
    let starts: Vec<SnapCandidate> = if has_origin_outbound {
        starts
            .iter()
            .filter(|s| s.fraction.clamp(0.0, 1.0) < 1.0 - 1e-9)
            .cloned()
            .collect()
    } else {
        starts.to_vec()
    };
    let has_dest_inbound = goals.iter().any(|g| g.fraction.clamp(0.0, 1.0) > 1e-9);
    let goals: Vec<SnapCandidate> = if has_dest_inbound {
        goals
            .iter()
            .filter(|g| g.fraction.clamp(0.0, 1.0) > 1e-9)
            .cloned()
            .collect()
    } else {
        goals.to_vec()
    };

    let mut goal_by_edge: HashMap<u32, (f64, f64)> = HashMap::new();
    for goal in &goals {
        if !costing.edge_allowed(graph, goal.edge_idx) {
            continue;
        }
        let frac = goal.fraction.clamp(0.0, 1.0);
        let snap_cost = if goal.distance_m.is_finite() {
            goal.distance_m.max(0.0)
        } else {
            0.0
        };
        goal_by_edge
            .entry(goal.edge_idx)
            .or_insert((frac, snap_cost));
    }
    if goal_by_edge.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }
    let heur_speed_mps = costing.heuristic_speed_kph(graph) / 3.6;
    let heur_scale = graph.heuristic_scale;
    let max_pat = graph
        .restrictions
        .iter()
        .map(|r| r.pattern.len())
        .max()
        .unwrap_or(0);

    let mut best: Option<BestConn> = None;
    let mut threshold = f64::INFINITY;

    // Direct same-edge routes.
    for start in &starts {
        if !costing.edge_allowed(graph, start.edge_idx) {
            continue;
        }
        let s_frac = start.fraction.clamp(0.0, 1.0);
        if let Some(&(g_frac, goal_snap)) = goal_by_edge.get(&start.edge_idx) {
            if g_frac + 1e-9 >= s_frac {
                let delta = (g_frac - s_frac).max(0.0);
                let ec = costing.edge_cost(graph, start.edge_idx);
                let start_snap = if start.distance_m.is_finite() {
                    start.distance_m.max(0.0)
                } else {
                    0.0
                };
                let g = ec.cost * delta + start_snap + goal_snap;
                update_best_conn(
                    &mut best,
                    &mut threshold,
                    BestConn::Direct {
                        edge: start.edge_idx,
                        from_frac: s_frac,
                        to_frac: g_frac.max(s_frac),
                        g,
                    },
                    g,
                );
            }
        }
    }

    // Forward initial states.
    for start in &starts {
        if !costing.edge_allowed(graph, start.edge_idx) {
            continue;
        }
        let s_frac = start.fraction.clamp(0.0, 1.0);
        let frac = (1.0 - s_frac).max(0.0);
        let ec = costing.edge_cost(graph, start.edge_idx);
        let start_snap = if start.distance_m.is_finite() {
            start.distance_m.max(0.0)
        } else {
            0.0
        };
        let g = ec.cost * frac + start_snap;
        let time = ec.time * frac;
        let dist = ec.distance_m * frac;
        let hist_id = next_hist_context(graph, 0, start.edge_idx);
        if scratch.fwd_update(start.edge_idx, hist_id, g) {
            scratch.mark_fwd_temp(start.edge_idx);
            let edge = &graph.edges[start.edge_idx as usize];
            let limit_dist = node_distance_to_points(graph, edge.to, origin_points);
            let idx = scratch.f_labels.len() as u32;
            scratch.f_labels.push(FLabel {
                edge: start.edge_idx,
                parent: None,
                from_frac: s_frac,
                to_frac: 1.0,
                g,
                time,
                dist,
                hist_id,
                limit_dist,
            });
            scratch.fwd_edge_record(start.edge_idx, g, idx);
            let h = heuristic_m(graph, edge.to, &target_points) * heur_scale / heur_speed_mps;
            let sortcost = g + h;
            scratch.f_heap.push(FOpen {
                bucket: bucket_of(sortcost),
                sortcost,
                seq: scratch.seq_f,
                label: idx,
            });
            scratch.seq_f += 1;
        }
    }

    // Reverse initial states from destination.
    for goal in &goals {
        if !costing.edge_allowed(graph, goal.edge_idx) {
            continue;
        }
        let frac = goal.fraction.clamp(0.0, 1.0);
        let snap_cost = if goal.distance_m.is_finite() {
            goal.distance_m.max(0.0)
        } else {
            0.0
        };
        let edge = &graph.edges[goal.edge_idx as usize];
        if frac > 1e-9 {
            let ec = costing.edge_cost(graph, goal.edge_idx);
            let g = ec.cost * frac + snap_cost;
            let time = ec.time * frac;
            let dist = ec.distance_m * frac;
            if scratch.rev_update(goal.edge_idx, g) {
                scratch.mark_rev_temp(goal.edge_idx);
                let limit_dist = node_distance_to_points(graph, edge.from, &target_points);
                let idx = scratch.r_labels.len() as u32;
                scratch.r_labels.push(RLabel {
                    edge: goal.edge_idx,
                    next: None,
                    to_frac: frac,
                    g,
                    time,
                    dist,
                    limit_dist,
                });
                scratch.rev_edge_label[goal.edge_idx as usize] = idx;
                let h = heuristic_m(graph, edge.from, origin_points) * heur_scale / heur_speed_mps;
                let sortcost = g + h;
                scratch.r_heap.push(ROpen {
                    bucket: bucket_of(sortcost),
                    sortcost,
                    seq: scratch.seq_r,
                    label: idx,
                });
                scratch.seq_r += 1;
            }
        } else {
            // Destination at the start node of this edge: seed each incoming edge ending here.
            let node_idx = edge.from;
            let incoming: Vec<u32> = graph.nodes[node_idx as usize].incoming.clone();
            for p in incoming {
                if !costing.edge_allowed(graph, p) {
                    continue;
                }
                let pe = &graph.edges[p as usize];
                let ec = costing.edge_cost(graph, p);
                let g = ec.cost + snap_cost;
                let time = ec.time;
                let dist = ec.distance_m;
                if scratch.rev_update(p, g) {
                    scratch.mark_rev_temp(p);
                    let limit_dist = node_distance_to_points(graph, pe.from, &target_points);
                    let idx = scratch.r_labels.len() as u32;
                    scratch.r_labels.push(RLabel {
                        edge: p,
                        next: None,
                        to_frac: 1.0,
                        g,
                        time,
                        dist,
                        limit_dist,
                    });
                    scratch.rev_edge_label[p as usize] = idx;
                    let h =
                        heuristic_m(graph, pe.from, origin_points) * heur_scale / heur_speed_mps;
                    let sortcost = g + h;
                    scratch.r_heap.push(ROpen {
                        bucket: bucket_of(sortcost),
                        sortcost,
                        seq: scratch.seq_r,
                        label: idx,
                    });
                    scratch.seq_r += 1;
                }
            }
        }
    }

    let mut loop_count = 0usize;
    let mut expand_forward = true;
    let mut expand_reverse = true;
    let mut fwd_pred_label: Option<u32> = None;
    let mut rev_pred_label: Option<u32> = None;
    let mut fwd_pred_sortcost = f64::INFINITY;
    let mut rev_pred_sortcost = f64::INFINITY;
    let mut fwd_pred_limit_dist = 0.0_f64;
    let mut rev_pred_limit_dist = 0.0_f64;
    // Valhalla compensates for the asymmetric DistanceApproximator between the
    // two search directions with cost_diff_.
    let cost_diff = {
        let (olat, olon) = origin_points.first().copied().unwrap_or((0.0, 0.0));
        let (dlat, dlon) = target_points.first().copied().unwrap_or((0.0, 0.0));
        let mincostf = approx_distance_m(dlat, dlon, olat, olon) * heur_scale / heur_speed_mps;
        let mincostr = approx_distance_m(olat, olon, dlat, dlon) * heur_scale / heur_speed_mps;
        mincostf - mincostr
    };
    loop {
        loop_count += 1;
        if loop_count > 5_000_000 {
            return Err("bidirectional search iteration limit exceeded".to_string());
        }
        if expand_forward {
            // Drop stale entries from the top of the forward queue.
            let popped = loop {
                match scratch.f_heap.peek().copied() {
                    Some(top) => {
                        let l = &scratch.f_labels[top.label as usize];
                        if l.g > scratch.fwd_get(l.edge, l.hist_id) + 1e-9 {
                            scratch.f_heap.pop();
                        } else {
                            break Some(scratch.f_heap.pop().unwrap());
                        }
                    }
                    None => break None,
                }
            };
            if let Some(top) = popped {
                let fl = scratch.f_labels[top.label as usize];
                let edge_idx = fl.edge;
                fwd_pred_label = Some(top.label);
                fwd_pred_sortcost = top.sortcost;
                fwd_pred_limit_dist = fl.limit_dist;
                // Forward path to this edge can't be improved, so settle it.
                scratch.set_fwd_state(edge_idx, STATUS_PERMANENT);
                if top.sortcost + cost_diff > threshold {
                    break;
                }
                let rs = scratch.rev_state(edge_idx);
                let rev_seed = rs == STATUS_TEMPORARY
                    && scratch
                        .rev_edge_label_idx(edge_idx)
                        .map(|ri| scratch.r_labels[ri as usize].next.is_none())
                        .unwrap_or(false);
                if rs == STATUS_PERMANENT || rev_seed {
                    if let Some(ri) = scratch.rev_edge_label_idx(edge_idx) {
                        let rl = scratch.r_labels[ri as usize];
                        if rl.edge == edge_idx {
                            let ec = costing.edge_cost(graph, edge_idx);
                            let c = fl.g + rl.g - ec.cost;
                            update_best_conn(
                                &mut best,
                                &mut threshold,
                                BestConn::Edge {
                                    fwd_label: top.label,
                                    rev_label: ri,
                                    g: c,
                                },
                                c,
                            );
                            continue;
                        }
                    }
                }
            } else {
                if best.is_some() {
                    break;
                }
                return Err("no route found".to_string());
            }
        }
        if expand_reverse {
            // Drop stale entries from the top of the reverse queue.
            let popped = loop {
                match scratch.r_heap.peek().copied() {
                    Some(top) => {
                        let l = &scratch.r_labels[top.label as usize];
                        if l.g > scratch.rev_get(l.edge) + 1e-9 {
                            scratch.r_heap.pop();
                        } else {
                            break Some(scratch.r_heap.pop().unwrap());
                        }
                    }
                    None => break None,
                }
            };
            if let Some(top) = popped {
                let rl = scratch.r_labels[top.label as usize];
                let edge_idx = rl.edge;
                rev_pred_label = Some(top.label);
                rev_pred_sortcost = top.sortcost;
                rev_pred_limit_dist = rl.limit_dist;
                // Reverse path to this edge can't be improved, so settle it.
                scratch.set_rev_state(edge_idx, STATUS_PERMANENT);
                if top.sortcost > threshold {
                    break;
                }
                let fs = scratch.fwd_state(edge_idx);
                let fwd_seed = fs == STATUS_TEMPORARY
                    && scratch
                        .fwd_edge_best(edge_idx)
                        .map(|(_, li)| scratch.f_labels[li as usize].parent.is_none())
                        .unwrap_or(false);
                if fs == STATUS_PERMANENT || fwd_seed {
                    if let Some((fg, li)) = scratch.fwd_edge_best(edge_idx) {
                        let fl = scratch.f_labels[li as usize];
                        if fl.edge == edge_idx {
                            let ec = costing.edge_cost(graph, edge_idx);
                            let c = fg + rl.g - ec.cost;
                            update_best_conn(
                                &mut best,
                                &mut threshold,
                                BestConn::Edge {
                                    fwd_label: li,
                                    rev_label: top.label,
                                    g: c,
                                },
                                c,
                            );
                            continue;
                        }
                    }
                }
            } else {
                if best.is_some() {
                    break;
                }
                return Err("no route found".to_string());
            }
        }

        let forward_exhausted = fwd_pred_label.is_none();
        let reverse_exhausted = rev_pred_label.is_none();
        if forward_exhausted && reverse_exhausted {
            break;
        }
        // Exhaust hierarchy limits simultaneously in both directions.
        let mut force_f = false;
        let mut force_r = false;
        for level in (1..=2usize).rev() {
            let f_stop = stop_expanding(level, &scratch.up_fwd, fwd_pred_limit_dist, scratch.relax);
            let r_stop = stop_expanding(level, &scratch.up_rev, rev_pred_limit_dist, scratch.relax);
            if r_stop && !f_stop {
                force_f = true;
                break;
            } else if f_stop && !r_stop {
                force_r = true;
                break;
            }
        }
        if !forward_exhausted
            && ((!force_r && (fwd_pred_sortcost + cost_diff) < rev_pred_sortcost)
                || force_f
                || reverse_exhausted)
        {
            expand_forward = true;
            expand_reverse = false;
            let top_label = fwd_pred_label.unwrap();
            let top = FOpen {
                bucket: 0,
                sortcost: 0.0,
                seq: 0,
                label: top_label,
            };
            let fl = scratch.f_labels[top_label as usize];
            let edge_idx = fl.edge;
            let edge = &graph.edges[edge_idx as usize];
            let level = edge_level(edge);
            // Prune path if the maximum number of upward transitions has been
            // exceeded on this hierarchy level.
            if stop_expanding(level, &scratch.up_fwd, fl.limit_dist, scratch.relax) {
                continue;
            }
            // Reach-based pruning lower bound for the forward branch.
            if threshold.is_finite() && fl.parent.is_some() {
                let ec = costing.edge_cost(graph, edge_idx);
                let h_rev =
                    heuristic_m(graph, edge.to, origin_points) * heur_scale / heur_speed_mps;
                let route_lower_bound = fl.g - ec.cost + rev_pred_sortcost - h_rev;
                if route_lower_bound > threshold {
                    continue;
                }
            }
            let node_idx = edge.to;
            let node = &graph.nodes[node_idx as usize];
            let mut uturn_ref: Option<u32> = None;
            let mut disable_uturn = false;
            let mut same_mask: u32 = 0;

            if node.barrier_blocked {
                let mut cand = None;
                for &to_edge_idx in &node.outgoing {
                    if is_forward_uturn(graph, edge_idx, to_edge_idx, node_idx) {
                        cand = Some(to_edge_idx);
                        break;
                    }
                }
                if cand.is_none() {
                    for &sidx in graph.shortcuts_out(node_idx) {
                        if is_forward_uturn(graph, edge_idx, sidx, node_idx) {
                            cand = Some(sidx);
                            break;
                        }
                    }
                }
                if let Some(to_edge_idx) = cand {
                    if graph.is_shortcut_edge(to_edge_idx) {
                        if shortcut_fwd_allowed(graph, scratch, to_edge_idx, fl.limit_dist) {
                            let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                            expand_fwd_successor(
                                graph,
                                costing,
                                scratch,
                                top.label,
                                fl,
                                node_idx,
                                to_edge_idx,
                                cell,
                                true,
                                allow_destination_only,
                                origin_points,
                                &target_points,
                                heur_speed_mps,
                                heur_scale,
                            );
                        }
                    } else {
                        let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                        expand_fwd_successor(
                            graph,
                            costing,
                            scratch,
                            top.label,
                            fl,
                            node_idx,
                            to_edge_idx,
                            cell,
                            true,
                            allow_destination_only,
                            origin_points,
                            &target_points,
                            heur_speed_mps,
                            heur_scale,
                        );
                    }
                }
                continue;
            }

            let node_mask = node_level_mask(graph, node_idx);
            let orders: &[(usize, usize)] = match level {
                0 => &[(1, 1), (2, 1)],
                1 => &[(0, 0), (2, 1)],
                _ => &[(0, 0), (1, 0)],
            };

            // Same-level group (shortcuts precede base edges in Valhalla tiles).
            for &sidx in graph.shortcuts_out(node_idx) {
                if edge_level(&graph.edges[sidx as usize]) != level {
                    continue;
                }
                if is_forward_uturn(graph, edge_idx, sidx, node_idx) {
                    uturn_ref = Some(sidx);
                    continue;
                }
                if !shortcut_fwd_allowed(graph, scratch, sidx, fl.limit_dist) {
                    continue;
                }
                if let Some(meta) = graph.shortcut_meta(sidx) {
                    same_mask |= meta.fwd_mask;
                }
                let cell = turn_cell_between(graph, edge_idx, sidx, node_idx);
                if expand_fwd_successor(
                    graph,
                    costing,
                    scratch,
                    top.label,
                    fl,
                    node_idx,
                    sidx,
                    cell,
                    false,
                    allow_destination_only,
                    origin_points,
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                ) {
                    disable_uturn = true;
                }
            }
            for &to_edge_idx in &node.outgoing {
                let to_edge = &graph.edges[to_edge_idx as usize];
                if edge_level(to_edge) != level {
                    continue;
                }
                if is_forward_uturn(graph, edge_idx, to_edge_idx, node_idx) {
                    uturn_ref = Some(to_edge_idx);
                    continue;
                }
                if same_mask & graph.fwd_supersede_bit[to_edge_idx as usize] != 0 {
                    continue;
                }
                let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                if expand_fwd_successor(
                    graph,
                    costing,
                    scratch,
                    top.label,
                    fl,
                    node_idx,
                    to_edge_idx,
                    cell,
                    false,
                    allow_destination_only,
                    origin_points,
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                ) {
                    disable_uturn = true;
                }
            }

            // Transition groups in Valhalla hierarchy order.
            for &(target_level, is_down) in orders {
                if node_mask & (1 << target_level) == 0 {
                    continue;
                }
                if is_down == 0 {
                    scratch.up_fwd[level] += 1;
                } else if stop_expanding(
                    target_level,
                    &scratch.up_fwd,
                    fl.limit_dist,
                    scratch.relax,
                ) {
                    continue;
                }
                let mut trans_mask: u32 = 0;
                for &sidx in graph.shortcuts_out(node_idx) {
                    if edge_level(&graph.edges[sidx as usize]) != target_level {
                        continue;
                    }
                    if is_forward_uturn(graph, edge_idx, sidx, node_idx) {
                        continue;
                    }
                    if !shortcut_fwd_allowed(graph, scratch, sidx, fl.limit_dist) {
                        continue;
                    }
                    if let Some(meta) = graph.shortcut_meta(sidx) {
                        trans_mask |= meta.fwd_mask;
                    }
                    let cell = turn_cell_between(graph, edge_idx, sidx, node_idx);
                    if expand_fwd_successor(
                        graph,
                        costing,
                        scratch,
                        top.label,
                        fl,
                        node_idx,
                        sidx,
                        cell,
                        false,
                        allow_destination_only,
                        origin_points,
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                    ) {
                        disable_uturn = true;
                    }
                }
                for &to_edge_idx in &node.outgoing {
                    let to_edge = &graph.edges[to_edge_idx as usize];
                    if edge_level(to_edge) != target_level {
                        continue;
                    }
                    if is_forward_uturn(graph, edge_idx, to_edge_idx, node_idx) {
                        continue;
                    }
                    if trans_mask & graph.fwd_supersede_bit[to_edge_idx as usize] != 0 {
                        continue;
                    }
                    let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                    if expand_fwd_successor(
                        graph,
                        costing,
                        scratch,
                        top.label,
                        fl,
                        node_idx,
                        to_edge_idx,
                        cell,
                        false,
                        allow_destination_only,
                        origin_points,
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                    ) {
                        disable_uturn = true;
                    }
                }
            }
            if !disable_uturn && !node.synthetic_split {
                if let Some(to_edge_idx) = uturn_ref {
                    if graph.is_shortcut_edge(to_edge_idx) {
                        if shortcut_fwd_allowed(graph, scratch, to_edge_idx, fl.limit_dist) {
                            let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                            expand_fwd_successor(
                                graph,
                                costing,
                                scratch,
                                top.label,
                                fl,
                                node_idx,
                                to_edge_idx,
                                cell,
                                false,
                                allow_destination_only,
                                origin_points,
                                &target_points,
                                heur_speed_mps,
                                heur_scale,
                            );
                        }
                    } else if same_mask & graph.fwd_supersede_bit[to_edge_idx as usize] == 0 {
                        let cell = turn_cell_between(graph, edge_idx, to_edge_idx, node_idx);
                        expand_fwd_successor(
                            graph,
                            costing,
                            scratch,
                            top.label,
                            fl,
                            node_idx,
                            to_edge_idx,
                            cell,
                            false,
                            allow_destination_only,
                            origin_points,
                            &target_points,
                            heur_speed_mps,
                            heur_scale,
                        );
                    }
                }
            }
        } else {
            expand_forward = false;
            expand_reverse = true;
            let top_label = rev_pred_label.unwrap();
            let top = ROpen {
                bucket: 0,
                sortcost: 0.0,
                seq: 0,
                label: top_label,
            };
            let rl = scratch.r_labels[top_label as usize];
            let edge_idx = rl.edge;
            let edge = &graph.edges[edge_idx as usize];
            let level = edge_level(edge);
            // Prune path if the maximum number of upward transitions has been
            // exceeded on this hierarchy level.
            if stop_expanding(level, &scratch.up_rev, rl.limit_dist, scratch.relax) {
                continue;
            }
            // Reach-based pruning lower bound for the reverse branch.
            if threshold.is_finite() && rl.next.is_some() {
                let ec = costing.edge_cost(graph, edge_idx);
                let h_fwd =
                    heuristic_m(graph, edge.from, &target_points) * heur_scale / heur_speed_mps;
                let route_lower_bound = rl.g - ec.cost + fwd_pred_sortcost - h_fwd;
                if route_lower_bound > threshold {
                    continue;
                }
            }
            let node_idx = edge.from;
            let node = &graph.nodes[node_idx as usize];
            let mut uturn_ref: Option<u32> = None;
            let mut disable_uturn = false;
            let mut same_mask: u32 = 0;

            if node.barrier_blocked {
                let mut cand = None;
                for &p_idx in &node.incoming {
                    if is_reverse_uturn(graph, edge_idx, p_idx, node_idx) {
                        cand = Some(p_idx);
                        break;
                    }
                }
                if cand.is_none() {
                    for &sidx in graph.shortcuts_in(node_idx) {
                        if is_reverse_uturn(graph, edge_idx, sidx, node_idx) {
                            cand = Some(sidx);
                            break;
                        }
                    }
                }
                if let Some(p_idx) = cand {
                    if graph.is_shortcut_edge(p_idx) {
                        if shortcut_rev_allowed(graph, scratch, p_idx, rl.limit_dist) {
                            let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                            expand_rev_successor(
                                graph,
                                costing,
                                scratch,
                                top.label,
                                rl,
                                node_idx,
                                p_idx,
                                cell,
                                true,
                                allow_destination_only,
                                origin_points,
                                &target_points,
                                heur_speed_mps,
                                heur_scale,
                                max_pat,
                            );
                        }
                    } else {
                        let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                        expand_rev_successor(
                            graph,
                            costing,
                            scratch,
                            top.label,
                            rl,
                            node_idx,
                            p_idx,
                            cell,
                            true,
                            allow_destination_only,
                            origin_points,
                            &target_points,
                            heur_speed_mps,
                            heur_scale,
                            max_pat,
                        );
                    }
                }
                continue;
            }

            let node_mask = node_level_mask(graph, node_idx);
            let orders: &[(usize, usize)] = match level {
                0 => &[(1, 1), (2, 1)],
                1 => &[(0, 0), (2, 1)],
                _ => &[(0, 0), (1, 0)],
            };

            // Same-level incoming group (shortcuts precede base edges in Valhalla tiles).
            for &sidx in graph.shortcuts_in(node_idx) {
                if edge_level(&graph.edges[sidx as usize]) != level {
                    continue;
                }
                if is_reverse_uturn(graph, edge_idx, sidx, node_idx) {
                    uturn_ref = Some(sidx);
                    continue;
                }
                if !shortcut_rev_allowed(graph, scratch, sidx, rl.limit_dist) {
                    continue;
                }
                if let Some(meta) = graph.shortcut_meta(sidx) {
                    same_mask |= meta.rev_mask;
                }
                let cell = turn_cell_between(graph, sidx, edge_idx, node_idx);
                if expand_rev_successor(
                    graph,
                    costing,
                    scratch,
                    top.label,
                    rl,
                    node_idx,
                    sidx,
                    cell,
                    false,
                    allow_destination_only,
                    origin_points,
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                    max_pat,
                ) {
                    disable_uturn = true;
                }
            }
            for &p_idx in &node.incoming {
                let pe = &graph.edges[p_idx as usize];
                if edge_level(pe) != level {
                    continue;
                }
                if is_reverse_uturn(graph, edge_idx, p_idx, node_idx) {
                    uturn_ref = Some(p_idx);
                    continue;
                }
                if same_mask & graph.rev_supersede_bit[p_idx as usize] != 0 {
                    continue;
                }
                let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                if expand_rev_successor(
                    graph,
                    costing,
                    scratch,
                    top.label,
                    rl,
                    node_idx,
                    p_idx,
                    cell,
                    false,
                    allow_destination_only,
                    origin_points,
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                    max_pat,
                ) {
                    disable_uturn = true;
                }
            }

            for &(target_level, is_down) in orders {
                if node_mask & (1 << target_level) == 0 {
                    continue;
                }
                if is_down == 0 {
                    scratch.up_rev[level] += 1;
                } else if stop_expanding(
                    target_level,
                    &scratch.up_rev,
                    rl.limit_dist,
                    scratch.relax,
                ) {
                    continue;
                }
                let mut trans_mask: u32 = 0;
                for &sidx in graph.shortcuts_in(node_idx) {
                    if edge_level(&graph.edges[sidx as usize]) != target_level {
                        continue;
                    }
                    if is_reverse_uturn(graph, edge_idx, sidx, node_idx) {
                        continue;
                    }
                    if !shortcut_rev_allowed(graph, scratch, sidx, rl.limit_dist) {
                        continue;
                    }
                    if let Some(meta) = graph.shortcut_meta(sidx) {
                        trans_mask |= meta.rev_mask;
                    }
                    let cell = turn_cell_between(graph, sidx, edge_idx, node_idx);
                    if expand_rev_successor(
                        graph,
                        costing,
                        scratch,
                        top.label,
                        rl,
                        node_idx,
                        sidx,
                        cell,
                        false,
                        allow_destination_only,
                        origin_points,
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                        max_pat,
                    ) {
                        disable_uturn = true;
                    }
                }
                for &p_idx in &node.incoming {
                    let pe = &graph.edges[p_idx as usize];
                    if edge_level(pe) != target_level {
                        continue;
                    }
                    if is_reverse_uturn(graph, edge_idx, p_idx, node_idx) {
                        continue;
                    }
                    if trans_mask & graph.rev_supersede_bit[p_idx as usize] != 0 {
                        continue;
                    }
                    let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                    if expand_rev_successor(
                        graph,
                        costing,
                        scratch,
                        top.label,
                        rl,
                        node_idx,
                        p_idx,
                        cell,
                        false,
                        allow_destination_only,
                        origin_points,
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                        max_pat,
                    ) {
                        disable_uturn = true;
                    }
                }
            }
            if !disable_uturn && !node.synthetic_split {
                if let Some(p_idx) = uturn_ref {
                    if graph.is_shortcut_edge(p_idx) {
                        if shortcut_rev_allowed(graph, scratch, p_idx, rl.limit_dist) {
                            let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                            expand_rev_successor(
                                graph,
                                costing,
                                scratch,
                                top.label,
                                rl,
                                node_idx,
                                p_idx,
                                cell,
                                false,
                                allow_destination_only,
                                origin_points,
                                &target_points,
                                heur_speed_mps,
                                heur_scale,
                                max_pat,
                            );
                        }
                    } else if same_mask & graph.rev_supersede_bit[p_idx as usize] == 0 {
                        let cell = turn_cell_between(graph, p_idx, edge_idx, node_idx);
                        expand_rev_successor(
                            graph,
                            costing,
                            scratch,
                            top.label,
                            rl,
                            node_idx,
                            p_idx,
                            cell,
                            false,
                            allow_destination_only,
                            origin_points,
                            &target_points,
                            heur_speed_mps,
                            heur_scale,
                            max_pat,
                        );
                    }
                }
            }
        }
    }

    let Some(best) = best else {
        return Err("no route found".to_string());
    };
    // Edge connection where rev_label == u32::MAX is a node-goal shortcut stored as Direct above.
    let solution = build_solution(graph, costing, scratch, &best)?;
    if !validate_path_restrictions(graph, &solution.steps) {
        return Err("route violates turn restriction".to_string());
    }
    Ok(solution)
}

fn update_best_conn(best: &mut Option<BestConn>, threshold: &mut f64, conn: BestConn, cost: f64) {
    if best.is_none() || costs_less(cost, best.as_ref()) {
        *best = Some(conn);
        *threshold = cost + K_THRESHOLD_DELTA;
    }
}

fn costs_less(cost: f64, best: Option<&BestConn>) -> bool {
    match best {
        None => true,
        Some(BestConn::Direct { g, .. }) | Some(BestConn::Edge { g, .. }) => cost + 1e-9 < *g,
    }
}

pub fn find_route_bidir_strict(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    let mut scratch = take_scratch();
    // Valhalla initializes the reverse A* heuristic with the first correlated
    // origin edge point, not the whole candidate set.
    let origin_points: Vec<(f64, f64)> = starts
        .first()
        .map(|s| vec![(s.snap_lat, s.snap_lon)])
        .unwrap_or_default();
    let result = find_route_bidir_inner(
        graph,
        costing,
        starts,
        goals,
        &origin_points,
        false,
        false,
        &mut scratch,
    );
    return_scratch(scratch);
    result
}

pub fn find_route_bidir(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    let mut scratch = take_scratch();
    let origin_points: Vec<(f64, f64)> = starts
        .first()
        .map(|s| vec![(s.snap_lat, s.snap_lon)])
        .unwrap_or_default();
    let mut result = find_route_bidir_inner(
        graph,
        costing,
        starts,
        goals,
        &origin_points,
        false,
        false,
        &mut scratch,
    );
    if result.is_err() {
        result = find_route_bidir_inner(
            graph,
            costing,
            starts,
            goals,
            &origin_points,
            true,
            true,
            &mut scratch,
        );
    }
    return_scratch(scratch);
    result
}
