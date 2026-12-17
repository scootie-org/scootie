//! Edge-based A* search with turn matrices, via-way restrictions, and
//! partial-edge start/goal costs. Tie-breaking is deterministic: lowest cost,
//! then farthest progress, then insertion order.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{LazyLock, Mutex};

use scootie_router_format as fmt;

use crate::costing::CostModel;
use crate::geo;
use crate::graph::{Edge, Graph, SnapCandidate};

// Valhalla bidirectional A* default hierarchy limits. Levels follow
// TileHierarchy: 0 = primary or better, 1 = secondary/tertiary, 2 = local.
// Upward transitions out of levels 1 and 2 are counted globally; once the
// count exceeds the limit, that level stops expanding beyond the endpoint
// radius. The router runs a single unidirectional search over mapgen's flat
// graph instead of Valhalla's bidirectional hierarchy trees, so the limits
// are scaled to account for the larger explored cone and the effective
// endpoint radius is widened to keep local connectors usable near both ends.
// Removing them for full A* regressed v6 Valhalla parity (23/22 of 100 routes
// changed), so keep them until the cost-model difference is resolved.
const K_MAX_UP_TRANSITIONS: [u64; 3] = [0, 400, 100];
const K_HIERARCHY_SCALE: [u64; 3] = [1, 4, 4];
const K_EXPAND_WITHIN_M: [f64; 3] = [f64::INFINITY, 40_000.0, 10_000.0];

fn edge_level(edge: &Edge) -> usize {
    if edge.road_class <= scootie_router_format::road_class::PRIMARY {
        0
    } else if edge.road_class <= scootie_router_format::road_class::TERTIARY {
        1
    } else {
        2
    }
}

#[derive(Clone, Debug)]
pub struct PathStep {
    pub edge_idx: u32,
    pub from_frac: f64,
    pub to_frac: f64,
    pub distance_m: f64,
    pub time: f64,
}

#[derive(Clone, Debug)]
pub struct RouteSolution {
    pub steps: Vec<PathStep>,
    pub cost: f64,
    pub time: f64,
    pub distance_m: f64,
}

#[derive(Clone, Copy, Debug)]
struct Label {
    edge: u32,
    parent: Option<u32>,
    from_frac: f64,
    to_frac: f64,
    g: f64,
    time: f64,
    dist: f64,
    hist_id: u32,
}

#[derive(Clone, Debug)]
struct Open {
    bucket: i64,
    g: f64,
    seq: u64,
    label: u32,
    goal: bool,
}

impl PartialEq for Open {
    fn eq(&self, other: &Self) -> bool {
        self.bucket == other.bucket
            && self.g.to_bits() == other.g.to_bits()
            && self.seq == other.seq
            && self.goal == other.goal
            && self.label == other.label
    }
}

impl Eq for Open {}

