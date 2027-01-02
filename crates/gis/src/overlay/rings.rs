// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/overlay.hpp, select_rings.hpp, assign_parents.hpp, add_rings.hpp.

//! The polygons of the result, from the rings that were walked and those of the geometries that meet nothing.

use super::turns::partition_self;
use super::{
    Clusters, Operation, OverlayType, RingId, RingTurnInfo, Shape, Turn, equals, in_ring, range_in_geometry, widened,
};
use crate::interrupt::is_stopped;
use crate::measure::ring_area;
use crate::{Mbr, Point, Ring};
use std::collections::BTreeMap;

/// The source of the rings that were walked
pub(super) const RESULT: isize = 2;

/// `ring_properties`
struct Properties {
    point: Point,
    area: f64,
    is_reversed: bool,
    parent: Option<(RingId, f64)>,
    children: Vec<RingId>,
    is_discarded: bool,
}

impl Properties {
    fn of(ring: &Ring, is_reversed: bool) -> Properties {
        Properties {
            point: ring[0],
            area: ring_area(ring),
            is_reversed,
            parent: None,
            children: Vec::new(),
            is_discarded: false,
        }
    }

    fn area(&self) -> f64 {
        if self.is_reversed { -self.area } else { self.area }
    }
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
    let is_buffer = overlay_type == OverlayType::Buffer;
    if outer.len() == items.len() && !is_buffer {
        return;
    }
    if let [outer] = outer[..]
        && overlay_type != OverlayType::Difference
        && !is_buffer
    {
        let inner = items.iter().map(|(id, _)| *id).filter(|&id| id != outer).collect();
        selected.entry(outer).and_modify(|outer| outer.children = inner);
        for (&id, properties) in selected {
            properties.parent = (id != outer).then_some((outer, 0.0));
        }
        return;
    }
    let rings: Vec<Ring> = items.iter().map(|(id, _)| ring_of(*id)).collect();
    let envelope = |ring: &Ring| {
        let mut bounds = Mbr::default();
        ring.iter().for_each(|&p| bounds.add(p));
        widened(&bounds, 1.0)
    };
    let envelopes: Vec<Mbr> = rings.iter().map(envelope).collect();
    partition_self(&envelopes, &mut |i, j| {
        if is_stopped() {
            return;
        }
        let (outer, inner) = if items[i].1.abs() < items[j].1.abs() {
            (j, i)
        } else {
            (i, j)
        };
        let (outer_area, inner_area) = (items[outer].1, items[inner].1);
        let is_zero = |area: f64| equals(area, 0.0);
        let fits = outer_area > 0.0 && !is_zero(outer_area) && inner_area < 0.0 && !is_zero(inner_area);
        if !fits && !is_buffer {
            return;
        }
        let Some(properties) = selected.get_mut(&items[inner].0) else {
            return;
        };
        let p = properties.point;
        let places = || {
            let points = std::iter::once(p).chain(rings[inner].iter().skip(1).copied());
            points.map(|p| in_ring(p, &rings[outer])).find(|&place| place != 0)
        };
        let is_nearer = properties.parent.is_none_or(|(_, area)| outer_area.abs() < area);
        if envelopes[outer].covers(p) && is_nearer && places() != Some(-1) {
            properties.parent = Some((items[outer].0, outer_area.abs()));
        }
    });
    if is_buffer {
        check_orientation(selected);
    }
    let pairs: Vec<(RingId, RingId)> = (selected.iter())
        .filter_map(|(&id, properties)| properties.parent.map(|(parent, _)| (parent, id)))
        .collect();
    for (parent, id) in pairs {
        selected.entry(parent).and_modify(|parent| parent.children.push(id));
    }
}

/// `assign_parents` with `check_for_orientation`: of the rings of a buffer, those within another one that run as it does do not count.
fn check_orientation(selected: &mut BTreeMap<RingId, Properties>) {
    let signs: BTreeMap<RingId, i32> = (selected.iter())
        .map(|(&id, p)| (id, if equals(p.area, 0.0) { 0 } else { p.area.signum() as i32 }))
        .collect();
    for (id, properties) in selected {
        match (signs[id], properties.parent) {
            (0, _) => properties.is_discarded = true,
            (1, Some((parent, _))) => {
                properties.is_discarded = signs[&parent] == 1;
                properties.parent = None;
            }
            (-1, None) => properties.is_reversed = true,
            _ => {}
        }
    }
}

/// `buffered_piece_collection::assign`: the rings by where they come from and their number
pub(super) fn assemble_buffer(rings: BTreeMap<(isize, usize), Ring>) -> Vec<Vec<Ring>> {
    let id = |(source, i): (isize, usize)| RingId {
        source,
        multi: i as isize,
        ring: -1,
    };
    let mut selected = (rings.iter())
        .map(|(&key, ring)| (id(key), Properties::of(ring, false)))
        .collect();
    let ring_of = |id: RingId| rings[&(id.source, id.multi as usize)].clone();
    assign_parents(&mut selected, &ring_of, OverlayType::Buffer);
    add_rings(&selected, &ring_of)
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
                selected.insert(id, Properties::of(ring, is_subtracted));
            }
        }
    }
    for (multi, ring) in walked.iter().enumerate() {
        let id = RingId {
            source: RESULT,
            multi: multi as isize,
            ring: -1,
        };
        selected.insert(id, Properties::of(ring, true));
    }
    let ring_of = |id: RingId| match id.source {
        RESULT => walked[id.multi as usize].clone(),
        source => shapes[source as usize].ring(id).clone(),
    };
    assign_parents(&mut selected, &ring_of, overlay_type);
    add_rings(&selected, &ring_of)
}

fn add_rings(selected: &BTreeMap<RingId, Properties>, ring_of: &dyn Fn(RingId) -> Ring) -> Vec<Vec<Ring>> {
    let turned = |id: RingId| {
        let mut ring = ring_of(id);
        if selected[&id].is_reversed {
            ring.reverse();
        }
        ring
    };
    let mut polygons = Vec::new();
    let is_outer = |p: &Properties| p.parent.is_none() && !p.is_discarded;
    for (&id, properties) in selected.iter().filter(|(_, p)| is_outer(p)) {
        let children = properties.children.iter().filter(|child| !selected[child].is_discarded);
        let children = children.map(|&child| turned(child));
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
