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

// Valhalla unidirectional A* default hierarchy limits. Levels follow
// TileHierarchy: 0 = primary or better, 1 = secondary/tertiary, 2 = local.
const K_MAX_UP_TRANSITIONS: [u64; 3] = [0, 400, 100];
const K_EXPAND_WITHIN_M: [f64; 3] = [100_000_000.0, 100_000.0, 5_000.0];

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
    /// True when this base edge is an inner edge of a runtime shortcut
    /// expansion (everything after the shortcut's first base edge).
    pub shortcut_inner: bool,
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
    relax: bool,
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
            relax: false,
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
        self.relax = false;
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

fn hierarchy_stopped(
    level: usize,
    up_transitions: &[u64; 3],
    dist_to_destination: f64,
    relax: bool,
) -> bool {
    let (max_scale, dist_scale) = if relax { (16, 4.0) } else { (1, 1.0) };
    up_transitions[level] > K_MAX_UP_TRANSITIONS[level] * max_scale
        && dist_to_destination > K_EXPAND_WITHIN_M[level] * dist_scale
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
        // level once the label is outside the destination expansion radius.
        let dist_dest = heuristic_m(graph, node_idx, target_points);
        if hierarchy_stopped(to_level, &scratch.up_transitions, dist_dest, scratch.relax) {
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
            let solution = reconstruct(&scratch.labels, item.label, item.g)?;
            if crate::search_bidir::validate_path_restrictions(graph, &solution.steps) {
                return Ok(solution);
            }
            continue;
        }
        let label = scratch.labels[item.label as usize];
        let best = scratch.get_best(label.edge, label.hist_id);
        if label.g > best + 1e-9 {
            continue;
        }
        let edge_idx = label.edge;
        let node_idx = graph.edges[edge_idx as usize].to;
        let level = edge_level(&graph.edges[edge_idx as usize]);
        let dist_dest = heuristic_m(graph, node_idx, &target_points);
        if hierarchy_stopped(level, &scratch.up_transitions, dist_dest, scratch.relax) {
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
        let node = &graph.nodes[node_idx as usize];
        let in_pos = graph.edges[edge_idx as usize].to_in_idx as usize;
        let pred_from = graph.edges[edge_idx as usize].from;
        let pred_way = graph.edges[edge_idx as usize].way_id;
        let pred_geom = graph.edges[edge_idx as usize].geom_key;
        let mut uturn_pos: Option<usize> = None;
        let mut disable_uturn = false;

        // Valhalla's node-access restriction branch expands only the opposing
        // edge and ignores its turn cell (mapgen encodes that as all-forbidden).
        if node.barrier_blocked {
            for &to_edge_idx in graph.ordered_outgoing(node_idx) {
                let out_pos = graph.edges[to_edge_idx as usize].from_out_idx as usize;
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
                        &target_points,
                        heur_speed_mps,
                        heur_scale,
                    );
                    break;
                }
            }
            continue;
        }

        for &to_edge_idx in graph.ordered_outgoing(node_idx) {
            let out_pos = graph.edges[to_edge_idx as usize].from_out_idx as usize;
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
                    &target_points,
                    heur_speed_mps,
                    heur_scale,
                );
            }
        }
    }
    Err("no route found".to_string())
}

fn endpoints_connected(graph: &Graph, starts: &[SnapCandidate], goals: &[SnapCandidate]) -> bool {
    starts.iter().any(|start| {
        let a = &graph.edges[start.edge_idx as usize];
        goals.iter().any(|goal| {
            let b = &graph.edges[goal.edge_idx as usize];
            a.from == b.from || a.from == b.to || a.to == b.from || a.to == b.to
        })
    })
}

fn nearest_candidates(candidates: &[SnapCandidate]) -> Option<Vec<SnapCandidate>> {
    let best = candidates.first()?.distance_m;
    if candidates
        .iter()
        .all(|candidate| candidate.distance_m <= best + 10.0 + 1e-9)
    {
        return None;
    }
    Some(
        candidates
            .iter()
            .filter(|candidate| candidate.distance_m <= best + 10.0 + 1e-9)
            .cloned()
            .collect(),
    )
}

fn find_selected_pass(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
    connected: bool,
    relaxed: bool,
) -> Result<RouteSolution, String> {
    if !connected {
        return if relaxed {
            crate::search_bidir::find_route_bidir_relaxed(graph, costing, starts, goals)
        } else {
            crate::search_bidir::find_route_bidir_strict(graph, costing, starts, goals)
        };
    }
    let mut scratch = take_scratch();
    let result = find_route_inner(
        graph,
        costing,
        starts,
        goals,
        relaxed,
        relaxed,
        &mut scratch,
    );
    return_scratch(scratch);
    result
}

