// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/relate/areal_areal.hpp, turns.hpp, follow_helpers.hpp,
// algorithms/detail/equals/implementation.hpp, collect_vectors.hpp.

//! How two areas lie to each other, told by the turns of their rings.

use super::turns::{Policy, get_turns};
use super::{Operation, RingId, Shape, Turn, View, equals, same_point, sort};
use crate::measure::polygon_area;
use crate::relate::{At, Matrix};
use crate::{Point, Ring};
use std::collections::{BTreeMap, BTreeSet};

/// What a part of the first area has in common with one of the second
pub(crate) type Cell = (At, At);

/// The matrix, seen from one of the two areas
pub(super) struct Seen<'a> {
    matrix: &'a mut Matrix,
    is_second: bool,
}

pub(super) fn seen_from(which: usize, matrix: &mut Matrix) -> Seen<'_> {
    Seen {
        matrix,
        is_second: which == 1,
    }
}

impl Seen<'_> {
    pub(super) fn set(&mut self, own: At, other: At, dimension: u8) {
        let (first, second) = if self.is_second { (other, own) } else { (own, other) };
        self.matrix.set(first, second, dimension);
    }

    /// `may_update`
    fn is_open(&self, (own, other): Cell, asked: &[Cell]) -> bool {
        let (first, second) = if self.is_second { (other, own) } else { (own, other) };
        asked.contains(&(first, second)) && self.matrix.get(first, second).is_none()
    }

    /// `update_enter`: something of its border lies within the other area.
    fn enters(&mut self) {
        self.set(At::Interior, At::Interior, 2);
        self.set(At::Boundary, At::Interior, 1);
        self.set(At::Exterior, At::Interior, 2);
    }

    /// `update_exit`
    fn leaves(&mut self) {
        self.set(At::Interior, At::Exterior, 2);
        self.set(At::Boundary, At::Exterior, 1);
    }

    /// `interrupt_policy_areal_areal`
    fn meets(&mut self, operation: Operation) {
        match operation {
            Operation::Union | Operation::Intersection => self.set(At::Boundary, At::Boundary, 0),
            Operation::Continue => {
                self.set(At::Boundary, At::Boundary, 1);
                self.set(At::Interior, At::Interior, 2);
            }
            Operation::Blocked => {
                self.set(At::Boundary, At::Boundary, 1);
                self.set(At::Interior, At::Exterior, 2);
            }
            Operation::None => {}
        }
    }
}

/// `less_op_areal_areal`
fn is_less_operation(a: &Turn, b: &Turn, which: usize) -> bool {
    let order = |operation: Operation, union_first: bool| match operation {
        Operation::None => 0,
        Operation::Union => 2 - union_first as i32,
        Operation::Intersection => 1 + union_first as i32,
        Operation::Blocked => 3,
        Operation::Continue => 4,
    };
    let (op_a, op_b) = (a.ops[which].operation, b.ops[which].operation);
    let (ring_a, ring_b) = (a.ops[1 - which].seg_id.ring, b.ops[1 - which].seg_id.ring);
    if ring_a.multi != ring_b.multi || ring_a.ring == ring_b.ring {
        return order(op_a, true) < order(op_b, true);
    }
    match (op_a, op_b) {
        (Operation::Union, _) if ring_a.ring == -1 => false,
        (Operation::Intersection, _) if ring_a.ring == -1 => true,
        (_, Operation::Union) if ring_a.ring != -1 && ring_b.ring == -1 => true,
        (_, Operation::Intersection) if ring_a.ring != -1 && ring_b.ring == -1 => false,
        _ => order(op_a, false) < order(op_b, false),
    }
}

/// `relate::turns::less`, with what tells turns at one place apart
pub(super) fn is_less(a: &Turn, b: &Turn, which: usize, is_less_here: impl Fn(&Turn, &Turn) -> bool) -> bool {
    let (op_a, op_b) = (&a.ops[which], &b.ops[which]);
    if op_a.seg_id != op_b.seg_id {
        return op_a.seg_id < op_b.seg_id;
    }
    if op_a.fraction.is_equal(op_b.fraction) && same_point(a.point, b.point) {
        return is_less_here(a, b);
    }
    op_a.fraction.is_less(op_b.fraction)
}

/// `turn_on_the_same_ip`
pub(super) fn is_same_place(previous: &Turn, turn: &Turn, which: usize) -> bool {
    let (before, op) = (&previous.ops[which], &turn.ops[which]);
    let (from, to) = (before.seg_id.segment, op.seg_id.segment);
    before.seg_id.ring == op.seg_id.ring
        && (from == to || op.fraction.is_zero() && from + 1 == to)
        && same_point(previous.point, turn.point)
}

/// `turns_analyser`: an operation counts if the next turn at the same place does not take it back.
fn analyse_turns(turns: &[Turn], which: usize, seen: &mut Seen) {
    let (mut leaves, mut enters) = (false, false);
    let mut previous: Option<&Turn> = None;
    for turn in turns {
        let operation = turn.ops[which].operation;
        if operation == Operation::None {
            continue;
        }
        if let Some(previous) = previous {
            let is_apart = !is_same_place(previous, turn, which);
            if leaves && is_apart {
                seen.leaves();
            }
            if enters && is_apart {
                seen.enters();
            }
            leaves &= !is_apart && operation == Operation::Union;
            enters &= !is_apart && operation == Operation::Intersection;
        }
        leaves |= operation == Operation::Union;
        enters |= operation == Operation::Intersection && turn.ops[1 - which].operation != Operation::Intersection;
        previous = Some(turn);
    }
    if leaves {
        seen.leaves();
    }
    if enters {
        seen.enters();
    }
}

