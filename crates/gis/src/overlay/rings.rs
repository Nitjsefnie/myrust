// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/overlay.hpp, select_rings.hpp, assign_parents.hpp, add_rings.hpp.

//! The polygons of the result, from the rings that were walked and those of the geometries that meet nothing.

use super::turns::partition_self;
use super::{Clusters, Operation, OverlayType, RingId, RingTurnInfo, Shape, Turn, equals, in_ring, range_in_geometry};
use crate::{Mbr, Point, Ring};
use std::collections::BTreeMap;

/// The source of the rings that were walked
const RESULT: isize = 2;

/// `ring_properties`
struct Properties {
    point: Point,
    area: f64,
    is_reversed: bool,
    parent: Option<(RingId, f64)>,
    children: Vec<RingId>,
}

impl Properties {
    fn area(&self) -> f64 {
        if self.is_reversed { -self.area } else { self.area }
    }
}

/// `strategy::area::cartesian`, positive for a ring against the clock
fn ring_area(ring: &[Point]) -> f64 {
    let sides = ring.windows(2).rev();
    sides.fold(0.0, |sum, w| sum + (w[1].x + w[0].x) * (w[1].y - w[0].y)) / 2.0
}

/// `get_ring_turn_info`: which rings meet another one, so that they are not in the result as they are.
pub(super) fn get_ring_turn_info(
    info: &mut BTreeMap<RingId, RingTurnInfo>,
    turns: &[Turn],
    clusters: &Clusters,
    overlay_type: OverlayType,
) {
    let is_union = overlay_type == OverlayType::Union;
    let opposite = if is_union {
        Operation::Intersection
    } else {
        Operation::Union
    };
    for turn in turns {
        if turn.discarded && (turn.method == super::Method::Start || turn.is_self()) {
            continue;
        }
        // `op.visited.finalized()`: what a walk has passed stays so.
        let can_block = is_union || !turn.ops.iter().any(|op| op.is_final);
        // `check_colocation`
        let mut is_blocked_there = None;
        for op in &turn.ops {
            let of_ring = info.entry(op.seg_id.ring).or_default();
            if !turn.is_self() && can_block {
                of_ring.has_blocked_turn = true;
                continue;
            }
            of_ring.has_blocked_turn |= is_union && turn.has(Operation::Blocked);
            if of_ring.has_traversed_turn || of_ring.has_blocked_turn {
                continue;
            }
            let has_blocked = *is_blocked_there.get_or_insert_with(|| {
                let cluster = clusters.get(&turn.cluster).filter(|_| turn.is_clustered());
                cluster.is_some_and(|cluster| cluster.turns.iter().any(|&i| turns[i].has(Operation::Blocked)))
            });
            of_ring.has_blocked_turn = has_blocked
                || op.operation == opposite
                    && can_block
                    && !turn.has_colocated_both
                    && !(turn.both(opposite) && turn.is_self());
        }
    }
}

