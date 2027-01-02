// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/enrich_intersection_points.hpp, get_clusters.hpp,
// handle_colocations.hpp, colocate_clusters.hpp, discard_duplicate_turns.hpp, handle_self_turns.hpp, less_by_segment_ratio.hpp, sort_by_side.hpp.

//! Which turns count, which of them lie at one place, and which one follows on each ring.

use super::{
    Cluster, Clusters, Method, Operation, OverlayType, RingId, SegmentId, Shape, Turn, TurnOperation, View,
    direction_code, equals_by, segment_distance, segment_point, side, sort,
};
use crate::Point;
use crate::interrupt::is_stopped;
use std::collections::{BTreeMap, BTreeSet};

/// `approximately_equals`
fn nearly_same(p: Point, q: Point) -> bool {
    let factor = 100.0 * p.x.abs().max(q.x.abs()).max(p.y.abs()).max(q.y.abs()).max(1.0);
    equals_by(p.x, q.x, factor) && equals_by(p.y, q.y, factor)
}

/// `get_clusters`, `assign_cluster_ids`
fn get_clusters(turns: &mut [Turn]) -> Clusters {
    let numbered = turns.iter().enumerate().filter(|(_, turn)| !turn.discarded);
    let mut points: Vec<(usize, Point)> = numbered.map(|(i, turn)| (i, turn.point)).collect();
    sort(&mut points, &mut |a, b| a.1.y > b.1.y);
    let mut found: Vec<(Point, BTreeSet<usize>)> = Vec::new();
    for (n, &(i, p)) in points.iter().enumerate().take_while(|_| !is_stopped()) {
        for &(j, q) in points[n + 1..].iter().take_while(|(_, q)| p.y - q.y <= 0.01) {
            if nearly_same(p, q) {
                let at = found.iter().position(|(point, _)| nearly_same(*point, p));
                let at = at.unwrap_or_else(|| {
                    found.push((p, BTreeSet::new()));
                    found.len() - 1
                });
                found[at].1.extend([i, j]);
            }
        }
    }
    let cluster = |(_, turns)| Cluster {
        turns,
        ..Cluster::default()
    };
    let clusters: Clusters = (1..).zip(found.into_iter().map(cluster)).collect();
    for (&number, cluster) in &clusters {
        cluster.turns.iter().for_each(|&i| turns[i].cluster = number);
    }
    clusters
}

/// `handle_colocations`
pub(super) fn find_clusters(turns: &mut [Turn], overlay_type: OverlayType) -> Clusters {
    let mut clusters = get_clusters(turns);
    set_colocations(turns, &clusters, overlay_type.target());
    // The second geometry of a difference is turned round, and then Boost finds none.
    if overlay_type == OverlayType::Intersection {
        discard_interior_exterior_turns(turns, &mut clusters);
    }
    clusters
}