/// `uncertain_rings_analyser`, for the polygons that have turns: the rings without one, and those whose last turn says the same of both areas.
/// Such a turn is not looked at any more once all that is asked of the exteriors is known, even if a cell of the interiors is still open.
fn analyse_rings(turns: &[Turn], which: usize, area: &Shape, other: &Shape, asked: &[Cell], seen: &mut Seen) {
    let last_turns: BTreeMap<RingId, &Turn> = turns.iter().map(|turn| (turn.ops[which].seg_id.ring, turn)).collect();
    let met: BTreeSet<isize> = last_turns.keys().map(|id| id.multi).collect();
    for (id, ring) in area.rings(which as isize).filter(|(id, _)| met.contains(&id.multi)) {
        if let Some(last) = last_turns.get(&id) {
            let of_exterior = [
                (At::Interior, At::Exterior),
                (At::Boundary, At::Exterior),
                (At::Boundary, At::Interior),
                (At::Exterior, At::Interior),
            ];
            if !of_exterior.iter().any(|&cell| seen.is_open(cell, asked)) {
                continue;
            }
            if last.both(Operation::Intersection) {
                seen.enters();
            } else if last.both(Operation::Union) {
                seen.leaves();
            }
        } else if let Some(&p) = ring.first() {
            if other.locate(p) > 0 {
                seen.enters();
            } else {
                seen.leaves();
            }
        }
    }
}

/// `no_turns_aa_pred`: a polygon that meets the other area nowhere
fn analyse_apart(rings: &[Ring], other: &Shape, seen: &mut Seen) {
    let mut firsts = rings
        .iter()
        .enumerate()
        .filter_map(|(i, ring)| Some((i, ring.first()?)));
    let Some((0, &first)) = firsts.next() else {
        return;
    };
    let mut holes = firsts.map(|(_, &p)| other.locate(p));
    if other.locate(first) > 0 {
        seen.enters();
        if holes.any(|place| place < 0) {
            seen.leaves();
        }
    } else {
        seen.leaves();
        if holes.any(|place| place > 0) {
            seen.enters();
        }
    }
}

/// `relate::areal_areal`. `asked` are the cells that the mask looks at; the others are not whole. Boost stops where its mask is decided, which
/// changes no answer: a cell only ever grows.
pub(crate) fn relate_areas(a: &Shape, b: &Shape, asked: &[Cell]) -> Matrix {
    let mut matrix = Matrix::default();
    matrix.set(At::Exterior, At::Exterior, 2);
    let views = [View::of(a, true), View::of(b, true)];
    let mut turns = get_turns(&views, Policy::Areal { include_start: false });
    for turn in &turns {
        seen_from(0, &mut matrix).meets(turn.ops[0].operation);
        seen_from(1, &mut matrix).meets(turn.ops[1].operation);
    }
    for (which, [area, other]) in [[a, b], [b, a]].into_iter().enumerate() {
        let met: BTreeSet<isize> = turns
            .iter()
            .map(|turn| turn.ops[which].seg_id.ring.multi.max(0))
            .collect();
        for (_, rings) in (0..).zip(&area.parts).filter(|(i, _)| !met.contains(i)) {
            analyse_apart(rings, other, &mut seen_from(which, &mut matrix));
        }
    }
    for (which, [area, other]) in [[a, b], [b, a]].into_iter().enumerate() {
        sort(&mut turns, &mut |a, b| {
            is_less(a, b, which, |a, b| is_less_operation(a, b, which))
        });
        let mut seen = seen_from(which, &mut matrix);
        analyse_turns(&turns, which, &mut seen);
        analyse_rings(&turns, which, area, other, asked, &mut seen);
    }
    matrix
}

/// `collected_vector_cartesian`: where a side begins, and its direction
#[derive(Clone, Copy)]
struct Vector {
    from: Point,
    direction: Point,
}

impl Vector {
    fn is_less(&self, other: &Vector) -> bool {
        let pairs = [
            (self.from.x, other.from.x),
            (self.from.y, other.from.y),
            (self.direction.x, other.direction.x),
        ];
        let first = pairs.into_iter().find(|&(a, b)| !equals(a, b));
        let (a, b) = first.unwrap_or((self.direction.y, other.direction.y));
        a < b
    }

    fn runs_with(&self, other: &Vector) -> bool {
        same_point(self.direction, other.direction)
    }
}

/// `range_collect_vectors`: the sides of the rings, those in one line as one
fn collect_vectors(area: &Shape) -> Vec<Vector> {
    let mut all = Vec::new();
    for ring in area.parts.iter().flat_map(|rings| rings.iter()) {
        let mut sides: Vec<Vector> = Vec::new();
        for (to, from) in ring.windows(2).rev().map(|w| (w[0], w[1])) {
            let (dx, dy) = (to.x - from.x, to.y - from.y);
            let length = (dx * dx + dy * dy).sqrt();
            let direction = Point::new(dx / length, dy / length);
            let side = Vector { from, direction };
            if length > 0.0 && !sides.last().is_some_and(|last| last.runs_with(&side)) {
                sides.push(side);
            }
        }
        if sides.len() > 1 && sides[sides.len() - 1].runs_with(&sides[0]) {
            sides[0] = sides[sides.len() - 1];
            sides.pop();
        }
        all.extend(sides);
    }
    sort(&mut all, &mut |a: &Vector, b: &Vector| a.is_less(b));
    all
}

/// `equals_by_collection`
pub(crate) fn areas_are_equal(a: &Shape, b: &Shape) -> bool {
    let size = |area: &Shape| (area.parts.iter()).fold(0.0, |sum, rings| sum + polygon_area(rings));
    if !equals(size(a), size(b)) {
        return false;
    }
    let (a, b) = (collect_vectors(a), collect_vectors(b));
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(a, b)| same_point(a.from, b.from) && a.runs_with(b))
}