/// `assign_visitor`: an inner ring belongs to the smallest outer ring around it.
fn assign_parents(
    selected: &mut BTreeMap<RingId, Properties>,
    ring_of: &dyn Fn(RingId) -> Ring,
    overlay_type: OverlayType,
) {
    let items: Vec<(RingId, f64)> = selected.iter().map(|(&id, p)| (id, p.area())).collect();
    let outer: Vec<RingId> = items
        .iter()
        .filter(|(_, area)| *area > 0.0)
        .map(|(id, _)| *id)
        .collect();
    if outer.len() == items.len() {
        return;
    }
    if let [outer] = outer[..]
        && overlay_type != OverlayType::Difference
    {
        let inner = items.iter().map(|(id, _)| *id).filter(|&id| id != outer).collect();
        selected.entry(outer).and_modify(|outer| outer.children = inner);
        for (&id, properties) in selected {
            properties.parent = (id != outer).then_some((outer, 0.0));
        }
        return;
    }
    let rings: Vec<Ring> = items.iter().map(|(id, _)| ring_of(*id)).collect();
    let widen = |v: f64, sign: f64| v + sign * v.abs().max(1.0) * f64::EPSILON;
    let envelope = |ring: &Ring| {
        let mut b = Mbr::default();
        ring.iter().for_each(|&p| b.add(p));
        Mbr {
            xmin: widen(b.xmin, -1.0),
            ymin: widen(b.ymin, -1.0),
            xmax: widen(b.xmax, 1.0),
            ymax: widen(b.ymax, 1.0),
        }
    };
    let envelopes: Vec<Mbr> = rings.iter().map(envelope).collect();
    partition_self(&envelopes, &mut |i, j| {
        let (outer, inner) = if items[i].1.abs() < items[j].1.abs() {
            (j, i)
        } else {
            (i, j)
        };
        let (outer_area, inner_area) = (items[outer].1, items[inner].1);
        let is_zero = |area: f64| equals(area, 0.0);
        if outer_area <= 0.0 || is_zero(outer_area) || inner_area >= 0.0 || is_zero(inner_area) {
            return;
        }
        let Some(properties) = selected.get_mut(&items[inner].0) else {
            return;
        };
        let (p, b) = (properties.point, &envelopes[outer]);
        let is_covered = b.xmin <= p.x && p.x <= b.xmax && b.ymin <= p.y && p.y <= b.ymax;
        let places = || {
            let points = std::iter::once(p).chain(rings[inner].iter().skip(1).copied());
            points.map(|p| in_ring(p, &rings[outer])).find(|&place| place != 0)
        };
        let is_nearer = properties.parent.is_none_or(|(_, area)| outer_area.abs() < area);
        if is_covered && is_nearer && places() != Some(-1) {
            properties.parent = Some((items[outer].0, outer_area.abs()));
        }
    });
    let pairs: Vec<(RingId, RingId)> = (selected.iter())
        .filter_map(|(&id, properties)| properties.parent.map(|(parent, _)| (parent, id)))
        .collect();
    for (parent, id) in pairs {
        selected.entry(parent).and_modify(|parent| parent.children.push(id));
    }
}

/// `select_rings`, `assign_parents`, `add_rings`
pub(super) fn assemble(
    a: &Shape,
    b: &Shape,
    walked: &[Ring],
    info: &BTreeMap<RingId, RingTurnInfo>,
    overlay_type: OverlayType,
) -> Vec<Vec<Ring>> {
    let shapes = [a, b];
    let mut selected: BTreeMap<RingId, Properties> = BTreeMap::new();
    for source in 0..2 {
        for (id, ring) in shapes[source]
            .rings(source as isize)
            .filter(|(_, ring)| !ring.is_empty())
        {
            let info = info.get(&id).copied().unwrap_or_default();
            if info.has_traversed_turn || info.has_blocked_turn {
                continue;
            }
            let (own, other) = (shapes[source], shapes[1 - source]);
            let points = std::iter::once(ring[0]).chain(own.points().skip(1));
            let within_other = range_in_geometry(points, other) > 0;
            let is_subtracted = overlay_type == OverlayType::Difference && source == 1;
            if within_other == (overlay_type == OverlayType::Intersection || is_subtracted) {
                let properties = Properties {
                    point: ring[0],
                    area: ring_area(ring),
                    is_reversed: is_subtracted,
                    parent: None,
                    children: Vec::new(),
                };
                selected.insert(id, properties);
            }
        }
    }
    for (multi, ring) in walked.iter().enumerate() {
        let id = RingId {
            source: RESULT,
            multi: multi as isize,
            ring: -1,
        };
        let properties = Properties {
            point: ring[0],
            area: ring_area(ring),
            is_reversed: true,
            parent: None,
            children: Vec::new(),
        };
        selected.insert(id, properties);
    }
    let ring_of = |id: RingId| match id.source {
        RESULT => walked[id.multi as usize].clone(),
        source => shapes[source as usize].ring(id).clone(),
    };
    assign_parents(&mut selected, &ring_of, overlay_type);
    let turned = |id: RingId| {
        let mut ring = ring_of(id);
        if selected[&id].is_reversed {
            ring.reverse();
        }
        ring
    };
    let mut polygons = Vec::new();
    for (&id, properties) in selected.iter().filter(|(_, properties)| properties.parent.is_none()) {
        let children = properties.children.iter().map(|&child| turned(child));
        let mut rings = vec![turned(id)];
        rings.extend(children.filter(|ring| ring.len() >= 4));
        let area: f64 = rings
            .iter()
            .map(|ring| ring_area(ring))
            .fold(0.0, |sum, area| sum + area);
        if rings.iter().map(Vec::len).sum::<usize>() >= 4 && !equals(area, 0.0) && area > 0.0 {
            polygons.push(rings);
        }
    }
    polygons
}