/// `set_colocation`
fn set_colocations(turns: &mut [Turn], clusters: &Clusters, target: Operation) {
    for cluster in clusters.values() {
        if cluster.turns.iter().any(|&i| turns[i].both(target)) {
            cluster.turns.iter().for_each(|&i| turns[i].has_colocated_both = true);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Direction {
    From,
    To,
}

/// `ranked_point`: a segment that comes to a place or goes from it.
#[derive(Clone, Copy, Debug)]
pub(super) struct RankedPoint {
    point: Point,
    pub rank: isize,
    zone: isize,
    pub turn: usize,
    pub op: usize,
    pub direction: Direction,
    count_left: usize,
    count_right: usize,
    seg_id: SegmentId,
}

/// `side_sorter`: the segments at one place, in the order in which they lie round it.
pub(super) struct SideSorter {
    pub points: Vec<RankedPoint>,
    origin: Point,
    origin_count: usize,
    origin_distance: isize,
    /// `side_compare`: the larger side first
    is_descending: bool,
}

impl SideSorter {
    pub(super) fn new(is_descending: bool) -> SideSorter {
        SideSorter {
            points: Vec::new(),
            origin: Point::default(),
            origin_count: 0,
            origin_distance: 0,
            is_descending,
        }
    }

    pub(super) fn has_origin(&self) -> bool {
        self.origin_count > 0
    }

    /// Both segments of an operation; what it gives is where the first one comes from.
    fn add(&mut self, turn: &Turn, index: usize, which: usize, views: &[View; 2]) -> Point {
        let op = &turn.ops[which];
        let point = |offset| segment_point(views, op.seg_id, offset);
        let (mut from, mut offset) = (point(0), 0);
        while nearly_same(from, turn.point) && offset > -10 {
            offset -= 1;
            from = point(offset);
        }
        let (mut to, mut offset) = (point(if op.fraction.is_one() { 2 } else { 1 }), 0);
        while nearly_same(to, turn.point) && offset < 10 {
            offset += 1;
            to = point(offset);
        }
        for (point, direction) in [(from, Direction::From), (to, Direction::To)] {
            self.points.push(RankedPoint {
                point,
                rank: 0,
                zone: -1,
                turn: index,
                op: which,
                direction,
                count_left: 0,
                count_right: 0,
                seg_id: op.seg_id,
            });
        }
        from
    }

    /// `add` with the segment on which the traversal came
    pub(super) fn add_departing(
        &mut self,
        turn: &Turn,
        index: usize,
        which: usize,
        departure: SegmentId,
        is_departure: bool,
        views: &[View; 2],
    ) {
        let origin = self.add(turn, index, which, views);
        let seg_id = turn.ops[which].seg_id;
        if is_departure && seg_id.ring == departure.ring {
            let distance = segment_distance(views, departure, seg_id);
            if self.origin_count == 0 || distance < self.origin_distance {
                (self.origin, self.origin_distance) = (origin, distance);
            }
            self.origin_count += 1;
        }
    }

    /// `less_by_side`
    fn less(&self, turn_point: Point, a: &RankedPoint, b: &RankedPoint, on_same: bool) -> bool {
        let less_by_index = || on_same && (a.direction, a.turn, a.seg_id) < (b.direction, b.turn, b.seg_id);
        let compare = |a: i32, b: i32| if self.is_descending { a > b } else { a < b };
        let side_of = |p: Point| side(self.origin, turn_point, p);
        let code = |p: Point| direction_code(self.origin, turn_point, p);
        let (side_a, side_b) = (side_of(a.point), side_of(b.point));
        if side_a == 0 && side_b == 0 {
            let (code_a, code_b) = (code(a.point), code(b.point));
            return if code_a != code_b {
                code_a < code_b
            } else {
                less_by_index()
            };
        }
        if side_a == 0 && code(a.point) == -1 {
            return true;
        }
        if side_b == 0 && code(b.point) == -1 {
            return false;
        }
        if side_a != side_b {
            return compare(side_a, side_b);
        }
        let b_of_a = side(turn_point, a.point, b.point);
        let a_of_b = side(turn_point, b.point, a.point);
        if b_of_a == 0 || b_of_a != -a_of_b {
            return less_by_index();
        }
        compare(a_of_b, b_of_a)
    }

    pub(super) fn apply(&mut self, turn_point: Point) {
        let mut points = std::mem::take(&mut self.points);
        sort(&mut points, &mut |a, b| self.less(turn_point, a, b, true));
        let mut rank = 0;
        for i in 0..points.len() {
            if i > 0 && self.less(turn_point, &points[i - 1], &points[i], false) {
                rank += 1;
            }
            points[i].rank = rank;
        }
        self.points = points;
    }

    /// `find_open`: of how many polygons the space left and right of each segment is a part.
    fn find_open(&mut self, overlay_type: OverlayType) {
        // `find_open_by_piece_index`, `find_open_by_source_index`
        let of = |p: &RankedPoint| match overlay_type {
            OverlayType::Buffer => p.seg_id.piece,
            _ => p.seg_id.ring.source as usize,
        };
        let mut handled = BTreeSet::new();
        for start in 0..self.points.len() {
            if self.points[start].direction == Direction::From && handled.insert(of(&self.points[start])) {
                self.find_polygons(start, of);
            }
        }
    }

    /// `find_polygons_for_source`
    fn find_polygons(&mut self, start: usize, of: impl Fn(&RankedPoint) -> usize) {
        let source = of(&self.points[start]);
        let mut in_polygon = true;
        let mut last_from = self.points[start].rank;
        let mut previous = last_from;
        let n = self.points.len();
        for index in (start + 1..=start + n).map(|i| i % n) {
            let point = self.points[index];
            if of(&point) != source {
                continue;
            }
            if point.rank != previous && !in_polygon {
                self.count(last_from, previous - 1, |p| &mut p.count_left);
                self.count(last_from + 1, previous, |p| &mut p.count_right);
            }
            in_polygon = point.direction == Direction::From;
            if in_polygon {
                last_from = point.rank;
            }
            previous = point.rank;
        }
    }

    /// `assign_ranks`
    fn count(&mut self, min: isize, max: isize, what: fn(&mut RankedPoint) -> &mut usize) {
        for point in &mut self.points {
            let is_from_min = point.rank >= min;
            let is_to_max = point.rank <= max;
            if if max >= min {
                is_from_min && is_to_max
            } else {
                is_from_min || is_to_max
            } {
                *what(point) += 1;
            }
        }
    }

    /// `assign_zones`, `open_count`: the spaces between the segments that are not of the result.
    fn assign_zones(&mut self, target: Operation) -> usize {
        let includes = |p: &RankedPoint| {
            p.direction == Direction::To
                && match target {
                    Operation::Union => p.count_left == 0 && p.count_right > 0,
                    _ => p.count_left < 2 && p.count_right >= 2,
                }
        };
        let (mut start_rank, mut start, mut max_rank) = (self.points.len() as isize + 1, 0, 0);
        for (i, point) in self.points.iter().enumerate() {
            max_rank = max_rank.max(point.rank);
            if includes(point) {
                start_rank = point.rank + 1;
            }
            if point.rank == start_rank && start == 0 {
                start = i;
            }
        }
        let (mut zone, mut last_rank, mut next_zone) = (0, 0, max_rank + 1);
        let n = self.points.len();
        for index in (start..start + n).map(|i| i % n) {
            let point = &mut self.points[index];
            if point.rank != last_rank {
                if point.rank == next_zone {
                    zone += 1;
                    next_zone = max_rank + 1;
                }
                if includes(point) {
                    next_zone = if point.rank < max_rank { point.rank + 1 } else { 0 };
                }
                last_rank = point.rank;
            }
            point.zone = zone;
        }
        let (mut open, mut last_rank) = (0, 0);
        for point in self.points.iter().filter(|p| includes(p)) {
            if point.rank > last_rank {
                open += 1;
                last_rank = point.rank;
            }
        }
        open
    }
}

/// `gather_cluster_properties`
pub(super) fn gather_cluster_properties(
    turns: &mut [Turn],
    clusters: &mut Clusters,
    views: &[View; 2],
    overlay_type: OverlayType,
) {
    let target = overlay_type.target();
    for cluster in clusters.values_mut().take_while(|_| !is_stopped()) {
        let Some(&first) = cluster.turns.first() else {
            continue;
        };
        let mut sorter = SideSorter::new(false);
        for &i in &cluster.turns {
            for which in 0..2 {
                let from = sorter.add(&turns[i], i, which, views);
                if sorter.origin_count == 0 {
                    (sorter.origin, sorter.origin_count) = (from, 1);
                }
            }
        }
        sorter.apply(turns[first].point);
        sorter.find_open(overlay_type);
        cluster.open_count = sorter.assign_zones(target);
        cluster.spike_count = sorter.points.windows(2).filter(|w| is_spike(w)).count();
        for point in &sorter.points {
            let is_self = turns[point.turn].is_self();
            let op = &mut turns[point.turn].ops[point.op];
            if target == Operation::Union && cluster.open_count == 0 {
                op.startable = false;
            }
            if point.direction == Direction::From {
                continue;
            }
            (op.count_left, op.count_right) = (point.count_left, point.count_right);
            (op.rank, op.zone) = (point.rank, point.zone);
            if overlay_type == OverlayType::Difference && is_self {
                continue;
            }
            let is_good = if target == Operation::Union {
                point.count_left == 0
            } else {
                point.count_right == 2
            };
            op.startable &= is_good;
        }
    }
}

/// Of two neighbours at a place: the line goes back on itself.
pub(super) fn is_spike(w: &[RankedPoint]) -> bool {
    w[0].rank == w[1].rank && w[0].direction == Direction::From && w[1].direction == Direction::To
}

/// `discard_duplicate_turns`
fn discard_duplicate_turns(turns: &mut [Turn], views: &[View; 2]) {
    // Without the source, as Boost has it
    let key = |op: &TurnOperation| (op.seg_id.ring.multi, op.seg_id.ring.ring);
    let is_consecutive = |a: SegmentId, b: SegmentId| a.ring == b.ring && segment_distance(views, a, b) <= 1;
    let mut starts: BTreeMap<(isize, isize), BTreeSet<usize>> = BTreeMap::new();
    for (i, turn) in turns
        .iter()
        .enumerate()
        .filter(|(_, turn)| turn.method == Method::Start)
    {
        turn.ops.iter().for_each(|op| {
            starts.entry(key(op)).or_default().insert(i);
        });
    }
    let corresponds = |turn: &Turn, start: &Turn| {
        let pairs = [(0, 0), (0, 1), (1, 0), (1, 1)];
        let fits = |&(i, j): &(usize, usize)| {
            key(&turn.ops[i]) == key(&start.ops[j])
                && is_consecutive(turn.ops[i].seg_id, start.ops[j].seg_id)
                && is_consecutive(turn.ops[1 - i].seg_id, start.ops[1 - j].seg_id)
        };
        pairs.iter().filter(|pair| fits(pair)).count() == 2
    };
    for i in 0..turns.len() {
        let turn = turns[i];
        if starts.is_empty() || matches!(turn.method, Method::Crosses | Method::Start) {
            continue;
        }
        for start in turn.ops.iter().filter_map(|op| starts.get(&key(op))).flatten() {
            if turns[*start].cluster == turn.cluster && corresponds(&turn, &turns[*start]) {
                turns[if turn.method == Method::Touch { i } else { *start }].discarded = true;
            }
        }
    }
    let of = |turns: &[Turn], method: Method| -> Vec<usize> {
        (0..turns.len()).filter(|&i| turns[i].method == method).collect()
    };
    let touches = of(turns, Method::Touch);
    for i in of(turns, Method::TouchInterior)
        .into_iter()
        .take_while(|_| !is_stopped())
    {
        for &t in &touches {
            let (ops, others) = (turns[i].ops, turns[t].ops);
            let common = [0, 1].map(|k| ops[k].seg_id == others[k].seg_id);
            if common[0] != common[1] {
                let other = common[0] as usize;
                if is_consecutive(others[other].seg_id, ops[other].seg_id) {
                    turns[i].discarded = true;
                }
            }
        }
    }
}

/// `discard_closed_turns`, `discard_open_turns`: turns of a geometry with itself that the other geometry covers, or does not.
fn discard_self_turns(turns: &mut [Turn], clusters: &Clusters, shapes: [&Shape; 2], overlay_type: OverlayType) {
    // `check_within`
    let is_within = |turn: &Turn| {
        let of_first = turn.ops[0].seg_id.ring.source == 0;
        match overlay_type {
            OverlayType::Difference if of_first => shapes[1].locate(turn.point) < 0,
            _ => shapes[of_first as usize].locate(turn.point) > 0,
        }
    };
    if overlay_type == OverlayType::Union {
        let of_self = turns.iter_mut().filter(|turn| turn.is_self());
        for turn in of_self.take_while(|_| !is_stopped()) {
            turn.discarded = turn.discarded || is_within(turn);
        }
        return;
    }
    for cluster in clusters.values() {
        if is_stopped() {
            return;
        }
        let is_self = cluster.turns.iter().all(|&i| turns[i].is_self());
        if let Some(&first) = cluster.turns.first()
            && is_self
            && !is_within(&turns[first])
        {
            cluster.turns.iter().for_each(|&i| turns[i].discarded = true);
        }
    }
    let left = turns.iter_mut().filter(|turn| !turn.discarded && turn.is_self());
    for turn in left.take_while(|_| !is_stopped()) {
        if !is_within(turn) {
            turn.ops.iter_mut().for_each(|op| op.startable = false);
        }
    }
}

/// `less_by_segment_ratio`: the order of turns on a ring; each is a number and which of its operations is meant.
fn less_by_segment_ratio(turns: &[Turn], views: &[View; 2], a: (usize, usize), b: (usize, usize)) -> bool {
    let (left, right) = (&turns[a.0], &turns[b.0]);
    let (op_a, op_b) = (&left.ops[a.1], &right.ops[b.1]);
    if op_a.seg_id != op_b.seg_id {
        return op_a.seg_id < op_b.seg_id;
    }
    if !op_a.fraction.is_equal(op_b.fraction) {
        return op_a.fraction.is_less(op_b.fraction);
    }
    if left.method == Method::Crosses && right.method == Method::Crosses {
        // `consider_relative_order`
        let segment = |id: SegmentId| (segment_point(views, id, 0), segment_point(views, id, 1));
        let (p, r, s) = (
            segment(op_a.seg_id),
            segment(left.ops[1 - a.1].seg_id),
            segment(right.ops[1 - b.1].seg_id),
        );
        let (r_of_p, s_of_p) = (side(p.0, p.1, r.1), side(p.0, p.1, s.1));
        if r_of_p != s_of_p {
            return r_of_p < s_of_p;
        }
        let (s_of_r, r_of_s) = (side(r.0, r.1, s.1), side(s.0, s.1, r.1));
        if r_of_s != s_of_r {
            return r_of_s < s_of_r;
        }
        return a.0 < b.0;
    }
    for operation in [Operation::Blocked, Operation::Union] {
        if left.both(operation) != right.both(operation) {
            return left.both(operation);
        }
    }
    a.0 < b.0
}

/// `enrich_assign`: to which turn a ring leads from each.
fn assign_next(turns: &mut [Turn], list: &[(usize, usize)]) {
    let n = list.len();
    for (index, &(i, which)) in list.iter().enumerate() {
        let (turn, op) = (&turns[i], &turns[i].ops[which]);
        let mut next = (index + 1) % n;
        let seg_id = |next: usize| turns[list[next].0].ops[list[next].1].seg_id;
        if list[next].0 == i && op.seg_id == seg_id(next) {
            next = (next + 1) % n;
        }
        while turn.is_clustered()
            && turn.cluster == turns[list[next].0].cluster
            && op.seg_id == seg_id(next)
            && list[next].0 != i
        {
            next = (next + 1) % n;
        }
        let next_op = &turns[list[next].0].ops[list[next].1];
        let is_on_segment = op.seg_id.segment == next_op.seg_id.segment && op.fraction.is_less(next_op.fraction);
        let vertex = next_op.seg_id.segment;
        let op = &mut turns[i].ops[which];
        op.travels_to_turn = Some(list[next].0);
        op.travels_to_vertex = vertex;
        if is_on_segment {
            op.next_turn = Some(list[next].0);
        }
    }
}

/// `calculate_remaining_distance`
fn calculate_remaining_distance(turns: &mut [Turn]) {
    for i in 0..turns.len() {
        let turn = turns[i];
        if turn.ops.iter().any(|op| op.remaining_distance != 0.0) {
            continue;
        }
        if let [Some(a), Some(b)] = turn.ops.map(|op| op.following_turn())
            && a != b
        {
            for (which, to) in [a, b].into_iter().enumerate() {
                let (dx, dy) = (turn.point.x - turns[to].point.x, turn.point.y - turns[to].point.y);
                turns[i].ops[which].remaining_distance = dx * dx + dy * dy;
            }
        }
    }
}

/// `enrich_intersection_points` of two geometries
pub(super) fn enrich(
    turns: &mut [Turn],
    views: &[View; 2],
    shapes: [&Shape; 2],
    overlay_type: OverlayType,
) -> Clusters {
    let mut clusters = find_clusters(turns, overlay_type);
    if is_stopped() {
        return clusters;
    }
    gather_cluster_properties(turns, &mut clusters, views, overlay_type);
    enrich_turns(turns, &mut clusters, views, Some(shapes), overlay_type);
    clusters
}

/// `enrich_intersection_points`, when the clusters are known. Without `shapes` there are no turns of a geometry with itself.
pub(super) fn enrich_turns(
    turns: &mut [Turn],
    clusters: &mut Clusters,
    views: &[View; 2],
    shapes: Option<[&Shape; 2]>,
    overlay_type: OverlayType,
) {
    let target = overlay_type.target();
    let opposite = if target == Operation::Union {
        Operation::Intersection
    } else {
        Operation::Union
    };
    discard_duplicate_turns(turns, views);
    let mut has_cc = false;
    for turn in turns.iter_mut() {
        if turn.both(Operation::None)
            || turn.both(opposite)
            || turn.both(Operation::Blocked)
            || shapes.is_some() && turn.is_self() && !turn.is_clustered() && !turn.both(target)
        {
            turn.discarded = true;
            turn.cluster = 0;
            continue;
        }
        has_cc |= !turn.discarded && turn.both(Operation::Continue);
    }
    if let Some(shapes) = shapes {
        discard_self_turns(turns, clusters, shapes, overlay_type);
    }
    if is_stopped() {
        return;
    }
    // `create_map`
    let mut on_rings: BTreeMap<RingId, Vec<(usize, usize)>> = BTreeMap::new();
    for (i, turn) in turns.iter().enumerate().filter(|(_, turn)| !turn.discarded) {
        for (which, op) in turn.ops.iter().enumerate() {
            on_rings.entry(op.seg_id.ring).or_default().push((i, which));
        }
    }
    for list in on_rings.values_mut().take_while(|_| !is_stopped()) {
        sort(list, &mut |&a, &b| less_by_segment_ratio(turns, views, a, b));
    }
    // `cleanup_clusters`, `colocate_clusters`
    clusters.retain(|_, cluster| {
        cluster.turns.retain(|&i| !turns[i].discarded);
        if cluster.turns.len() == 1 {
            cluster.turns.iter().for_each(|&i| turns[i].cluster = 0);
        }
        cluster.turns.len() != 1
    });
    for cluster in clusters.values().filter(|cluster| cluster.turns.len() > 1) {
        let n = cluster.turns.len() as f64;
        let sum = |of: fn(Point) -> f64| {
            cluster
                .turns
                .iter()
                .map(|&i| of(turns[i].point))
                .fold(0.0, |a, b| a + b)
        };
        let centre = Point::new(sum(|p| p.x) / n, sum(|p| p.y) / n);
        cluster.turns.iter().for_each(|&i| turns[i].point = centre);
    }
    for list in on_rings.values() {
        assign_next(turns, list);
    }
    if has_cc {
        calculate_remaining_distance(turns);
    }
}

/// `discard_interior_exterior_turns`: where a hole touches the outer ring and the other geometry passes there, only the turn of the outer ring
/// counts.
fn discard_interior_exterior_turns(turns: &mut [Turn], clusters: &mut Clusters) {
    for cluster in clusters.values_mut() {
        let mut removed = BTreeSet::new();
        for &i in &cluster.turns {
            let turn = turns[i];
            if !turn.both(Operation::Union) && !turn.combination(Operation::Union, Operation::Blocked) {
                continue;
            }
            for &k in cluster.turns.iter().filter(|&&k| k != i) {
                // `is_ie_turn`
                let is_ie = |a: usize| {
                    let (outer, other) = (turn.ops[a].seg_id.ring, turn.ops[1 - a].seg_id.ring);
                    let (inner, other_inner) = (turns[k].ops[a].seg_id.ring, turns[k].ops[1 - a].seg_id.ring);
                    outer.source != other.source
                        && outer.multi == inner.multi
                        && (other.multi, other.ring) == (other_inner.multi, other_inner.ring)
                        && outer.ring == -1
                        && inner.ring >= 0
                };
                if is_ie(0) || is_ie(1) {
                    (turns[k].discarded, turns[k].cluster) = (true, 0);
                    removed.insert(k);
                }
            }
        }
        cluster.turns.retain(|i| !removed.contains(i));
    }
}
