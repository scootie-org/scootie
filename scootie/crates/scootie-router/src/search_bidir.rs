//! Bidirectional A* search ported from Valhalla 3.6.3
//! `thor::BidirectionalAStar`: f32 costs and sorting, in-place temporary
//! label updates, Valhalla's DoubleBucketQueue ordering (including its
//! unchanged-bucket decrease behavior and overflow rebasing), exact A*
//! heuristic factor and hierarchy-limit pruning.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use scootie_router_format as fmt;

use crate::costing::CostModel;
use crate::geo;
use crate::graph::{Edge, Graph, SnapCandidate};
use crate::search::{next_hist_context, PathStep, RouteSolution};

// Valhalla hierarchy_limits.h defaults for bidirectional A*.
const K_MAX_UP_TRANSITIONS: [u64; 3] = [0, 400, 100];
const K_SCALE: [u64; 3] = [1, 1, 1];
const K_EXPAND_WITHIN_M: [f32; 3] = [f32::MAX, 20_000.0, 5_000.0];
const K_THRESHOLD_DELTA: f32 = 420.0;
static BIDIR_TRACE: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("SCOOTIE_BIDIR_TRACE").is_some());

macro_rules! btrace {
    ($($arg:tt)*) => {
        if *BIDIR_TRACE {
            eprintln!($($arg)*);
        }
    };
}

fn edge_level(edge: &Edge) -> usize {
    if edge.road_class <= fmt::road_class::PRIMARY {
        0
    } else if edge.road_class <= fmt::road_class::TERTIARY {
        1
    } else {
        2
    }
}

fn stop_expanding(level: usize, up: &[u64; 3], dist: f32, relax: bool) -> bool {
    // DynamicCost::RelaxHierarchyLimits(using_bidirectional=true).
    let (max_scale, dist_scale) = if relax {
        (8u64, 2.0f32)
    } else {
        (1u64, 1.0f32)
    };
    let max_up = K_MAX_UP_TRANSITIONS[level] * K_SCALE[level] * max_scale;
    let within = K_EXPAND_WITHIN_M[level] * dist_scale;
    up[level] > max_up && dist > within
}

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

/// Return the flag on the directed edge opposing an actual forward-traversal
/// edge. Reverse labels in Valhalla inherit not_thru from that opposing edge.
/// Legacy packs without an opposing record retain the base edge's flag.
fn opposing_not_thru(graph: &Graph, edge_idx: u32) -> bool {
    let edge = &graph.edges[edge_idx as usize];
    let node_idx = edge.to;
    let opposing = graph.nodes[node_idx as usize]
        .outgoing
        .iter()
        .copied()
        .chain(graph.shortcuts_out(node_idx).iter().copied())
        .find(|&candidate| is_reverse_uturn(graph, candidate, edge_idx, node_idx));
    opposing.map_or_else(
        || edge.is_not_thru(),
        |idx| graph.edges[idx as usize].is_not_thru(),
    )
}

// Valhalla midgard::DistanceApproximator + AStarHeuristic, in f32 as in
// distanceapproximator.h / astarheuristic.h.
const K_METERS_PER_DEG_LAT: f64 = 110567.0;
const K_RAD_PER_DEG: f32 = std::f32::consts::PI / 180.0_f32;

#[derive(Clone, Copy)]
struct AstarHeuristic {
    center_lat: f64,
    center_lon: f64,
    m_per_lng_degree: f64,
    costfactor: f32,
}

impl AstarHeuristic {
    fn new(lat: f64, lon: f64, costfactor: f32) -> Self {
        // DistanceApproximator::LngScalePerLat: cosf(double * float) returns float.
        let lng_scale = ((lat * K_RAD_PER_DEG as f64) as f32).cos() as f64;
        Self {
            center_lat: lat,
            center_lon: lon,
            m_per_lng_degree: lng_scale * K_METERS_PER_DEG_LAT,
            costfactor,
        }
    }

    fn distance_squared(&self, lat: f64, lon: f64) -> f64 {
        let lat_m = (lat - self.center_lat) * K_METERS_PER_DEG_LAT;
        let lon_m = (lon - self.center_lon) * self.m_per_lng_degree;
        let lat_sq = lat_m * lat_m;
        let lon_sq = lon_m * lon_m;
        lat_sq + lon_sq
    }

    /// AStarHeuristic::GetDistance: sqrtf(double DistanceSquared).
    fn distance_at(&self, lat: f64, lon: f64) -> f32 {
        (self.distance_squared(lat, lon) as f32).sqrt()
    }

    fn heuristic(&self, lat: f64, lon: f64) -> f32 {
        self.distance_at(lat, lon) * self.costfactor
    }
}

fn node_ll(graph: &Graph, node_idx: u32) -> (f64, f64) {
    let node = &graph.nodes[node_idx as usize];
    (node.lat(), node.lon())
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
    g: f32,
    time: f32,
    sortcost: f32,
    tc_cost: f32,
    hist_id: u32,
    limit_dist: f32,
    not_thru: bool,
    not_thru_pruning: bool,
}

#[derive(Clone, Copy, Debug)]
struct RLabel {
    edge: u32,
    next: Option<u32>,
    g: f32,
    time: f32,
    sortcost: f32,
    tc_cost: f32,
    limit_dist: f32,
    not_thru: bool,
    not_thru_pruning: bool,
}

trait QueueLabel {
    fn sortcost(&self) -> f32;
}

impl QueueLabel for FLabel {
    fn sortcost(&self) -> f32 {
        self.sortcost
    }
}

impl QueueLabel for RLabel {
    fn sortcost(&self) -> f32 {
        self.sortcost
    }
}

const K_BUCKET_RANGE: f32 = 20_000.0;
const K_BUCKET_COUNT: usize = 20_000;
const K_BUCKETS: usize = K_BUCKET_COUNT + 1;

#[derive(Clone, Copy)]
enum BucketTarget {
    Low(usize),
    Overflow,
}

/// Port of Valhalla `baldr::DoubleBucketQueue` with UnitSize=1 and
/// kBucketCount=20000: floor-second LIFO buckets plus overflow rebasing.
struct DoubleBucketQueue {
    buckets: Vec<Vec<u32>>,
    touched: Vec<usize>,
    overflow: Vec<u32>,
    mincost: f64,
    maxcost: f32,
    currentcost: f32,
    current: usize,
}

impl DoubleBucketQueue {
    fn new() -> Self {
        Self {
            buckets: (0..K_BUCKETS).map(|_| Vec::new()).collect(),
            touched: Vec::new(),
            overflow: Vec::new(),
            mincost: 0.0,
            maxcost: 0.0,
            currentcost: 0.0,
            current: 0,
        }
    }

    fn reuse(&mut self, mincost: f32) {
        let c = mincost as u32;
        let currentcost = c as f32;
        self.currentcost = currentcost;
        self.mincost = currentcost as f64;
        self.maxcost = (self.mincost + K_BUCKET_RANGE as f64) as f32;
        self.current = 0;
        for idx in self.touched.drain(..) {
            self.buckets[idx].clear();
        }
        self.overflow.clear();
    }

    fn push_low(&mut self, idx: usize, label: u32) {
        let bucket = &mut self.buckets[idx];
        if bucket.is_empty() {
            self.touched.push(idx);
        }
        bucket.push(label);
    }

    fn target(&self, cost: f32) -> BucketTarget {
        if cost < self.currentcost {
            let idx = self.current.min(K_BUCKETS - 1);
            BucketTarget::Low(idx)
        } else if cost < self.maxcost {
            let idx = ((cost as f64 - self.mincost) * 1.0_f32 as f64) as u32 as usize;
            BucketTarget::Low(idx.min(K_BUCKETS - 1))
        } else {
            BucketTarget::Overflow
        }
    }

