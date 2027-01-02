// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/traverse.hpp, traversal.hpp, traversal_ring_creator.hpp,
// traversal_switch_detector.hpp, backtrack_check_si.hpp, copy_segments.hpp, append_no_dups_or_spikes.hpp.

//! The rings of the result, walked from turn to turn.

use super::enrich::{Direction, SideSorter, is_spike};
use super::{
    Cluster, Clusters, Operation, OverlayType, RingId, RingTurnInfo, SegmentId, Turn, TurnOperation, View, Visit,
    direction_code, same_point, side,
};
use crate::interrupt::is_stopped;
use crate::{Point, Ring};
use std::collections::{BTreeMap, BTreeSet};

/// `append_no_dups_or_spikes`
pub(super) fn append_no_spikes(ring: &mut Ring, p: Point) {
    append(ring, p, |a, b, p| side(a, b, p) == 0 && direction_code(a, b, p) < 1);
}

/// `append_no_collinear`
fn append_no_collinear(ring: &mut Ring, p: Point) {
    append(ring, p, |a, b, p| side(a, b, p) == 0);
}

/// Adds a point and takes away the one before it as long as that is superfluous.
fn append(ring: &mut Ring, p: Point, is_superfluous: impl Fn(Point, Point, Point) -> bool) {
    if ring.len() == 1 && same_point(ring[0], p) {
        return;
    }
    ring.push(p);
    while let [.., a, b, _] = ring[..]
        && is_superfluous(a, b, p)
    {
        ring.truncate(ring.len() - 2);
        ring.push(p);
    }
}

/// `remove_spikes_at_closure`
fn remove_spikes_at_closure(ring: &mut Ring) {
    while ring.len() >= 4 && side(ring[ring.len() - 2], ring[0], ring[1]) == 0 {
        ring.remove(0);
        ring.pop();
        ring.push(ring[0]);
    }
}

/// `traversal_switch_detector`: parts of a ring that hang together get a number, so that a walk knows where it may go over to the other
/// geometry.
mod regions {
    use super::*;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Isolation {
        #[default]
        No,
        Yes,
        Multiple,
    }

    #[derive(Default)]
    struct MergedRing {
        region: isize,
        turns: BTreeSet<usize>,
    }

    /// `region_properties`; a turn in a cluster stands under the number of the cluster, as a negative one.
    #[derive(Default)]
    struct Region {
        isolated: Isolation,
        turns: BTreeSet<isize>,
        connected: BTreeMap<isize, BTreeSet<isize>>,
    }

    type Rings = BTreeMap<RingId, MergedRing>;
    type Regions = BTreeMap<isize, Region>;

    fn is_acceptable(turn: &Turn) -> bool {
        !turn.discarded && !turn.both(Operation::Blocked)
    }

    fn is_uu_or_ii(turn: &Turn) -> bool {
        turn.both(Operation::Union) || turn.both(Operation::Intersection)
    }

    fn connects_same_region(turn: &Turn, target: Operation) -> bool {
        if !is_acceptable(turn) {
            return false;
        }
        match target {
            _ if !turn.is_clustered() => !is_uu_or_ii(turn),
            Operation::Union => turn.ops[0].zone == turn.ops[1].zone,
            _ => !turn.both(Operation::Intersection) && !turn.combination(Operation::Intersection, Operation::Union),
        }
    }

    /// `create_region`, `propagate_region`
    fn spread(rings: &mut Rings, turns: &[Turn], target: Operation, from: RingId, region: isize) {
        let mut todo = vec![from];
        while let Some(id) = todo.pop() {
            let Some(ring) = rings.get_mut(&id).filter(|ring| ring.region == 0) else {
                continue;
            };
            ring.region = region;
            for turn in ring.turns.iter().map(|&i| &turns[i]) {
                if connects_same_region(turn, target) {
                    todo.extend(turn.ops.iter().map(|op| op.seg_id.ring).filter(|&other| other != id));
                }
            }
        }
    }

    fn has_one_connection(region: &Region) -> bool {
        region.connected.len() <= 1 && region.connected.values().all(|turns| turns.len() <= 1)
    }

    /// `one_connection_to_multiple_regions`: all through the same turn
    fn has_one_turn(region: &Region) -> bool {
        let mut turns = region.connected.values();
        let first = turns.next().and_then(BTreeSet::first);
        region
            .connected
            .values()
            .all(|turns| turns.len() == 1 && turns.first() == first)
    }