fn find_route_impl(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
    allow_multipass: bool,
) -> Result<RouteSolution, String> {
    let connected = endpoints_connected(graph, starts, goals);
    if !allow_multipass {
        return find_selected_pass(graph, costing, starts, goals, connected, false);
    }

    let filtered_starts = nearest_candidates(starts);
    let filtered_goals = nearest_candidates(goals);
    let has_full_radius_retry = filtered_starts.is_some() || filtered_goals.is_some();
    let nearest_starts = filtered_starts.as_deref().unwrap_or(starts);
    let nearest_goals = filtered_goals.as_deref().unwrap_or(goals);
    let destination_only_blocked = nearest_starts
        .iter()
        .chain(nearest_goals)
        .any(|candidate| graph.edges[candidate.edge_idx as usize].is_destination_only());
    let mut result = find_selected_pass(
        graph,
        costing,
        nearest_starts,
        nearest_goals,
        connected,
        false,
    );
    // Farther terminals rescue destination-only correlation. They must not
    // bypass an access or turn-restriction failure at the nearest terminal.
    if result.is_err() && has_full_radius_retry && destination_only_blocked {
        result = find_selected_pass(graph, costing, starts, goals, connected, false);
    }
    if result.is_err() {
        // Retry the selected algorithm with relaxed hierarchy limits. Farther
        // terminals remain limited to the destination-only rescue above.
        let retry_starts = if destination_only_blocked {
            starts
        } else {
            nearest_starts
        };
        let retry_goals = if destination_only_blocked {
            goals
        } else {
            nearest_goals
        };
        result = find_selected_pass(graph, costing, retry_starts, retry_goals, connected, true);
    }
    result
}

/// Like find_route, but never retries with destination-only edges allowed.
pub fn find_route_strict(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    find_route_impl(graph, costing, starts, goals, false)
}

pub fn find_route(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    find_route_impl(graph, costing, starts, goals, true)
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
            shortcut_inner: false,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(from: u32, to: u32) -> Edge {
        Edge {
            key: 0,
            from,
            to,
            way_id: 0,
            llindex: 0,
            name_key: 0,
            ref_key: 0,
            names: Vec::new(),
            lane_count: 1,
            name_consistency: 0,
            geom_key: 0,
            speed_kph: 30,
            speed_limit_kph: 30,
            length_m: 100,
            grade_index: 0,
            road_class: 0,
            use_type: 0,
            surface: 0,
            density: 0,
            flags: 0,
            access_forward: 0,
            access_reverse: 0,
            geom_reversed: false,
            geom_idx: 0,
            start_heading: 0.0,
            end_heading: 0.0,
            from_out_idx: 0,
            to_in_idx: 0,
        }
    }

    fn candidate(edge_idx: u32, distance_m: f64) -> SnapCandidate {
        SnapCandidate {
            edge_idx,
            fraction: 0.0,
            distance_m,
            snap_lat: 0.0,
            snap_lon: 0.0,
            snap_heading: 0.0,
        }
    }

    #[test]
    fn selection_uses_any_shared_endpoint() {
        for (a, b) in [
            ((0, 1), (0, 1)),
            ((0, 1), (1, 2)),
            ((0, 1), (2, 1)),
            ((0, 1), (0, 2)),
            ((0, 1), (2, 0)),
        ] {
            let mut graph = Graph::default();
            graph.edges = vec![edge(a.0, a.1), edge(b.0, b.1)];
            assert!(endpoints_connected(
                &graph,
                &[candidate(0, 0.0)],
                &[candidate(1, 0.0)]
            ));
        }
        let mut graph = Graph::default();
        graph.edges = vec![edge(0, 1), edge(2, 3)];
        assert!(!endpoints_connected(
            &graph,
            &[candidate(0, 0.0)],
            &[candidate(1, 0.0)]
        ));
    }

    #[test]
    fn unidirectional_limits_use_destination_distance_and_relaxed_factors() {
        let up = [0, 401, 101];
        assert!(hierarchy_stopped(1, &up, 100_001.0, false));
        assert!(!hierarchy_stopped(1, &up, 100_000.0, false));
        assert!(!hierarchy_stopped(1, &up, 400_001.0, true));
        assert!(hierarchy_stopped(2, &up, 5_001.0, false));
        assert!(!hierarchy_stopped(2, &up, 20_001.0, true));

        let relaxed_up = [0, 6_401, 1_601];
        assert!(hierarchy_stopped(1, &relaxed_up, 400_001.0, true));
        assert!(!hierarchy_stopped(1, &relaxed_up, 400_000.0, true));
        assert!(hierarchy_stopped(2, &relaxed_up, 20_001.0, true));
    }

    #[test]
    fn nearest_terminals_use_the_ten_meter_tie_window() {
        let candidates = vec![
            candidate(0, 0.0),
            candidate(1, 5.0),
            candidate(2, 10.0),
            candidate(3, 10.001),
            candidate(4, 20.0),
        ];
        let filtered = nearest_candidates(&candidates).unwrap();
        assert_eq!(
            filtered.iter().map(|c| c.edge_idx).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(nearest_candidates(&candidates[..3]).is_none());
    }
}