    fn add(&mut self, label: u32, sortcost: f32) {
        match self.target(sortcost) {
            BucketTarget::Low(idx) => self.push_low(idx, label),
            BucketTarget::Overflow => self.overflow.push(label),
        }
    }

    /// Mirrors Valhalla's `decrease(label, newcost)`: it reads the old
    /// sortcost from the label container, compares old/new bucket vectors by
    /// value, and does nothing when they are the same bucket (keeping the
    /// label's LIFO position).
    fn decrease(&mut self, label: u32, old_sortcost: f32, new_sortcost: f32) {
        let prev = self.target(old_sortcost);
        let next = self.target(new_sortcost);
        // A queued label lives in exactly one bucket, so two distinct bucket
        // vectors cannot have equal contents. Valhalla's vector `!=` check
        // therefore reduces to same-bucket identity; checking that is O(1).
        let same = match (prev, next) {
            (BucketTarget::Low(a), BucketTarget::Low(b)) => a == b,
            (BucketTarget::Overflow, BucketTarget::Overflow) => true,
            _ => false,
        };
        if same {
            return;
        }
        match next {
            BucketTarget::Low(idx) => self.push_low(idx, label),
            BucketTarget::Overflow => self.overflow.push(label),
        }
        match prev {
            BucketTarget::Low(idx) => {
                self.buckets[idx].retain(|&l| l != label);
            }
            BucketTarget::Overflow => {
                self.overflow.retain(|&l| l != label);
            }
        }
    }

    fn advance_empty(&mut self) -> bool {
        while self.current < K_BUCKETS && self.buckets[self.current].is_empty() {
            self.current += 1;
            self.currentcost += 1.0_f32;
        }
        self.current == K_BUCKETS
    }

    fn pop<L: QueueLabel>(&mut self, labels: &[L]) -> Option<u32> {
        if self.advance_empty() {
            if self.overflow.is_empty() {
                if self.current > 0 {
                    self.current -= 1;
                }
                return None;
            }
            self.empty_overflow(labels);
            if self.advance_empty() {
                return None;
            }
        }
        self.buckets[self.current].pop()
    }

    fn empty_overflow<L: QueueLabel>(&mut self, labels: &[L]) {
        let Some(first) = self.overflow.first().copied() else {
            self.currentcost = self.mincost as f32;
            self.current = 0;
            return;
        };
        let mut min_cost = labels[first as usize].sortcost();
        for &label in self.overflow.iter().skip(1) {
            let cost = labels[label as usize].sortcost();
            if cost < min_cost {
                min_cost = cost;
            }
        }
        let min = min_cost;
        self.mincost +=
            (((min as f64 - self.mincost) / K_BUCKET_RANGE as f64).floor()) * K_BUCKET_RANGE as f64;
        if self.mincost > min as f64 {
            self.mincost -= K_BUCKET_RANGE as f64;
        } else if self.mincost + (K_BUCKET_RANGE as f64) < min as f64 {
            self.mincost += K_BUCKET_RANGE as f64;
        }
        self.maxcost = (self.mincost + K_BUCKET_RANGE as f64) as f32;
        let old = std::mem::take(&mut self.overflow);
        for label in old {
            let cost = labels[label as usize].sortcost();
            if cost < self.maxcost {
                let idx = ((cost as f64 - self.mincost) * 1.0_f32 as f64) as u32 as usize;
                self.push_low(idx.min(K_BUCKETS - 1), label);
            } else {
                self.overflow.push(label);
            }
        }
        self.currentcost = self.mincost as f32;
        self.current = 0;
    }
}

struct TopRef {
    label: u32,
}

#[derive(Clone, Debug)]
enum BestConn {
    Direct {
        edge: u32,
        from_frac: f64,
        to_frac: f64,
        g: f32,
    },
    Edge {
        fwd_label: u32,
        rev_label: u32,
        g: f32,
    },
}

const K_EDGE_CACHE_SIZE: usize = 1 << 14;
const K_EDGE_CACHE_MASK: usize = K_EDGE_CACHE_SIZE - 1;
const STATUS_INDEX_MASK: u32 = 0x0fff_ffff;

#[derive(Clone, Copy, Default)]
struct EdgeCostEntry {
    gen: u32,
    key: u32,
    cost: f32,
    time: f32,
}

struct Scratch {
    edge_cost_cache: Vec<EdgeCostEntry>,
    restriction_edges: Vec<u32>,
    fwd_status: Vec<u32>,
    fwd_touched: Vec<u32>,
    rev_status: Vec<u32>,
    rev_touched: Vec<u32>,
    generation: u32,
    f_labels: Vec<FLabel>,
    r_labels: Vec<RLabel>,
    f_queue: DoubleBucketQueue,
    r_queue: DoubleBucketQueue,
    heur_fwd: AstarHeuristic,
    heur_rev: AstarHeuristic,
    factor: f32,
    up_fwd: [u64; 3],
    up_rev: [u64; 3],
    relax: bool,
    not_thru_pruning: bool,
}

impl Scratch {
    fn new() -> Self {
        Self {
            edge_cost_cache: vec![EdgeCostEntry::default(); K_EDGE_CACHE_SIZE],
            restriction_edges: Vec::new(),
            fwd_status: Vec::new(),
            fwd_touched: Vec::new(),
            rev_status: Vec::new(),
            rev_touched: Vec::new(),
            generation: 0,
            f_labels: Vec::new(),
            r_labels: Vec::new(),
            f_queue: DoubleBucketQueue::new(),
            r_queue: DoubleBucketQueue::new(),
            heur_fwd: AstarHeuristic::new(0.0, 0.0, 0.0),
            heur_rev: AstarHeuristic::new(0.0, 0.0, 0.0),
            factor: 0.0,
            up_fwd: [0; 3],
            up_rev: [0; 3],
            relax: false,
            not_thru_pruning: true,
        }
    }