    /// `isolated_multiple_connection`
    fn is_isolated_multiple(
        (id, region): (isize, &Region),
        (other_id, other): (isize, &Region),
        turns: &[Turn],
        clusters: &Clusters,
    ) -> bool {
        if other.isolated != Isolation::Multiple || region.turns.difference(&other.turns).count() != 1 {
            return false;
        }
        // `ii_turn_connects_two_regions`
        let connects = |i: usize| {
            let regions = [turns[i].ops[0].region, turns[i].ops[1].region];
            turns[i].both(Operation::Intersection) && (regions == [id, other_id] || regions == [other_id, id])
        };
        other.turns.iter().all(|&turn| match usize::try_from(turn) {
            Ok(i) => connects(i),
            Err(_) => clusters
                .get(&turn.unsigned_abs())
                .is_none_or(|cluster| cluster.turns.iter().all(|&i| connects(i))),
        })
    }

    fn has_only_isolated_children(regions: &Regions, id: isize, turns: &[Turn], clusters: &Clusters) -> bool {
        let region = &regions[&id];
        let mut first_turn = None;
        region.connected.iter().all(|(&other_id, through)| {
            let Some(other) = regions.get(&other_id) else {
                return false;
            };
            if through.len() != 1 && !is_isolated_multiple((id, region), (other_id, other), turns, clusters) {
                return false;
            }
            other.isolated != Isolation::No || *first_turn.get_or_insert(through.first()) == through.first()
        })
    }

    pub(super) fn assign(turns: &mut [Turn], clusters: &Clusters, overlay_type: OverlayType) {
        let target = overlay_type.target();
        let mut rings: Rings = BTreeMap::new();
        for (i, turn) in turns.iter().enumerate() {
            if target == Operation::Union || !turn.discarded {
                for op in &turn.ops {
                    rings.entry(op.seg_id.ring).or_default().turns.insert(i);
                }
            }
        }
        let mut region = 1;
        for id in Vec::from_iter(rings.keys().copied()) {
            if rings[&id].region == 0 {
                spread(&mut rings, turns, target, id, region);
                region += 1;
            }
        }
        for (&id, ring) in &rings {
            for &i in &ring.turns {
                if is_acceptable(&turns[i]) {
                    let ops = turns[i].ops.iter_mut().filter(|op| op.seg_id.ring == id);
                    ops.for_each(|op| op.region = ring.region);
                }
            }
        }
        // `assign_connected_regions`
        let mut regions: Regions = BTreeMap::new();
        for (i, turn) in turns.iter().enumerate() {
            let number = if turn.is_clustered() {
                -(turn.cluster as isize)
            } else {
                i as isize
            };
            let [a, b] = turn.ops.map(|op| op.region);
            for (region, other) in [(a, b), (b, a)] {
                if region != -1 {
                    let region = regions.entry(region).or_default();
                    region.turns.insert(number);
                    if a != b && other != -1 {
                        region.connected.entry(other).or_default().insert(number);
                    }
                }
            }
        }
        // `get_isolated_regions`
        for region in regions.values_mut() {
            region.isolated = match () {
                () if has_one_connection(region) => Isolation::Yes,
                () if region.connected.len() == 1 => Isolation::Multiple,
                () if has_one_turn(region) => Isolation::Yes,
                () => Isolation::No,
            };
        }
        for _ in (0..regions.len()).take_while(|_| !is_stopped()) {
            let mut is_changed = false;
            for id in Vec::from_iter(regions.keys().copied()) {
                let is_open = regions[&id].isolated == Isolation::No;
                if is_open && has_only_isolated_children(&regions, id, turns, clusters) {
                    regions.entry(id).and_modify(|region| region.isolated = Isolation::Yes);
                    is_changed = true;
                }
            }
            if !is_changed {
                break;
            }
        }
        // `assign_isolation_to_enriched`: with a geometry that is turned round, the meaning is the other one.
        let is_turned = |source: isize| overlay_type == OverlayType::Difference && source == 1;
        for turn in turns {
            let is_other = !turn.is_self()
                && !turn.is_clustered()
                && is_uu_or_ii(turn)
                && turn.ops[0].region != turn.ops[1].region;
            for op in &mut turn.ops {
                if let Some(region) = regions.get(&op.region) {
                    let is_reversed = is_other && is_turned(op.seg_id.ring.source);
                    op.isolated = !is_reversed && region.isolated == Isolation::Yes;
                }
            }
        }
    }
}

/// `traversal`, `traversal_ring_creator`
struct Traversal<'a> {
    turns: &'a mut [Turn],
    clusters: &'a Clusters,
    views: &'a [View; 2],
    target: Operation,
    is_buffer: bool,
}

/// A turn and one of its operations
type Place = (usize, usize);