impl PartialOrd for Open {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Open {
    fn cmp(&self, other: &Self) -> Ordering {
        // Valhalla's DoubleBucketQueue uses UnitSize=1 second and pops the
        // newest label (back) from the lowest cost bucket first (LIFO).
        other
            .bucket
            .cmp(&self.bucket)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

fn bucket_of(cost: f64) -> i64 {
    cost.floor() as i64
}

struct Scratch {
    best: Vec<f64>,
    stamps: Vec<u32>,
    generation: u32,
    hist_best: HashMap<(u32, u32), f64>,
    labels: Vec<Label>,
    heap: BinaryHeap<Open>,
    seq: u64,
    up_transitions: [u64; 3],
}

impl Scratch {
    fn new() -> Self {
        Self {
            best: Vec::new(),
            stamps: Vec::new(),
            generation: 0,
            hist_best: HashMap::new(),
            labels: Vec::new(),
            heap: BinaryHeap::new(),
            seq: 0,
            up_transitions: [0; 3],
        }
    }

    fn prepare(&mut self, edge_count: usize) {
        if self.best.len() < edge_count {
            self.best.resize(edge_count, f64::INFINITY);
            self.stamps.resize(edge_count, 0);
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.stamps.fill(0);
            self.generation = 1;
        }
        self.hist_best.clear();
        self.labels.clear();
        self.heap.clear();
        self.seq = 0;
        self.up_transitions = [0; 3];
    }

    fn get_best(&self, edge: u32, hist_id: u32) -> f64 {
        if hist_id == 0 {
            let idx = edge as usize;
            if self.stamps[idx] == self.generation {
                self.best[idx]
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

    fn try_update(&mut self, edge: u32, hist_id: u32, g: f64) -> bool {
        if hist_id == 0 {
            let idx = edge as usize;
            if self.stamps[idx] != self.generation {
                self.stamps[idx] = self.generation;
                self.best[idx] = g;
                true
            } else if g + 1e-9 < self.best[idx] {
                self.best[idx] = g;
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
}

static SCRATCH_POOL: LazyLock<Mutex<Vec<Scratch>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn take_scratch() -> Scratch {
    if let Ok(mut guard) = SCRATCH_POOL.lock() {
        if let Some(scratch) = guard.pop() {
            return scratch;
        }
    }
    Scratch::new()
}

fn return_scratch(scratch: Scratch) {
    if let Ok(mut guard) = SCRATCH_POOL.lock() {
        if guard.len() < 8 {
            guard.push(scratch);
        }
    }
}

/// Advance the restriction-prefix context with a new edge. Only restriction
/// edges ever produce a non-zero context id.
pub(crate) fn next_hist_context(graph: &Graph, current_ctx: u32, edge: u32) -> u32 {
    if graph.restriction_prefixes.len() <= 1 {
        return 0;
    }
    if current_ctx == 0 {
        return graph
            .restriction_single_prefix
            .get(&edge)
            .copied()
            .unwrap_or(0);
    }
    let prefix = &graph.restriction_prefixes[current_ctx as usize];
    let mut seq = Vec::with_capacity(prefix.len() + 1);
    seq.extend_from_slice(prefix);
    seq.push(edge);
    for len in (1..=seq.len()).rev() {
        if let Some(&id) = graph.restriction_prefix_map.get(&seq[seq.len() - len..]) {
            return id;
        }
    }
    0
}

pub(crate) fn restrictions_forbid_graph(graph: &Graph, hist_id: u32, candidate: u32) -> bool {
    restrictions_forbid(graph, hist_id, candidate)
}

fn restrictions_forbid(graph: &Graph, hist_id: u32, candidate: u32) -> bool {
    let Some(list) = graph.restriction_matches.get(hist_id as usize) else {
        return false;
    };
    if list.is_empty() {
        return false;
    }
    let mut any_only = false;
    let mut allowed_by_only = false;
    for &ridx in list {
        let restriction = &graph.restrictions[ridx as usize];
        match restriction.kind {
            fmt::via_restriction_kind::NO => {
                if restriction.to.contains(&candidate) {
                    return true;
                }
            }
            fmt::via_restriction_kind::ONLY => {
                any_only = true;
                if restriction.to.contains(&candidate) {
                    allowed_by_only = true;
                }
            }
            _ => {}
        }
    }
    any_only && !allowed_by_only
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
        .map(|&(tlat, tlon)| geo::haversine_m(lat, lon, tlat, tlon))
        .fold(f64::INFINITY, f64::min)
}

fn hierarchy_stopped(
    level: usize,
    up_transitions: &[u64; 3],
    dist_from_origin: f64,
    dist_to_destination: f64,
) -> bool {
    let dist = dist_from_origin.min(dist_to_destination);
    up_transitions[level] > K_MAX_UP_TRANSITIONS[level] * K_HIERARCHY_SCALE[level]
        && dist > K_EXPAND_WITHIN_M[level]
}

fn heuristic_m(graph: &Graph, node_idx: u32, target_points: &[(f64, f64)]) -> f64 {
    if target_points.is_empty() {
        return 0.0;
    }
    let node = &graph.nodes[node_idx as usize];
    let lat = node.lat();
    let lon = node.lon();
    target_points
        .iter()
        .map(|&(tlat, tlon)| geo::haversine_m(lat, lon, tlat, tlon))
        .fold(f64::INFINITY, f64::min)
}

#[allow(clippy::too_many_arguments)]
fn expand_successor(
    graph: &Graph,
    costing: &CostModel,
    scratch: &mut Scratch,
    parent_idx: u32,
    parent: Label,
    node_idx: u32,
    to_edge_idx: u32,
    cell: fmt::TurnCell,
    ignore_forbidden: bool,
    allow_destination_only: bool,
    goal_by_edge: &HashMap<u32, (f64, f64)>,
    origin_points: &[(f64, f64)],
    target_points: &[(f64, f64)],
    heur_speed_mps: f64,
    heur_scale: f64,
) -> bool {
    if !costing.edge_allowed(graph, to_edge_idx) {
        return false;
    }
    let pred = &graph.edges[parent.edge as usize];
    let to_edge = &graph.edges[to_edge_idx as usize];
    if !allow_destination_only && to_edge.is_destination_only() && !pred.is_destination_only() {
        return false;
    }
    let from_level = edge_level(pred);
    let to_level = edge_level(to_edge);
    if to_level > from_level {
        // Valhalla blocks downward transitions into an exhausted hierarchy
        // level once the label is outside the expansion radius.
        let dist_origin = node_distance_to_points(graph, node_idx, origin_points);
        let dist_dest = node_distance_to_points(graph, node_idx, target_points);
        if hierarchy_stopped(to_level, &scratch.up_transitions, dist_origin, dist_dest) {
            return false;
        }
    }
    if cell.forbidden && !ignore_forbidden {
        return false;
    }
    if !graph.restriction_matches.is_empty()
        && restrictions_forbid(graph, parent.hist_id, to_edge_idx)
    {
        return false;
    }

    let trans = costing.transition_cost(graph, parent.edge, to_edge_idx, node_idx, cell);
    if let Some(&(goal_frac, goal_snap)) = goal_by_edge.get(&to_edge_idx) {
        if goal_frac > 1e-9 {
            let f = goal_frac.clamp(0.0, 1.0);
            let ec = costing.edge_cost(graph, to_edge_idx);
            let new_g = parent.g + trans.cost + ec.cost * f + goal_snap;
            let new_time = parent.time + trans.time + ec.time * f;
            let new_dist = parent.dist + ec.distance_m * f;
            scratch.labels.push(Label {
                edge: to_edge_idx,
                parent: Some(parent_idx),
                from_frac: 0.0,
                to_frac: f,
                g: new_g,
                time: new_time,
                dist: new_dist,
                hist_id: 0,
            });
            let idx = (scratch.labels.len() - 1) as u32;
            scratch.heap.push(Open {
                bucket: bucket_of(new_g),
                g: new_g,
                seq: scratch.seq,
                label: idx,
                goal: true,
            });
            scratch.seq += 1;
        }
        // Entering the goal edge terminates at the destination point; do not
        // continue past it.
        return true;
    }

    let ec = costing.edge_cost(graph, to_edge_idx);
    let new_g = parent.g + trans.cost + ec.cost;
    let new_time = parent.time + trans.time + ec.time;
    let new_dist = parent.dist + ec.distance_m;
    let new_hist = next_hist_context(graph, parent.hist_id, to_edge_idx);
    if scratch.try_update(to_edge_idx, new_hist, new_g) {
        scratch.labels.push(Label {
            edge: to_edge_idx,
            parent: Some(parent_idx),
            from_frac: 0.0,
            to_frac: 1.0,
            g: new_g,
            time: new_time,
            dist: new_dist,
            hist_id: new_hist,
        });
        let idx = (scratch.labels.len() - 1) as u32;
        let h = heuristic_m(graph, to_edge.to, target_points) * heur_scale / heur_speed_mps;
        scratch.heap.push(Open {
            bucket: bucket_of(new_g + h),
            g: new_g,
            seq: scratch.seq,
            label: idx,
            goal: false,
        });
        scratch.seq += 1;
    }
    true
}

fn find_route_inner(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
    origin_points: &[(f64, f64)],
    allow_destination_only: bool,
    scratch: &mut Scratch,
) -> Result<RouteSolution, String> {
    if starts.is_empty() {
        return Err("no suitable edges near origin".to_string());
    }
    if goals.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }
    scratch.prepare(graph.edges.len());

    // Valhalla's SetOrigin skips inbound edges (percent_along == 1) when the
    // origin also correlates to an outbound edge at the same node. SetDestination
    // mirrors that by skipping outbound edges (percent_along == 0).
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
    let mut goal_nodes: HashMap<u32, f64> = HashMap::new();
    let mut target_points: Vec<(f64, f64)> = Vec::new();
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
        target_points.push((goal.snap_lat, goal.snap_lon));
        let edge = &graph.edges[goal.edge_idx as usize];
        if frac <= 1e-9 {
            goal_nodes
                .entry(edge.from)
                .and_modify(|d| *d = d.min(snap_cost))
                .or_insert(snap_cost);
        }
        if frac >= 1.0 - 1e-9 {
            goal_nodes
                .entry(edge.to)
                .and_modify(|d| *d = d.min(snap_cost))
                .or_insert(snap_cost);
        }
    }
    if goal_by_edge.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }

    let heur_speed_mps = costing.heuristic_speed_kph(graph) / 3.6;
    let heur_scale = graph.heuristic_scale;

    // Direct same-edge routes (including a partial edge ending ahead of origin).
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
                let time = ec.time * delta;
                let dist = ec.distance_m * delta;
                scratch.labels.push(Label {
                    edge: start.edge_idx,
                    parent: None,
                    from_frac: s_frac,
                    to_frac: g_frac.max(s_frac),
                    g,
                    time,
                    dist,
                    hist_id: 0,
                });
                let idx = (scratch.labels.len() - 1) as u32;
                scratch.heap.push(Open {
                    bucket: bucket_of(g),
                    g,
                    seq: scratch.seq,
                    label: idx,
                    goal: true,
                });
                scratch.seq += 1;
            }
        }
    }

    // Normal start states: traverse the remainder of the start edge to its end node.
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
        if scratch.try_update(start.edge_idx, hist_id, g) {
            scratch.labels.push(Label {
                edge: start.edge_idx,
                parent: None,
                from_frac: s_frac,
                to_frac: 1.0,
                g,
                time,
                dist,
                hist_id,
            });
            let idx = (scratch.labels.len() - 1) as u32;
            let edge = &graph.edges[start.edge_idx as usize];
            let h = heuristic_m(graph, edge.to, &target_points) * heur_scale / heur_speed_mps;
            scratch.heap.push(Open {
                bucket: bucket_of(g + h),
                g,
                seq: scratch.seq,
                label: idx,
                goal: false,
            });
            scratch.seq += 1;
        }
    }

    while let Some(item) = scratch.heap.pop() {
        if item.goal {
            return reconstruct(&scratch.labels, item.label, item.g);
        }
        let label = scratch.labels[item.label as usize];
        let best = scratch.get_best(label.edge, label.hist_id);
        if label.g > best + 1e-9 {
            continue;
        }
        let edge_idx = label.edge;
        let node_idx = graph.edges[edge_idx as usize].to;
        let level = edge_level(&graph.edges[edge_idx as usize]);
        let dist_origin = node_distance_to_points(graph, node_idx, origin_points);
        let dist_dest = node_distance_to_points(graph, node_idx, &target_points);
        if hierarchy_stopped(level, &scratch.up_transitions, dist_origin, dist_dest) {
            continue;
        }
        // Expanding a node at level L takes one upward transition for each
        // higher hierarchy level present at the physical node.
        {
            let node = &graph.nodes[node_idx as usize];
            let mut seen = [false; 3];
            for &eidx in &node.outgoing {
                let tl = edge_level(&graph.edges[eidx as usize]);
                if tl < level {
                    seen[tl] = true;
                }
            }
            for present in seen.iter().copied() {
                if present {
                    scratch.up_transitions[level] += 1;
                }
            }
        }
        if let Some(&goal_snap) = goal_nodes.get(&node_idx) {
            let total = label.g + goal_snap;
            scratch.heap.push(Open {
                bucket: bucket_of(total),
                g: total,
                seq: scratch.seq,
                label: item.label,
                goal: true,
            });
            scratch.seq += 1;
        }

        let node = &graph.nodes[node_idx as usize];
        let in_pos = graph.edges[edge_idx as usize].to_in_idx as usize;
        let pred_from = graph.edges[edge_idx as usize].from;
        let pred_way = graph.edges[edge_idx as usize].way_id;
        let pred_geom = graph.edges[edge_idx as usize].geom_key;
        let out_count = node.outgoing.len();
        let mut uturn_pos: Option<usize> = None;
        let mut disable_uturn = false;

        // Valhalla's node-access restriction branch expands only the opposing
        // edge and ignores its turn cell (mapgen encodes that as all-forbidden).
        if node.barrier_blocked {
            for out_pos in 0..out_count {
                let to_edge_idx = node.outgoing[out_pos];
                let to_edge = &graph.edges[to_edge_idx as usize];
                if to_edge.to == pred_from
                    && to_edge.from == node_idx
                    && to_edge.way_id == pred_way
                    && to_edge.geom_key == pred_geom
                {
                    let cell = node.turn_cell(in_pos, out_pos);
                    expand_successor(
                        graph,
                        costing,
                        scratch,
                        item.label,
                        label,
                        node_idx,
                        to_edge_idx,
                        cell,
                        true,
                        allow_destination_only,
                        &goal_by_edge,
                        origin_points,
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                    );
                    break;
                }
            }
            continue;
        }

        for out_pos in 0..out_count {
            let to_edge_idx = node.outgoing[out_pos];
            let to_edge = &graph.edges[to_edge_idx as usize];
            if to_edge.to == pred_from
                && to_edge.from == node_idx
                && to_edge.way_id == pred_way
                && to_edge.geom_key == pred_geom
            {
                uturn_pos = Some(out_pos);
                continue;
            }
            let cell = node.turn_cell(in_pos, out_pos);
            if expand_successor(
                graph,
                costing,
                scratch,
                item.label,
                label,
                node_idx,
                to_edge_idx,
                cell,
                false,
                allow_destination_only,
                &goal_by_edge,
                origin_points,
                &target_points,
                heur_speed_mps,
                heur_scale,
            ) {
                disable_uturn = true;
            }
        }

        if !disable_uturn && !node.synthetic_split {
            if let Some(out_pos) = uturn_pos {
                let to_edge_idx = node.outgoing[out_pos];
                let cell = node.turn_cell(in_pos, out_pos);
                expand_successor(
                    graph,
                    costing,
                    scratch,
                    item.label,
                    label,
                    node_idx,
                    to_edge_idx,
                    cell,
                    false,
                    allow_destination_only,
                    &goal_by_edge,
                    origin_points,
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                );
            }
        }
    }
    Err("no route found".to_string())
}

/// Like find_route, but never retries with destination-only edges allowed.
pub fn find_route_strict(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    if let Ok(solution) =
        crate::search_bidir::find_route_bidir_strict(graph, costing, starts, goals)
    {
        return Ok(solution);
    }
    let mut scratch = take_scratch();
    let origin_points: Vec<(f64, f64)> = starts.iter().map(|s| (s.snap_lat, s.snap_lon)).collect();
    let result = find_route_inner(
        graph,
        costing,
        starts,
        goals,
        &origin_points,
        false,
        &mut scratch,
    );
    return_scratch(scratch);
    result
}

pub fn find_route(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    if let Ok(solution) = crate::search_bidir::find_route_bidir(graph, costing, starts, goals) {
        return Ok(solution);
    }
    let mut scratch = take_scratch();
    let origin_points: Vec<(f64, f64)> = starts.iter().map(|s| (s.snap_lat, s.snap_lon)).collect();
    // Valhalla bidirectional A* disables destination-only edges on its first
    // pass, and retries with them allowed only when no path was found.
    let mut result = find_route_inner(
        graph,
        costing,
        starts,
        goals,
        &origin_points,
        false,
        &mut scratch,
    );
    if result.is_err() {
        result = find_route_inner(
            graph,
            costing,
            starts,
            goals,
            &origin_points,
            true,
            &mut scratch,
        );
    }
    return_scratch(scratch);
    result
}

fn reconstruct(labels: &[Label], goal_idx: u32, goal_cost: f64) -> Result<RouteSolution, String> {
    let mut chain = Vec::new();
    let mut cur = goal_idx;
    loop {
        chain.push(cur);
        match labels[cur as usize].parent {
            Some(parent) => cur = parent,
            None => break,
        }
        if chain.len() > labels.len() {
            return Err("route reconstruction cycle".to_string());
        }
    }
    chain.reverse();
    let mut steps = Vec::with_capacity(chain.len());
    for &idx in &chain {
        let label = &labels[idx as usize];
        let (parent_time, parent_dist) = match label.parent {
            Some(parent) => {
                let p = &labels[parent as usize];
                (p.time, p.dist)
            }
            None => (0.0, 0.0),
        };
        steps.push(PathStep {
            edge_idx: label.edge,
            from_frac: label.from_frac,
            to_frac: label.to_frac,
            distance_m: (label.dist - parent_dist).max(0.0),
            time: (label.time - parent_time).max(0.0),
        });
    }
    let goal = &labels[goal_idx as usize];
    Ok(RouteSolution {
        steps,
        cost: goal_cost,
        time: goal.time,
        distance_m: goal.dist,
    })
}