    fn prepare(&mut self, graph: &Graph) {
        let edge_count = graph.edges.len();
        if self.fwd_status.len() < edge_count {
            self.fwd_status.resize(edge_count, 0);
            self.rev_status.resize(edge_count, 0);
        }
        for edge in self.fwd_touched.drain(..) {
            self.fwd_status[edge as usize] = 0;
        }
        for edge in self.rev_touched.drain(..) {
            self.rev_status[edge as usize] = 0;
        }
        self.restriction_edges.clear();
        for restriction in &graph.restrictions {
            if let Some(&edge) = restriction.pattern.first() {
                self.restriction_edges.push(edge);
            }
        }
        self.restriction_edges.sort_unstable();
        self.restriction_edges.dedup();
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.edge_cost_cache.fill(EdgeCostEntry::default());
            self.generation = 1;
        }
        self.f_labels.clear();
        self.r_labels.clear();
        self.up_fwd = [0; 3];
        self.up_rev = [0; 3];
    }

    fn fwd_state(&self, edge: u32) -> u8 {
        (self.fwd_status[edge as usize] >> 28) as u8
    }
    fn rev_state(&self, edge: u32) -> u8 {
        (self.rev_status[edge as usize] >> 28) as u8
    }
    fn is_restriction_start(&self, edge: u32) -> bool {
        self.restriction_edges.binary_search(&edge).is_ok()
    }
    fn edge_cost_f32(&mut self, graph: &Graph, costing: &CostModel, edge: u32) -> (f32, f32) {
        let idx = ((edge as usize).wrapping_mul(0x9e37_79b1) >> 16) & K_EDGE_CACHE_MASK;
        let entry = &mut self.edge_cost_cache[idx];
        if entry.gen == self.generation && entry.key == edge {
            return (entry.cost, entry.time);
        }
        let ec = costing.edge_cost(graph, edge);
        let cost = ec.cost as f32;
        let time = ec.time as f32;
        *entry = EdgeCostEntry {
            gen: self.generation,
            key: edge,
            cost,
            time,
        };
        (cost, time)
    }

    fn fwd_index(&self, edge: u32) -> u32 {
        self.fwd_status[edge as usize] & STATUS_INDEX_MASK
    }
    fn rev_index(&self, edge: u32) -> u32 {
        self.rev_status[edge as usize] & STATUS_INDEX_MASK
    }
    fn set_fwd_status(&mut self, edge: u32, state: u8, index: u32) {
        let i = edge as usize;
        if self.fwd_status[i] == 0 {
            self.fwd_touched.push(edge);
        }
        self.fwd_status[i] = ((state as u32) << 28) | (index & STATUS_INDEX_MASK);
    }
    fn set_rev_status(&mut self, edge: u32, state: u8, index: u32) {
        let i = edge as usize;
        if self.rev_status[i] == 0 {
            self.rev_touched.push(edge);
        }
        self.rev_status[i] = ((state as u32) << 28) | (index & STATUS_INDEX_MASK);
    }
    fn update_fwd_state(&mut self, edge: u32, state: u8) {
        let i = edge as usize;
        let old = self.fwd_status[i];
        if old == 0 {
            self.fwd_touched.push(edge);
        }
        self.fwd_status[i] = ((state as u32) << 28) | (old & STATUS_INDEX_MASK);
    }
    fn update_rev_state(&mut self, edge: u32, state: u8) {
        let i = edge as usize;
        let old = self.rev_status[i];
        if old == 0 {
            self.rev_touched.push(edge);
        }
        self.rev_status[i] = ((state as u32) << 28) | (old & STATUS_INDEX_MASK);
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
        if guard.len() < 4 {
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
    _origin_points: &[(f64, f64)],
    _target_points: &[(f64, f64)],
    _heur_speed_mps: f64,
    _heur_scale: f64,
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
    if parent.hist_id != 0
        && crate::search::restrictions_forbid_graph(graph, parent.hist_id, to_edge_idx)
    {
        return false;
    }
    let trans = costing.transition_cost(graph, parent.edge, to_edge_idx, node_idx, cell);
    let (ec_cost, ec_time) = scratch.edge_cost_f32(graph, costing, to_edge_idx);
    let tc_cost = trans.cost as f32;
    let new_cost = (parent.g + ec_cost) + tc_cost;
    let new_time = (parent.time + ec_time) + trans.time as f32;
    let new_hist = if parent.hist_id == 0 {
        if scratch.is_restriction_start(to_edge_idx) {
            next_hist_context(graph, 0, to_edge_idx)
        } else {
            0
        }
    } else {
        next_hist_context(graph, parent.hist_id, to_edge_idx)
    };
    let not_thru = to_edge.is_not_thru();
    let not_thru_pruning = if scratch.not_thru_pruning {
        parent.not_thru_pruning || !not_thru
    } else {
        false
    };
    let state = scratch.fwd_state(to_edge_idx);
    if state == STATUS_TEMPORARY {
        let idx = scratch.fwd_index(to_edge_idx);
        let lab = &mut scratch.f_labels[idx as usize];
        if new_cost < lab.g {
            btrace!(
                "FTEMP parent={} child={} key={} old={} new={}",
                parent_idx,
                to_edge_idx,
                to_edge.key,
                lab.g,
                new_cost
            );
            let old_g = lab.g;
            let old_sortcost = lab.sortcost;
            let new_sortcost = old_sortcost - (old_g - new_cost);
            scratch.f_queue.decrease(idx, old_sortcost, new_sortcost);
            let lab = &mut scratch.f_labels[idx as usize];
            lab.parent = Some(parent_idx);
            lab.g = new_cost;
            lab.time = new_time;
            lab.sortcost = new_sortcost;
            lab.tc_cost = tc_cost;
            lab.hist_id = new_hist;
        }
        return true;
    }
    let (lat, lon) = node_ll(graph, to_edge.to);
    let sort_dist = scratch.heur_fwd.distance_at(lat, lon);
    let sortcost = new_cost + (sort_dist * scratch.factor);
    let limit_dist = scratch.heur_rev.distance_at(lat, lon);
    let label_idx = scratch.f_labels.len() as u32;
    scratch.f_labels.push(FLabel {
        edge: to_edge_idx,
        parent: Some(parent_idx),
        g: new_cost,
        time: new_time,
        sortcost,
        tc_cost,
        hist_id: new_hist,
        limit_dist,
        not_thru,
        not_thru_pruning,
    });
    scratch.f_queue.add(label_idx, sortcost);
    scratch.set_fwd_status(to_edge_idx, STATUS_TEMPORARY, label_idx);
    btrace!(
        "FNEW parent={} label={} child={} key={} node={} g={} sort={} hist={}",
        parent_idx,
        label_idx,
        to_edge_idx,
        to_edge.key,
        to_edge.to,
        new_cost,
        sortcost,
        new_hist
    );
    !(parent.not_thru_pruning && not_thru)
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
    _origin_points: &[(f64, f64)],
    _target_points: &[(f64, f64)],
    _heur_speed_mps: f64,
    _heur_scale: f64,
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
    if scratch.is_restriction_start(pred_edge_idx)
        && reverse_restrictions_forbid(graph, pred_edge_idx, cur_idx, &scratch.r_labels, max_pat)
    {
        return false;
    }
    let trans = costing.transition_cost(graph, pred_edge_idx, cur.edge, node_idx, cell);
    let (ec_cost, ec_time) = scratch.edge_cost_f32(graph, costing, pred_edge_idx);
    let tc_cost = trans.cost as f32;
    let new_cost = (cur.g + ec_cost) + tc_cost;
    let new_time = (cur.time + ec_time) + trans.time as f32;
    let not_thru = opposing_not_thru(graph, pred_edge_idx);
    let not_thru_pruning = if scratch.not_thru_pruning {
        cur.not_thru_pruning || !not_thru
    } else {
        false
    };
    let state = scratch.rev_state(pred_edge_idx);
    if state == STATUS_TEMPORARY {
        let idx = scratch.rev_index(pred_edge_idx);
        let lab = &mut scratch.r_labels[idx as usize];
        if new_cost < lab.g {
            btrace!(
                "RTEMP parent={} child={} key={} old={} new={}",
                cur_idx,
                pred_edge_idx,
                pred_edge.key,
                lab.g,
                new_cost
            );
            let old_g = lab.g;
            let old_sortcost = lab.sortcost;
            let new_sortcost = old_sortcost - (old_g - new_cost);
            scratch.r_queue.decrease(idx, old_sortcost, new_sortcost);
            let lab = &mut scratch.r_labels[idx as usize];
            lab.next = Some(cur_idx);
            lab.g = new_cost;
            lab.time = new_time;
            lab.sortcost = new_sortcost;
            lab.tc_cost = tc_cost;
        }
        return true;
    }
    let (lat, lon) = node_ll(graph, pred_edge.from);
    let sort_dist = scratch.heur_rev.distance_at(lat, lon);
    let sortcost = new_cost + (sort_dist * scratch.factor);
    let limit_dist = scratch.heur_fwd.distance_at(lat, lon);
    let label_idx = scratch.r_labels.len() as u32;
    scratch.r_labels.push(RLabel {
        edge: pred_edge_idx,
        next: Some(cur_idx),
        g: new_cost,
        time: new_time,
        sortcost,
        tc_cost,
        limit_dist,
        not_thru,
        not_thru_pruning,
    });
    scratch.r_queue.add(label_idx, sortcost);
    scratch.set_rev_status(pred_edge_idx, STATUS_TEMPORARY, label_idx);
    btrace!(
        "RNEW parent={} label={} child={} key={} node={} g={} sort={}",
        cur_idx,
        label_idx,
        pred_edge_idx,
        pred_edge.key,
        pred_edge.from,
        new_cost,
        sortcost
    );
    !(cur.not_thru_pruning && not_thru)
}

pub(crate) fn validate_path_restrictions(graph: &Graph, steps: &[PathStep]) -> bool {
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
    shortcut_inner: bool,
}

fn expand_label_seg(
    graph: &Graph,
    out: &mut Vec<BaseSeg>,
    edge: u32,
    from_frac: f64,
    to_frac: f64,
) {
    if graph.is_shortcut_edge(edge) {
        for (i, &base_edge) in graph.shortcut_chain_slice(edge).iter().enumerate() {
            out.push(BaseSeg {
                edge: base_edge,
                from_frac: 0.0,
                to_frac: 1.0,
                shortcut_inner: i > 0,
            });
        }
    } else {
        out.push(BaseSeg {
            edge,
            from_frac,
            to_frac,
            shortcut_inner: false,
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
            shortcut_inner: seg.shortcut_inner,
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
    start_fracs: &HashMap<u32, f64>,
    goal_fracs: &HashMap<u32, f64>,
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
            // Valhalla FormPath walks the forward label chain through the
            // connection edge, then the reverse chain starting at the reverse
            // label's predecessor (our `next` points toward the destination).
            let mut fchain = Vec::new();
            let mut cur = Some(fwd_label);
            while let Some(ci) = cur {
                fchain.push(ci);
                cur = scratch.f_labels[ci as usize].parent;
            }
            fchain.reverse();
            let mut rchain = Vec::new();
            let mut cur = scratch.r_labels[rev_label as usize].next;
            while let Some(ci) = cur {
                rchain.push(ci);
                cur = scratch.r_labels[ci as usize].next;
            }
            let path_len = fchain.len() + rchain.len();
            for (pos, &ci) in fchain.iter().enumerate() {
                let l = &scratch.f_labels[ci as usize];
                let from_frac = if l.parent.is_none() {
                    start_fracs.get(&l.edge).copied().unwrap_or(0.0)
                } else {
                    0.0
                };
                let to_frac = if pos + 1 == path_len {
                    goal_fracs.get(&l.edge).copied().unwrap_or(1.0)
                } else {
                    1.0
                };
                expand_label_seg(graph, &mut segs, l.edge, from_frac, to_frac);
            }
            for (pos, &ci) in rchain.iter().enumerate() {
                let rl = &scratch.r_labels[ci as usize];
                let is_last = fchain.len() + pos + 1 == path_len;
                let to_frac = if is_last {
                    goal_fracs.get(&rl.edge).copied().unwrap_or(1.0)
                } else {
                    1.0
                };
                expand_label_seg(graph, &mut segs, rl.edge, 0.0, to_frac);
            }
        }
    }
    recost_base_segments(graph, costing, &segs)
}

fn shortcut_fwd_allowed(graph: &Graph, scratch: &mut Scratch, sidx: u32, limit_dist: f32) -> bool {
    let se = &graph.edges[sidx as usize];
    let lvl = edge_level(se);
    let opp = scratch.rev_state(sidx);
    let stop = stop_expanding(lvl + 1, &scratch.up_fwd, limit_dist, scratch.relax);
    let allow =
        opp == STATUS_TEMPORARY || opp == STATUS_PERMANENT || (opp != STATUS_SKIPPED && stop);
    if !allow {
        scratch.set_fwd_status(sidx, STATUS_SKIPPED, 0);
    }
    allow
}

fn shortcut_rev_allowed(graph: &Graph, scratch: &mut Scratch, sidx: u32, limit_dist: f32) -> bool {
    let se = &graph.edges[sidx as usize];
    let lvl = edge_level(se);
    let opp = scratch.fwd_state(sidx);
    let stop = stop_expanding(lvl + 1, &scratch.up_rev, limit_dist, scratch.relax);
    let allow =
        opp == STATUS_TEMPORARY || opp == STATUS_PERMANENT || (opp != STATUS_SKIPPED && stop);
    if !allow {
        scratch.set_rev_status(sidx, STATUS_SKIPPED, 0);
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
    not_thru_pruning: bool,
    scratch: &mut Scratch,
) -> Result<RouteSolution, String> {
    if starts.is_empty() {
        return Err("no suitable edges near origin".to_string());
    }
    if goals.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }
    scratch.prepare(graph);
    scratch.relax = relax;
    scratch.not_thru_pruning = not_thru_pruning;

    // Valhalla Init() uses the first correlated edge point of each location
    // before SetOrigin/SetDestination filter their candidate lists.
    let target_points: Vec<(f64, f64)> = goals
        .first()
        .map(|g| vec![(g.snap_lat, g.snap_lon)])
        .unwrap_or_default();
    let origin_pt = origin_points.first().copied().unwrap_or((0.0, 0.0));
    let dest_pt = target_points.first().copied().unwrap_or((0.0, 0.0));
    // Real packs have heuristic_scale == 1.0, matching Valhalla's
    // AStarCostFactor exactly. Keep the pack admissibility scale for synthetic
    // packs whose recorded lengths are shorter than their endpoint chord.
    let factor = costing.astar_cost_factor() * graph.heuristic_scale as f32;
    let heur_speed_mps = 0.0_f64;
    let heur_scale = factor as f64;
    scratch.factor = factor;
    scratch.heur_fwd = AstarHeuristic::new(dest_pt.0, dest_pt.1, factor);
    scratch.heur_rev = AstarHeuristic::new(origin_pt.0, origin_pt.1, factor);
    let mincostf = scratch.heur_fwd.heuristic(origin_pt.0, origin_pt.1);
    let mincostr = scratch.heur_rev.heuristic(dest_pt.0, dest_pt.1);
    scratch.f_queue.reuse(mincostf);
    scratch.r_queue.reuse(mincostr);
    let cost_diff = mincostf - mincostr;

    let retained_edges: Vec<u32> = starts.iter().map(|s| s.edge_idx).collect();
    let origins = augment_origin_candidates(graph, costing, starts);
    let origin_snap_min = origins
        .iter()
        .map(|s| origin_snap_score(s.distance_m))
        .fold(f32::MAX, f32::min);
    let starts = eligible_origin_starts(origins);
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

    let mut start_fracs: HashMap<u32, f64> = HashMap::new();
    for start in &starts {
        if !costing.edge_allowed(graph, start.edge_idx) {
            continue;
        }
        start_fracs
            .entry(start.edge_idx)
            .or_insert(start.fraction.clamp(0.0, 1.0));
    }
    let mut goal_by_edge: HashMap<u32, (f64, f64)> = HashMap::new();
    let mut goal_fracs: HashMap<u32, f64> = HashMap::new();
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
        goal_fracs.entry(goal.edge_idx).or_insert(frac);
    }
    if goal_by_edge.is_empty() {
        return Err("no suitable edges near destination".to_string());
    }
    let max_pat = graph
        .restrictions
        .iter()
        .map(|r| r.pattern.len())
        .max()
        .unwrap_or(0);

    let mut best: Option<BestConn> = None;
    let mut threshold = f32::MAX;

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
                let start_snap = if retained_edges.contains(&start.edge_idx) {
                    start.distance_m.max(0.0)
                } else {
                    origin_snap_penalty(start.distance_m, origin_snap_min) as f64
                };
                let g = ec.cost * delta + start_snap + goal_snap;
                update_best_conn(
                    &mut best,
                    &mut threshold,
                    BestConn::Direct {
                        edge: start.edge_idx,
                        from_frac: s_frac,
                        to_frac: g_frac.max(s_frac),
                        g: g as f32,
                    },
                    g as f32,
                );
            }
        }
    }

    // Forward initial states (SetOrigin).
    for start in &starts {
        if !costing.edge_allowed(graph, start.edge_idx) {
            continue;
        }
        let s_frac = start.fraction.clamp(0.0, 1.0);
        let frac = (1.0_f32 - s_frac as f32).max(f32::EPSILON);
        let ec = costing.edge_cost(graph, start.edge_idx);
        let start_snap = if retained_edges.contains(&start.edge_idx) {
            start.distance_m.max(0.0)
        } else {
            origin_snap_penalty(start.distance_m, origin_snap_min) as f64
        };
        let partial_cost = ec.cost as f32 * frac;
        let g = (partial_cost as f64 + start_snap) as f32;
        let time = ec.time as f32 * frac;
        let hist_id = next_hist_context(graph, 0, start.edge_idx);
        let edge = &graph.edges[start.edge_idx as usize];
        let (lat, lon) = node_ll(graph, edge.to);
        let sort_dist = scratch.heur_fwd.distance_at(lat, lon);
        let sortcost = g + (sort_dist * factor);
        let limit_dist = scratch.heur_rev.distance_at(lat, lon);
        let idx = scratch.f_labels.len() as u32;
        scratch.f_labels.push(FLabel {
            edge: start.edge_idx,
            parent: None,
            g,
            time,
            sortcost,
            tc_cost: 0.0,
            hist_id,
            limit_dist,
            not_thru: false,
            not_thru_pruning: !edge.is_not_thru(),
        });
        scratch.f_queue.add(idx, sortcost);
        scratch.set_fwd_status(start.edge_idx, STATUS_TEMPORARY, idx);
    }

    // Reverse initial states from destination (SetDestination).
    for goal in &goals {
        if !costing.edge_allowed(graph, goal.edge_idx) {
            continue;
        }
        let frac = (goal.fraction.clamp(0.0, 1.0) as f32).max(f32::EPSILON);
        let snap_cost = if goal.distance_m.is_finite() {
            goal.distance_m.max(0.0)
        } else {
            0.0
        };
        let ec = costing.edge_cost(graph, goal.edge_idx);
        let partial_cost = ec.cost as f32 * frac;
        let g = (partial_cost as f64 + snap_cost) as f32;
        let time = ec.time as f32 * frac;
        let edge = &graph.edges[goal.edge_idx as usize];
        let (lat, lon) = node_ll(graph, edge.from);
        let sort_dist = scratch.heur_rev.distance_at(lat, lon);
        let sortcost = g + (sort_dist * factor);
        let limit_dist = scratch.heur_fwd.distance_at(lat, lon);
        let idx = scratch.r_labels.len() as u32;
        let not_thru_pruning = !opposing_not_thru(graph, goal.edge_idx);
        scratch.r_labels.push(RLabel {
            edge: goal.edge_idx,
            next: None,
            g,
            time,
            sortcost,
            tc_cost: 0.0,
            limit_dist,
            not_thru: false,
            not_thru_pruning,
        });
        scratch.r_queue.add(idx, sortcost);
        scratch.set_rev_status(goal.edge_idx, STATUS_TEMPORARY, idx);
    }

    let mut expand_forward = true;
    let mut expand_reverse = true;
    let mut fwd_pred_idx: Option<u32> = None;
    let mut rev_pred_idx: Option<u32> = None;
    let mut fwd_pred: Option<FLabel> = None;
    let mut rev_pred: Option<RLabel> = None;

    'search: loop {
        if expand_forward {
            match scratch.f_queue.pop(&scratch.f_labels) {
                Some(pop_idx) => {
                    let fl = scratch.f_labels[pop_idx as usize];
                    fwd_pred_idx = Some(pop_idx);
                    fwd_pred = Some(fl);
                    scratch.update_fwd_state(fl.edge, STATUS_PERMANENT);
                    if fl.sortcost + cost_diff > threshold {
                        break 'search;
                    }
                    let edge_idx = fl.edge;
                    let rs = scratch.rev_state(edge_idx);
                    let rev_is_seed = rs == STATUS_TEMPORARY
                        && scratch.r_labels[scratch.rev_index(edge_idx) as usize]
                            .next
                            .is_none();
                    if rs == STATUS_PERMANENT || rev_is_seed {
                        let rev_label_idx = scratch.rev_index(edge_idx);
                        if !connection_restrictions_forbid(graph, scratch, pop_idx, rev_label_idx) {
                            let rl = scratch.r_labels[rev_label_idx as usize];
                            let c = if let Some(p) = fl.parent {
                                (scratch.f_labels[p as usize].g + rl.g) + fl.tc_cost
                            } else {
                                let oppcost = rl
                                    .next
                                    .map(|ni| scratch.r_labels[ni as usize].g)
                                    .unwrap_or(0.0);
                                (fl.g + oppcost) + rl.tc_cost
                            };
                            btrace!(
                                "CONN_F fwd={} rev={} edge={} key={} c={} old_best={:?}",
                                pop_idx,
                                rev_label_idx,
                                edge_idx,
                                graph.edges[edge_idx as usize].key,
                                c,
                                best
                            );
                            let conn = BestConn::Edge {
                                fwd_label: pop_idx,
                                rev_label: rev_label_idx,
                                g: c,
                            };
                            if *BIDIR_TRACE {
                                match build_solution(
                                    graph,
                                    costing,
                                    scratch,
                                    &conn,
                                    &start_fracs,
                                    &goal_fracs,
                                ) {
                                    Ok(solution) => btrace!(
                                        "RECOST_F c={} recost={} distance={} steps={}",
                                        c,
                                        solution.cost,
                                        solution.distance_m,
                                        solution.steps.len()
                                    ),
                                    Err(error) => btrace!("RECOST_F c={} error={}", c, error),
                                }
                            }
                            update_best_conn(&mut best, &mut threshold, conn, c);
                            continue 'search;
                        } else {
                            btrace!(
                                "REJECT_F fwd={} rev={} edge={} key={}",
                                pop_idx,
                                rev_label_idx,
                                edge_idx,
                                graph.edges[edge_idx as usize].key
                            );
                        }
                    }
                }
                None => {
                    if best.is_some() {
                        break 'search;
                    }
                    return Err("no route found".to_string());
                }
            }
        }
        if expand_reverse {
            match scratch.r_queue.pop(&scratch.r_labels) {
                Some(pop_idx) => {
                    let rl = scratch.r_labels[pop_idx as usize];
                    rev_pred_idx = Some(pop_idx);
                    rev_pred = Some(rl);
                    scratch.update_rev_state(rl.edge, STATUS_PERMANENT);
                    if rl.sortcost > threshold {
                        break 'search;
                    }
                    let edge_idx = rl.edge;
                    let fs = scratch.fwd_state(edge_idx);
                    let fwd_is_seed = fs == STATUS_TEMPORARY
                        && scratch.f_labels[scratch.fwd_index(edge_idx) as usize]
                            .parent
                            .is_none();
                    if fs == STATUS_PERMANENT || fwd_is_seed {
                        let fwd_label_idx = scratch.fwd_index(edge_idx);
                        if !connection_restrictions_forbid(graph, scratch, fwd_label_idx, pop_idx) {
                            let fl = scratch.f_labels[fwd_label_idx as usize];
                            let c = if let Some(ni) = rl.next {
                                (scratch.r_labels[ni as usize].g + fl.g) + rl.tc_cost
                            } else {
                                let oppcost = fl
                                    .parent
                                    .map(|pi| scratch.f_labels[pi as usize].g)
                                    .unwrap_or(0.0);
                                (rl.g + oppcost) + fl.tc_cost
                            };
                            btrace!(
                                "CONN_R fwd={} rev={} edge={} key={} c={} old_best={:?}",
                                fwd_label_idx,
                                pop_idx,
                                edge_idx,
                                graph.edges[edge_idx as usize].key,
                                c,
                                best
                            );
                            let conn = BestConn::Edge {
                                fwd_label: fwd_label_idx,
                                rev_label: pop_idx,
                                g: c,
                            };
                            if *BIDIR_TRACE {
                                match build_solution(
                                    graph,
                                    costing,
                                    scratch,
                                    &conn,
                                    &start_fracs,
                                    &goal_fracs,
                                ) {
                                    Ok(solution) => btrace!(
                                        "RECOST_R c={} recost={} distance={} steps={}",
                                        c,
                                        solution.cost,
                                        solution.distance_m,
                                        solution.steps.len()
                                    ),
                                    Err(error) => btrace!("RECOST_R c={} error={}", c, error),
                                }
                            }
                            update_best_conn(&mut best, &mut threshold, conn, c);
                            continue 'search;
                        } else {
                            btrace!(
                                "REJECT_R fwd={} rev={} edge={} key={}",
                                fwd_label_idx,
                                pop_idx,
                                edge_idx,
                                graph.edges[edge_idx as usize].key
                            );
                        }
                    }
                }
                None => {
                    if best.is_some() {
                        break 'search;
                    }
                    return Err("no route found".to_string());
                }
            }
        }

        // Exhaust hierarchy limits simultaneously in both directions.
        let mut force_f = false;
        let mut force_r = false;
        for level in (1..=2usize).rev() {
            let f_pred = fwd_pred.expect("forward predecessor");
            let r_pred = rev_pred.expect("reverse predecessor");
            let f_stop = stop_expanding(level, &scratch.up_fwd, f_pred.limit_dist, scratch.relax);
            let r_stop = stop_expanding(level, &scratch.up_rev, r_pred.limit_dist, scratch.relax);
            if r_stop && !f_stop {
                force_f = true;
                break;
            } else if f_stop && !r_stop {
                force_r = true;
                break;
            }
        }
        let f_pred = fwd_pred.expect("forward predecessor");
        let r_pred = rev_pred.expect("reverse predecessor");
        if (!force_r && (f_pred.sortcost + cost_diff) < r_pred.sortcost) || force_f {
            expand_forward = true;
            expand_reverse = false;
            let top_label = fwd_pred_idx.expect("forward popped label");
            let top = TopRef { label: top_label };
            let fl = f_pred;
            let edge_idx = fl.edge;
            let edge = &graph.edges[edge_idx as usize];
            let level = edge_level(edge);
            // Settled not-thru labels can connect the trees above, but Valhalla
            // does not expand beyond them while pruning is active.
            if (fl.not_thru && fl.not_thru_pruning)
                || stop_expanding(level, &scratch.up_fwd, fl.limit_dist, scratch.relax)
            {
                continue;
            }
            // Reach-based pruning lower bound for the forward branch.
            if threshold != f32::MAX {
                if let Some(parent) = fl.parent {
                    let parent_g = scratch.f_labels[parent as usize].g;
                    let h_rev = fl.limit_dist * scratch.factor;
                    let route_lower_bound = ((parent_g + fl.tc_cost) + r_pred.sortcost) - h_rev;
                    if route_lower_bound > threshold {
                        continue;
                    }
                }
            }
            let node_idx = edge.to;
            let node = &graph.nodes[node_idx as usize];
            let mut uturn_ref: Option<u32> = None;
            let mut disable_uturn = false;
            let mut same_mask: u32 = 0;

            if node.barrier_blocked {
                let mut cand = None;
                for &to_edge_idx in graph.ordered_outgoing(node_idx) {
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
            for &to_edge_idx in graph.ordered_outgoing(node_idx) {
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
                    btrace!(
                        "UP_F node={} edge={} level={} target={} up={:?}",
                        node_idx,
                        edge_idx,
                        level,
                        target_level,
                        scratch.up_fwd
                    );
                } else if stop_expanding(
                    target_level,
                    &scratch.up_fwd,
                    fl.limit_dist,
                    scratch.relax,
                ) {
                    btrace!(
                        "DOWN_BLOCK_F node={} edge={} level={} target={} up={:?} dist={}",
                        node_idx,
                        edge_idx,
                        level,
                        target_level,
                        scratch.up_fwd,
                        fl.limit_dist
                    );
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
                for &to_edge_idx in graph.ordered_outgoing(node_idx) {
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
            let top_label = rev_pred_idx.expect("reverse popped label");
            let top = TopRef { label: top_label };
            let rl = r_pred;
            let edge_idx = rl.edge;
            let edge = &graph.edges[edge_idx as usize];
            let level = edge_level(edge);
            if (rl.not_thru && rl.not_thru_pruning)
                || stop_expanding(level, &scratch.up_rev, rl.limit_dist, scratch.relax)
            {
                continue;
            }
            // Reach-based pruning lower bound for the reverse branch.
            if threshold != f32::MAX {
                if let Some(parent) = rl.next {
                    let parent_g = scratch.r_labels[parent as usize].g;
                    let h_fwd = rl.limit_dist * scratch.factor;
                    let route_lower_bound = ((parent_g + rl.tc_cost) + f_pred.sortcost) - h_fwd;
                    if route_lower_bound > threshold {
                        continue;
                    }
                }
            }
            let node_idx = edge.from;
            let node = &graph.nodes[node_idx as usize];
            let mut uturn_ref: Option<u32> = None;
            let mut disable_uturn = false;
            let mut same_mask: u32 = 0;

            if node.barrier_blocked {
                let mut cand = None;
                for &p_idx in graph.ordered_incoming(node_idx) {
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
                    if let Some(meta) = graph.shortcut_meta(sidx) {
                        same_mask |= meta.rev_mask;
                    }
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
            for &p_idx in graph.ordered_incoming(node_idx) {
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
                    btrace!(
                        "UP_R node={} edge={} level={} target={} up={:?}",
                        node_idx,
                        edge_idx,
                        level,
                        target_level,
                        scratch.up_rev
                    );
                } else if stop_expanding(
                    target_level,
                    &scratch.up_rev,
                    rl.limit_dist,
                    scratch.relax,
                ) {
                    btrace!(
                        "DOWN_BLOCK_R node={} edge={} level={} target={} up={:?} dist={}",
                        node_idx,
                        edge_idx,
                        level,
                        target_level,
                        scratch.up_rev,
                        rl.limit_dist
                    );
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
                for &p_idx in graph.ordered_incoming(node_idx) {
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
    btrace!(
        "DONE best={:?} labels={}/{} up={:?}/{:?}",
        best,
        scratch.f_labels.len(),
        scratch.r_labels.len(),
        scratch.up_fwd,
        scratch.up_rev
    );
    let solution = build_solution(graph, costing, scratch, &best, &start_fracs, &goal_fracs)?;
    btrace!(
        "SOLUTION cost={} time={} distance={} steps={}",
        solution.cost,
        solution.time,
        solution.distance_m,
        solution.steps.len()
    );
    if !validate_path_restrictions(graph, &solution.steps) {
        return Err("route violates turn restriction".to_string());
    }
    Ok(solution)
}

fn connection_restrictions_forbid(
    graph: &Graph,
    scratch: &Scratch,
    fwd_label: u32,
    rev_label: u32,
) -> bool {
    let mut hist = scratch.f_labels[fwd_label as usize].hist_id;
    let mut current = scratch.r_labels[rev_label as usize].next;
    while hist != 0 {
        let Some(index) = current else {
            break;
        };
        let label = &scratch.r_labels[index as usize];
        if crate::search::restrictions_forbid_graph(graph, hist, label.edge) {
            return true;
        }
        hist = next_hist_context(graph, hist, label.edge);
        current = label.next;
    }
    false
}

fn update_best_conn(best: &mut Option<BestConn>, threshold: &mut f32, conn: BestConn, cost: f32) {
    let better = match best {
        None => true,
        Some(BestConn::Direct { g, .. }) => cost < *g,
        Some(BestConn::Edge { g, .. }) => cost < *g,
    };
    if better {
        *best = Some(conn);
        *threshold = cost + K_THRESHOLD_DELTA;
    }
}

fn edge_normal_at_snap(graph: &Graph, start: &SnapCandidate) -> Option<(f64, f64)> {
    let pts = geo::points_f64(&graph.edge_points(start.edge_idx));
    if pts.len() < 2 {
        return None;
    }
    let cum = geo::cumulative_lengths(&pts);
    let total = *cum.last()?;
    if total <= 0.0 {
        return None;
    }
    let target = start.fraction.clamp(0.0, 1.0) * total;
    let mut seg = pts.len() - 2;
    for i in 0..pts.len() - 1 {
        if target <= cum[i + 1] || i + 1 == pts.len() - 1 {
            seg = i;
            break;
        }
    }
    let (alat, alon) = pts[seg];
    let (blat, blon) = pts[seg + 1];
    let cos_lat = start.snap_lat.to_radians().cos();
    let dx = (blon - alon).to_radians() * cos_lat * geo::EARTH_RADIUS_M;
    let dy = (blat - alat).to_radians() * geo::EARTH_RADIUS_M;
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 0.0 {
        return None;
    }
    Some((-dy / len, dx / len))
}

fn requested_origin_from_starts(graph: &Graph, starts: &[SnapCandidate]) -> Option<(f64, f64)> {
    let first = starts.first()?;
    if first.distance_m <= 1e-9 {
        return Some((first.snap_lat, first.snap_lon));
    }
    let base = starts.iter().find(|s| s.distance_m > 1e-9)?;
    let (nx, ny) = edge_normal_at_snap(graph, base)?;
    let cos_lat = base.snap_lat.to_radians().cos();
    let k = geo::EARTH_RADIUS_M.to_radians();
    let scale_x = cos_lat * k;
    let scale_y = k;
    let to_local = |lat: f64, lon: f64| {
        (
            (lon - base.snap_lon) * scale_x,
            (lat - base.snap_lat) * scale_y,
        )
    };
    let mut best: Option<(f64, f64, f64)> = None;
    for other in starts {
        if other.edge_idx == base.edge_idx || other.distance_m <= 1e-9 {
            continue;
        }
        let Some((ox, oy)) = edge_normal_at_snap(graph, other) else {
            continue;
        };
        if (nx * oy - ny * ox).abs() < 0.1 {
            continue;
        }
        for sign in [-1.0_f64, 1.0_f64] {
            let px = nx * base.distance_m * sign;
            let py = ny * base.distance_m * sign;
            let (qx, qy) = to_local(other.snap_lat, other.snap_lon);
            let projected = ((px - qx) * ox + (py - qy) * oy).abs();
            let error = (projected - other.distance_m).abs();
            if best.is_none_or(|b| error < b.0) {
                best = Some((error, px, py));
            }
        }
    }
    let (_, px, py) = best?;
    Some((base.snap_lat + py / scale_y, base.snap_lon + px / scale_x))
}

fn augment_origin_candidates(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
) -> Vec<SnapCandidate> {
    let Some(first) = starts.first() else {
        return Vec::new();
    };
    let (query_lat, query_lon) =
        requested_origin_from_starts(graph, starts).unwrap_or((first.snap_lat, first.snap_lon));
    // Valhalla's SetOrigin sees every loki correlation candidate inside the
    // origin radius, not just the router's nearest-5m snap subset.
    let correlated = graph.snap_candidates(
        query_lat,
        query_lon,
        50.0,
        None,
        180.0,
        |e| costing.edge_allowed(graph, e),
        0,
    );
    if correlated.is_empty() {
        return starts.to_vec();
    }
    merge_origin_candidates(starts, correlated)
}

fn merge_origin_candidates(
    starts: &[SnapCandidate],
    correlated: Vec<SnapCandidate>,
) -> Vec<SnapCandidate> {
    let mut merged = starts.to_vec();
    for candidate in correlated {
        if !merged
            .iter()
            .any(|existing| existing.edge_idx == candidate.edge_idx)
        {
            merged.push(candidate);
        }
    }
    merged.sort_by(|a, b| {
        a.distance_m
            .total_cmp(&b.distance_m)
            .then_with(|| a.edge_idx.cmp(&b.edge_idx))
    });
    merged
}

fn origin_snap_score(distance_m: f64) -> f32 {
    if distance_m.is_finite() {
        let d = distance_m.max(0.0) as f32;
        d * d * 10.0
    } else {
        0.0
    }
}

fn origin_snap_penalty(distance_m: f64, min_score: f32) -> f32 {
    (origin_snap_score(distance_m) - min_score).min(14_400.0)
}

fn eligible_origin_starts(starts: Vec<SnapCandidate>) -> Vec<SnapCandidate> {
    let has_outbound = starts
        .iter()
        .any(|s| s.fraction.clamp(0.0, 1.0) < 1.0 - 1e-9);
    if has_outbound {
        starts
            .into_iter()
            .filter(|s| s.fraction.clamp(0.0, 1.0) < 1.0 - 1e-9)
            .collect()
    } else {
        starts
    }
}

fn find_route_bidir_pass(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
    relaxed: bool,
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
        relaxed,
        relaxed,
        !relaxed,
        &mut scratch,
    );
    return_scratch(scratch);
    result
}

pub fn find_route_bidir_strict(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    find_route_bidir_pass(graph, costing, starts, goals, false)
}

pub fn find_route_bidir_relaxed(
    graph: &Graph,
    costing: &CostModel,
    starts: &[SnapCandidate],
    goals: &[SnapCandidate],
) -> Result<RouteSolution, String> {
    find_route_bidir_pass(graph, costing, starts, goals, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;

    fn candidate(edge_idx: u32, fraction: f64, distance_m: f64) -> SnapCandidate {
        SnapCandidate {
            edge_idx,
            fraction,
            distance_m,
            snap_lat: 0.0,
            snap_lon: 0.0,
            snap_heading: 0.0,
        }
    }

    fn uturn_edge(from: u32, to: u32, flags: u32) -> Edge {
        Edge {
            key: 0,
            from,
            to,
            way_id: 1,
            llindex: 0,
            name_key: 0,
            ref_key: 0,
            names: Vec::new(),
            lane_count: 1,
            name_consistency: 0,
            geom_key: 1,
            speed_kph: 30,
            speed_limit_kph: 30,
            length_m: 10,
            grade_index: 0,
            road_class: 0,
            use_type: 0,
            surface: 0,
            density: 0,
            flags,
            access_forward: 1 << 9,
            access_reverse: 1 << 9,
            geom_reversed: false,
            geom_idx: 0,
            start_heading: 0.0,
            end_heading: 0.0,
            from_out_idx: 0,
            to_in_idx: 0,
        }
    }

    fn uturn_node(lat_e7: i32, lon_e7: i32, turn: [u8; 2]) -> Node {
        Node {
            key: 0,
            lat_e7,
            lon_e7,
            density: 0,
            flags: 0,
            incoming: vec![0],
            outgoing: vec![1],
            turn_matrix: turn.to_vec(),
            barrier_blocked: false,
            synthetic_split: false,
        }
    }

    fn uturn_fixture(
        parent_pruning: bool,
        child_not_thru: bool,
        turn_type: u8,
        stop_impact: u8,
    ) -> (Graph, CostModel, Scratch, FLabel, bool) {
        let mut graph = Graph::default();
        let flags = if child_not_thru {
            fmt::edge_flags::NOT_THRU
        } else {
            0
        };
        graph.edges = vec![uturn_edge(0, 1, 0), uturn_edge(1, 0, flags)];
        let turn = [turn_type | (stop_impact << 4), 0];
        graph.nodes = vec![
            uturn_node(100_000_000, 100_000_000, [0, 0]),
            uturn_node(100_000_100, 100_000_000, turn),
        ];
        graph.base_edge_count = 2;
        let costing = CostModel::new(Default::default());
        let mut scratch = Scratch::new();
        scratch.prepare(&graph);
        let parent = FLabel {
            edge: 0,
            parent: None,
            g: 10.0,
            time: 2.0,
            sortcost: 10.0,
            tc_cost: 0.0,
            hist_id: 0,
            limit_dist: 0.0,
            not_thru: true,
            not_thru_pruning: parent_pruning,
        };
        scratch.f_labels.push(parent);
        let cell = turn_cell_between(&graph, 0, 1, 1);
        let suppress = expand_fwd_successor(
            &graph,
            &costing,
            &mut scratch,
            0,
            parent,
            1,
            1,
            cell,
            false,
            true,
            &[],
            &[],
            0.0,
            0.0,
        );
        (graph, costing, scratch, parent, suppress)
    }

    #[test]
    fn destination_seed_g_uses_goal_fraction_partial_cost() {
        let mut from_node = fmt::NodeRecord::new(1, 100_000_000, 100_000_000);
        from_node.outgoing = vec![10];
        from_node.resize_turns();
        let mut to_node = fmt::NodeRecord::new(2, 100_000_100, 100_000_000);
        to_node.incoming = vec![10];
        to_node.resize_turns();
        let edge = fmt::EdgeRecord {
            key: 10,
            from: 1,
            to: 2,
            way_id: 10,
            llindex: 1,
            name_key: fmt::NONE_KEY,
            ref_key: fmt::NONE_KEY,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: 500,
            speed_kph: 30,
            speed_limit_kph: 50,
            length_m: 11,
            grade_index: fmt::FLAT_GRADE_INDEX,
            road_class: fmt::road_class::RESIDENTIAL,
            use_type: fmt::use_type::ROAD,
            surface: fmt::surface::PAVED_SMOOTH,
            density: 0,
            flags: 0,
            access_forward: (1 << 9) | 1,
            access_reverse: (1 << 9) | 1,
            geom_reversed: false,
        };
        let geometry = fmt::GeometryRecord {
            points: vec![
                fmt::Point::new(100_000_000, 100_000_000),
                fmt::Point::new(100_000_100, 100_000_000),
            ],
        };
        let records = vec![
            from_node.raw(),
            to_node.raw(),
            edge.raw(),
            geometry.raw(500),
        ];
        let graph = Graph::build(records).expect("graph");
        let costing = CostModel::new(Default::default());
        let fraction = 0.279_097_817_438_448_1_f64;
        let mut start = candidate(0, 0.0, 0.0);
        start.snap_lat = 100_000_000.0 / 1e7;
        start.snap_lon = 100_000_000.0 / 1e7;
        let mut goal = candidate(0, fraction, 0.0);
        goal.snap_lat = 100_000_030.0 / 1e7;
        goal.snap_lon = 100_000_000.0 / 1e7;
        let origin = (start.snap_lat, start.snap_lon);
        let mut scratch = Scratch::new();
        let _ = find_route_bidir_inner(
            &graph,
            &costing,
            &[start],
            &[goal],
            &[origin],
            false,
            false,
            true,
            &mut scratch,
        );
        let ec = costing.edge_cost(&graph, 0);
        let frac = fraction as f32;
        let expected_g = ((ec.cost as f32 * frac) as f64) as f32;
        assert_eq!(scratch.r_labels[0].edge, 0);
        assert!((scratch.r_labels[0].g - expected_g).abs() < 1e-4);
        assert!((scratch.r_labels[0].time - ec.time as f32 * frac).abs() < 1e-4);
    }

    #[test]
    fn origin_seeding_keeps_correlated_dead_end_edge() {
        let nearest = vec![
            candidate(444178, 1.7e-12, 0.0),
            candidate(335735, 0.0, 0.0),
            candidate(506756, 0.0, 0.0),
        ];
        let correlated = vec![
            candidate(437520, 0.99999999999827, 0.0),
            candidate(481116, 1.0, 0.0),
            candidate(196641, 0.7708, 33.0),
            candidate(781771, 0.2292, 33.0),
            candidate(671901, 0.0, 34.0),
            candidate(246024, 1.0, 34.0),
            candidate(639889, 0.0, 36.0),
        ];
        let eligible = eligible_origin_starts(merge_origin_candidates(&nearest, correlated));
        let edges: Vec<u32> = eligible.iter().map(|s| s.edge_idx).collect();
        assert_eq!(
            edges,
            vec![335735, 444178, 506756, 196641, 781771, 671901, 639889]
        );
    }

    #[test]
    fn dead_end_and_not_thru_expansion_control_uturn_suppression() {
        let (_, _, normal, _, normal_suppresses) =
            uturn_fixture(true, false, fmt::turn_type::REVERSE, 3);
        assert!(normal_suppresses);
        assert!(normal.f_labels[1].not_thru_pruning);

        let (_, _, pruned, _, pruned_suppresses) =
            uturn_fixture(true, true, fmt::turn_type::REVERSE, 3);
        assert!(!pruned_suppresses);
        assert!(pruned.f_labels[1].not_thru_pruning);

        let (_, _, open, _, open_suppresses) =
            uturn_fixture(false, true, fmt::turn_type::REVERSE, 3);
        assert!(open_suppresses);
        assert!(!open.f_labels[1].not_thru_pruning);
    }

    #[test]
    fn uturn_transition_cost_uses_reverse_turn_cell() {
        let (graph, costing, reverse, _, _) =
            uturn_fixture(true, false, fmt::turn_type::REVERSE, 3);
        let (straight_graph, _, straight, _, _) =
            uturn_fixture(true, false, fmt::turn_type::STRAIGHT, 3);
        assert!(reverse.f_labels[1].tc_cost > 0.0);
        assert!(reverse.f_labels[1].tc_cost > straight.f_labels[1].tc_cost);
        let edge_cost = costing.edge_cost(&graph, 1).cost as f32;
        assert!(
            (reverse.f_labels[1].g - (10.0 + edge_cost + reverse.f_labels[1].tc_cost)).abs() < 1e-4
        );
        assert!(costing.edge_allowed(&graph, 1));
        assert!(costing.edge_allowed(&straight_graph, 1));
    }
}