/// Why a walk ended nowhere (`traverse_error_type`)
struct DeadEnd;

impl Traversal<'_> {
    fn op(&self, place: Place) -> &TurnOperation {
        &self.turns[place.0].ops[place.1]
    }

    fn set_visited(&mut self, place: Place) {
        let turn = &mut self.turns[place.0];
        if turn.ops[place.1].operation == Operation::Continue {
            for op in turn.ops.iter_mut().filter(|op| op.visit == Visit::None) {
                op.visit = Visit::Visited;
            }
        } else {
            turn.ops[place.1].visit = Visit::Visited;
        }
        if turn.is_clustered() {
            let (cluster, rank) = (turn.cluster, turn.ops[place.1].rank);
            for &i in &self.clusters[&cluster].turns {
                let ops = self.turns[i].ops.iter_mut();
                let ops = ops.filter(|op| op.visit == Visit::None && op.rank == rank);
                ops.for_each(|op| op.visit = Visit::Visited);
            }
        }
    }

    /// `select_source`: which operation goes on where the walk should.
    fn selects_source(&self, turn: &Turn, candidate: SegmentId, previous: SegmentId) -> bool {
        let switch = turn.ops[0].region != -1 && turn.ops[0].region == turn.ops[1].region;
        let is_same = if turn.is_self() {
            candidate.ring.multi == previous.ring.multi
        } else {
            candidate.ring.source == previous.ring.source
        };
        is_same != switch
    }

    /// `select_cc_operation`
    fn select_continuing(&self, turn: &Turn, start: usize) -> Option<usize> {
        let next = turn.ops.map(|op| op.following_turn());
        let is_possible = next.map(|next| {
            next.is_some_and(|i| {
                let turn = &self.turns[i];
                turn.is_clustered() || turn.has(self.target) || turn.has(Operation::Continue)
            })
        });
        let closes = [0, 1].map(|i| is_possible[i] && next[i] == Some(start));
        if closes[0] != closes[1] {
            return Some(closes[1] as usize);
        }
        if self.is_buffer && is_possible == [true; 2] {
            let is_target =
                [0, 1].map(|i| next[i].is_some_and(|next| self.turns[next].ops[i].operation == self.target));
            if is_target[0] != is_target[1] {
                return Some(is_target[1] as usize);
            }
        }
        let [a, b] = turn.ops.map(|op| op.remaining_distance);
        match is_possible {
            [false, false] => None,
            [true, true] => Some(if self.target == Operation::Union { b > a } else { b < a } as usize),
            [_, second] => Some(second as usize),
        }
    }

    /// `select_noncc_operation`
    fn select_other(&self, turn: &Turn, previous: SegmentId) -> Option<usize> {
        let mut selected = None;
        for (i, op) in turn.ops.iter().enumerate() {
            let is_open = op.operation == self.target && op.is_open();
            if is_open && (selected.is_none() || self.selects_source(turn, op.seg_id, previous)) {
                selected = Some(i);
            }
        }
        selected
    }

    /// `select_rank`
    fn select_rank(&self, sorter: &SideSorter) -> isize {
        let op = |i: usize| self.op((sorter.points[i].turn, sorter.points[i].op));
        let incoming = op(0).region;
        for (i, point) in sorter.points.iter().enumerate() {
            let out = op(i);
            if point.rank == 0
                || point.direction == Direction::From
                || out.operation != self.target && out.operation != Operation::Continue
            {
                continue;
            }
            if incoming == out.region || self.target == Operation::Intersection && !out.isolated {
                return point.rank;
            }
        }
        -1
    }

    /// `select_from_cluster`, `priority_of_turn_in_cluster`
    fn select_from_cluster(&self, sorter: &SideSorter, cluster: &Cluster, start: Place) -> Option<Place> {
        let rank = self.select_rank(sorter);
        let mut selected = (0, None);
        for point in sorter.points.iter().skip(1).take_while(|point| point.rank <= rank) {
            let place = (point.turn, point.op);
            let op = self.op(place);
            if point.rank != rank || point.direction != Direction::To || op.is_final {
                continue;
            }
            let priority = match () {
                () if (op.count_left != 0 || op.count_right == 0) && cluster.spike_count > 0 => 1,
                () if place == start => 5,
                () if place.0 == start.0 => 4,
                () if op.following_turn().is_some_and(|next| cluster.turns.contains(&next)) => 2,
                () => 3,
            };
            if priority > selected.0 {
                selected = (priority, Some(place));
            }
        }
        selected.1
    }

    /// `select_turn_from_cluster`
    fn select_turn_from_cluster(&self, at: usize, start: Place, previous: SegmentId) -> Option<Place> {
        let cluster = &self.clusters[&self.turns[at].cluster];
        let mut sorter = SideSorter::new(self.target == Operation::Union);
        for &i in cluster.turns.iter().filter(|&&i| !self.turns[i].discarded) {
            for which in 0..2 {
                sorter.add_departing(&self.turns[i], i, which, previous, i == at, self.views);
            }
        }
        if !sorter.has_origin() {
            return None;
        }
        sorter.apply(self.turns[at].point);
        if self.target == Operation::Union && cluster.open_count == 0 && cluster.spike_count > 0 {
            // `select_turn_from_spike`: leaves the way it came.
            if let Some(w) = sorter.points.windows(2).find(|w| is_spike(w)) {
                return Some((w[1].turn, w[1].op));
            }
        }
        self.select_from_cluster(&sorter, cluster, start)
    }

    /// `analyze_ii_intersection`, `analyze_ii_cluster`
    fn select_intersection(&self, at: usize, previous: SegmentId) -> Option<Place> {
        let mut sorter = SideSorter::new(false);
        let turn = &self.turns[at];
        for which in 0..2 {
            sorter.add_departing(turn, at, which, previous, true, self.views);
        }
        if !sorter.has_origin() {
            return None;
        }
        sorter.apply(turn.point);
        let rank = self.select_rank(&sorter);
        if rank <= 0 {
            return None;
        }
        let mut selected: Option<Place> = None;
        for point in sorter.points.iter().filter(|point| point.rank == rank) {
            let place = (point.turn, point.op);
            let op = self.op(place);
            let is_nearer = |s: Place| op.remaining_distance < self.op(s).remaining_distance;
            if !op.is_final && selected.is_none_or(is_nearer) {
                selected = Some(place);
            }
        }
        selected
    }

    /// `select_turn`: where the walk goes on that came to a turn. `from` is where it came from, and `previous` on what segment.
    fn select_turn(
        &self,
        start: Place,
        at: usize,
        from: Place,
        previous: SegmentId,
        is_start: bool,
        has_points: bool,
    ) -> Option<Place> {
        let turn = &self.turns[at];
        let in_start_cluster = has_points && turn.is_clustered() && self.turns[start.0].cluster == turn.cluster;
        if self.target == Operation::Intersection {
            if has_points && (at == start.0 || in_start_cluster) {
                return Some(start);
            }
            if !turn.is_clustered()
                && turn.both(Operation::Intersection)
                && let Some(place) = self.select_intersection(at, previous)
            {
                return Some(place);
            }
        } else if at == start.0 || in_start_cluster {
            let next = turn.ops[from.1].following_turn();
            if !next.is_some_and(|next| self.turns[next].cluster != turn.cluster) {
                return Some(start);
            }
        }
        if turn.is_clustered() {
            let place = self.select_turn_from_cluster(at, start, previous)?;
            return Some(if is_start && place.0 == from.0 { from } else { place });
        }
        let which = turn.ops.iter().position(|op| op.visit == Visit::Started);
        let which = which.or_else(|| match () {
            () if turn.ops.iter().all(|op| op.visit == Visit::Finished) => None,
            () if turn.both(Operation::Continue) => self.select_continuing(turn, start.0),
            () => self.select_other(turn, previous),
        });
        which.map(|which| (at, which))
    }

    /// `travel_to_next_turn`
    fn travel(&mut self, start: Place, from: Place, ring: &mut Ring, is_start: bool) -> Result<Place, DeadEnd> {
        let op = *self.op(from);
        let at = match op.next_turn {
            Some(next) => next,
            None => {
                let next = op.travels_to_turn.ok_or(DeadEnd)?;
                let other = &self.turns[from.0].ops[1 - from.1];
                // `change_index_for_self_turn`: from a turn to itself by the shorter way
                let is_shorter = self.is_buffer
                    && is_start
                    && next == start.0
                    && !self.turns[from.0].both(Operation::Union)
                    && op.seg_id.ring == other.seg_id.ring
                    && op.seg_id.segment == op.travels_to_vertex;
                let source = if is_shorter { other } else { &op };
                self.copy_segments(op.seg_id, source.travels_to_vertex, ring);
                next
            }
        };
        if self.turns[at].discarded {
            return Err(DeadEnd);
        }
        if is_start {
            self.turns[from.0].ops[from.1].visit = Visit::Started;
        }
        let place = self.select_turn(start, at, from, op.seg_id, is_start, ring.len() > 1);
        let place = place.ok_or(DeadEnd)?;
        if self.op(place).is_final || self.op(place).visit == Visit::Visited {
            return Err(DeadEnd);
        }
        append_no_collinear(ring, self.turns[place.0].point);
        self.set_visited(place);
        Ok(place)
    }

    /// `copy_segments_ring`: the points behind a segment up to the begin of another one.
    fn copy_segments(&self, seg_id: SegmentId, to: isize, out: &mut Ring) {
        let ring = self.views[seg_id.ring.source as usize].ring(seg_id.ring);
        let (n, from) = (ring.len() as isize, seg_id.segment + 1);
        let count = if from <= to { to - from + 1 } else { n - from + to + 1 };
        (from..from + count).for_each(|i| append_no_spikes(out, ring[(i % n) as usize]));
    }

    /// `traverse`
    fn walk(&mut self, start: Place) -> Result<Ring, DeadEnd> {
        let mut ring = Ring::new();
        append_no_collinear(&mut ring, self.turns[start.0].point);
        let mut at = self.travel(start, start, &mut ring, true)?;
        if at.0 == start.0 {
            self.turns[start.0].ops[start.1].visit = Visit::Finished;
            return Ok(ring);
        }
        let cluster = self.turns[start.0].cluster;
        if cluster > 0 && self.turns[at.0].cluster == cluster && self.op(at).following_turn() == Some(start.0) {
            self.turns[at.0].ops[at.1].visit = Visit::Finished;
            return Ok(ring);
        }
        for _ in (0..=2 + 2 * self.turns.len()).take_while(|_| !is_stopped()) {
            at = self.travel(start, at, &mut ring, false)?;
            if at == start {
                self.turns[start.0].ops[start.1].visit = Visit::Finished;
                return Ok(ring);
            }
        }
        Err(DeadEnd)
    }

    /// `finalize_visit_info`
    fn finalize(&mut self, info: &mut BTreeMap<RingId, RingTurnInfo>) {
        for turn in self.turns.iter_mut() {
            for i in 0..2 {
                let op = &mut turn.ops[i];
                let is_passed = matches!(op.visit, Visit::Visited | Visit::Started | Visit::Finished);
                op.is_final |= is_passed;
                if is_passed {
                    let both = op.operation == Operation::Continue;
                    for op in &turn.ops[if both { 0..2 } else { i..i + 1 }] {
                        info.entry(op.seg_id.ring).or_default().has_traversed_turn = true;
                    }
                }
            }
        }
    }
}

/// `traverse::apply`: the rings of the result, closed and with the clock, and which rings of the geometries were used for them.
pub(super) fn traverse(
    turns: &mut [Turn],
    clusters: &Clusters,
    views: &[View; 2],
    overlay_type: OverlayType,
) -> (Vec<Ring>, BTreeMap<RingId, RingTurnInfo>) {
    regions::assign(turns, clusters, overlay_type);
    let target = overlay_type.target();
    let mut traversal = Traversal {
        turns,
        clusters,
        views,
        target,
        is_buffer: overlay_type == OverlayType::Buffer,
    };
    let (mut rings, mut info) = (Vec::new(), BTreeMap::new());
    for with_clusters in [false, true] {
        for i in (0..traversal.turns.len()).take_while(|_| !is_stopped()) {
            let turn = &traversal.turns[i];
            if turn.discarded || turn.both(Operation::Blocked) || !with_clusters && turn.is_clustered() {
                continue;
            }
            // `get_operation_index`
            let is_first_shorter = turn.ops[0].remaining_distance <= turn.ops[1].remaining_distance;
            let of_continuing = (is_first_shorter == (target == Operation::Union)) as usize;
            let which = if turn.both(Operation::Continue) {
                of_continuing..of_continuing + 1
            } else {
                0..2
            };
            for which in which {
                let op = traversal.op((i, which));
                let is_good = op.operation == target || op.operation == Operation::Continue;
                if op.visit != Visit::None || !op.startable || op.is_rejected || !is_good {
                    continue;
                }
                match traversal.walk((i, which)) {
                    Ok(mut ring) => {
                        remove_spikes_at_closure(&mut ring);
                        if ring.len() >= 4 {
                            rings.push(ring);
                            traversal.finalize(&mut info);
                        }
                    }
                    Err(DeadEnd) => {
                        // `backtrack_check_self_intersections`
                        let op = &mut traversal.turns[i].ops[which];
                        (op.visit, op.is_rejected) = (Visit::Rejected, true);
                        for op in traversal.turns.iter_mut().flat_map(|turn| &mut turn.ops) {
                            if !op.is_rejected && !op.is_final {
                                op.visit = Visit::None;
                            }
                        }
                    }
                }
            }
        }
    }
    (rings, info)
}
