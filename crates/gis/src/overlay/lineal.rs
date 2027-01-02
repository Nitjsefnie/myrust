// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/relate/linear_linear.hpp, linear_areal.hpp, turns.hpp, follow_helpers.hpp,
// boundary_checker.hpp.

//! How lines lie to lines and to areas, told by their turns.
//!
//! Of a line and an area the cells of what lies outside of the line are left out: no mask that MySQL has looks at them.

use super::areal::{Seen, is_less, is_same_place, seen_from};
use super::linear::{less_linear_areal, order_of};
use super::turns::{Policy, get_turns, opposite};
use super::{Method, Operation, Position, RingId, Shape, Turn, View, less_point, same_point, side, sort};
use crate::relate::{At, Matrix};
use crate::{Point, Ring};
use std::collections::BTreeSet;

/// One or several lines and their `boundary_checker`
struct Lines<'a> {
    shape: &'a Shape<'a>,
    /// Of several lines in order
    ends: Vec<Point>,
}

impl<'a> Lines<'a> {
    fn of(shape: &'a Shape<'a>) -> Lines<'a> {
        let of_line = |line: &Ring| match line[..] {
            [first, .., last] if !same_point(first, last) => vec![first, last],
            _ => Vec::new(),
        };
        let mut ends: Vec<Point> = shape.each_line().flat_map(of_line).collect();
        if shape.is_multi {
            ends.retain(|p| !p.x.is_nan() && !p.y.is_nan());
            sort(&mut ends, &mut |&p, &q| less_point(p, q));
        }
        Lines { shape, ends }
    }

    /// `is_endpoint_boundary`: whether an end of a line is one of an odd number of lines. Of a single line it is not asked which end.
    fn is_boundary(&self, end: Point) -> bool {
        if self.shape.is_multi {
            let from = self.ends.partition_point(|&p| less_point(p, end));
            self.ends[from..].partition_point(|&p| !less_point(end, p)) % 2 == 1
        } else {
            !self.ends.is_empty()
        }
    }

    /// `is_ip_on_boundary`
    fn has_boundary_at(&self, turn: &Turn, which: usize) -> bool {
        turn.ops[which].position != Position::Middle && self.is_boundary(turn.point)
    }

    fn front_is_boundary(&self, id: RingId) -> bool {
        self.shape.ring(id).first().is_some_and(|&p| self.is_boundary(p))
    }

    fn back_is_boundary(&self, id: RingId) -> bool {
        self.shape.ring(id).last().is_some_and(|&p| self.is_boundary(p))
    }

    /// `for_each_disjoint_geometry_if`: those that have no turn
    fn without_turns(&self, turns: &[Turn], which: usize) -> impl Iterator<Item = &'a Ring> {
        let met: BTreeSet<isize> = turns
            .iter()
            .map(|turn| turn.ops[which].seg_id.ring.multi.max(0))
            .collect();
        let lines = (0..).zip(self.shape.each_line());
        lines
            .filter(move |(i, line)| !met.contains(i) && line.len() > 1)
            .map(|(_, line)| line)
    }
}

/// `exit_watcher`: which parts of the other geometry a line is in, and the turn where it left the last one
#[derive(Default)]
struct ExitWatcher<'a> {
    entered: Vec<isize>,
    exit: Option<&'a Turn>,
}

impl<'a> ExitWatcher<'a> {
    fn enter(&mut self, part: isize) {
        self.entered.push(part);
    }

    fn leave(&mut self, turn: &'a Turn, part: isize, of_each: bool) {
        if let Some(at) = self.entered.iter().position(|&entered| entered == part) {
            self.entered.remove(at);
            if of_each || self.entered.is_empty() {
                self.exit = Some(turn);
            }
        }
    }

    fn is_outside(&self) -> bool {
        self.entered.is_empty()
    }

    /// The turn by which it was left, if that one had this operation
    fn exit_by(&self, operation: Operation, which: usize) -> Option<&'a Turn> {
        self.exit.filter(|turn| turn.ops[which].operation == operation)
    }
}

/// `linear_linear::turns_analyser`
struct LineWalk<'a, 'b> {
    which: usize,
    own: &'b Lines<'b>,
    other: &'b Lines<'b>,
    watcher: ExitWatcher<'a>,
    line: Option<isize>,
    previous: Option<(&'a Turn, Operation)>,
    /// At a line without length
    still_turn: Option<&'a Turn>,
    spike_ends: bool,
}

impl<'a> LineWalk<'a, '_> {
    fn step(&mut self, turn: &'a Turn, seen: &mut Seen) {
        use Operation::{Blocked, Intersection, Union};
        let op = &turn.ops[self.which];
        let part = turn.ops[1 - self.which].seg_id.ring.multi;
        let is_first = self.line.replace(op.seg_id.ring.multi) != Some(op.seg_id.ring.multi);
        if !matches!(op.operation, Union | Intersection | Blocked) {
            if op.operation == Operation::Continue
                && turn.method == Method::None
                && !self.watcher.entered.contains(&part)
            {
                self.meet_still(turn, is_first, seen);
                if op.position == Position::Back {
                    self.previous = Some((turn, Blocked));
                    self.watcher.exit = None;
                }
            }
            return;
        }
        self.still_turn = None;
        let mut goes_on = false;
        if let Some(exit) = self.watcher.exit_by(Union, self.which) {
            let is_here = is_same_place(exit, turn, self.which);
            if !is_here {
                seen.set(At::Interior, At::Exterior, 1);
            }
            goes_on = is_here && op.operation == Intersection;
            if !is_here || goes_on {
                self.watcher.exit = None;
            }
        } else if let Some(exit) = self.watcher.exit_by(Blocked, self.which) {
            if op.operation == Blocked {
                return;
            }
            goes_on = op.operation == Intersection && is_same_place(exit, turn, self.which);
            self.watcher.exit = None;
        }
        if op.operation == Intersection {
            self.enter(turn, part, is_first, goes_on, seen);
        } else {
            self.leave(turn, part, is_first, seen);
        }
        self.previous = Some((turn, op.operation));
    }

    fn enter(&mut self, turn: &'a Turn, part: isize, is_first: bool, goes_on: bool, seen: &mut Seen) {
        let op = &turn.ops[self.which];
        let was_outside = self.watcher.is_outside();
        self.watcher.enter(part);
        seen.set(At::Interior, At::Interior, 1);
        if op.position == Position::Front && self.own.is_boundary(turn.point) {
            seen.set(At::Boundary, self.place_on_other(turn), 0);
        } else if was_outside && !goes_on && op.position != Position::Front && !self.spike_ends {
            seen.set(At::Interior, At::Exterior, 1);
            if is_first && self.own.front_is_boundary(op.seg_id.ring) {
                seen.set(At::Boundary, At::Exterior, 0);
            }
        }
        self.spike_ends = false;
    }

    fn leave(&mut self, turn: &'a Turn, part: isize, is_first: bool, seen: &mut Seen) {
        let op = &turn.ops[self.which];
        let was_outside = self.watcher.is_outside() && self.watcher.exit.is_none();
        let is_blocked = op.operation == Operation::Blocked;
        if !was_outside && op.is_collinear {
            self.watcher.leave(turn, part, false);
            if op.position != Position::Back {
                self.spike_ends = true;
            }
            if is_blocked && op.position == Position::Back && self.own.is_boundary(turn.point) {
                seen.set(At::Boundary, self.place_on_other(turn), 0);
            }
            return;
        }
        let comes_from_outside = was_outside && op.position != Position::Front && !self.spike_ends;
        if comes_from_outside {
            seen.set(At::Interior, At::Exterior, 1);
        }
        let front_is_outside = if turn.method == Method::Crosses {
            seen.set(At::Interior, At::Interior, 0);
            is_first
        } else {
            let at_end = self.own.has_boundary_at(turn, self.which);
            let own = if at_end { At::Boundary } else { At::Interior };
            seen.set(own, self.place_on_other(turn), 0);
            is_first && (!at_end || is_blocked) && comes_from_outside
        };
        if front_is_outside && self.own.front_is_boundary(op.seg_id.ring) {
            seen.set(At::Boundary, At::Exterior, 0);
        }
    }

    fn place_on_other(&self, turn: &Turn) -> At {
        if self.other.has_boundary_at(turn, 1 - self.which) {
            At::Boundary
        } else {
            At::Interior
        }
    }

    /// `handle_degenerated`: one of the two segments has no length.
    fn meet_still(&mut self, turn: &'a Turn, is_first: bool, seen: &mut Seen) {
        let (op, other_op) = (&turn.ops[self.which], &turn.ops[1 - self.which]);
        let (line, other) = (
            self.own.shape.ring(op.seg_id.ring),
            self.other.shape.ring(other_op.seg_id.ring),
        );
        let is_still = |line: &Ring| line.len() == 2 && same_point(line[0], line[1]);
        let mut front_is_outside = is_first;
        if op.position == Position::Middle {
            if other_op.position != Position::Middle {
                return;
            }
            seen.set(At::Interior, At::Interior, 0);
            if is_still(line) || !is_still(other) {
                return;
            }
            self.still_turn = Some(turn);
        } else {
            if other.len() != 2 {
                return;
            }
            let own = if self.own.is_boundary(turn.point) {
                At::Boundary
            } else {
                At::Interior
            };
            seen.set(own, At::Interior, 0);
            if op.position == Position::Front {
                self.still_turn = Some(turn);
                front_is_outside = false;
            }
        }
        seen.set(At::Interior, At::Exterior, 1);
        if front_is_outside && self.own.front_is_boundary(op.seg_id.ring) {
            seen.set(At::Boundary, At::Exterior, 0);
        }
    }

    fn end(&self, seen: &mut Seen) {
        let last = self.previous.filter(|(_, operation)| *operation == Operation::Union);
        if let Some(turn) = self.still_turn.or(last.map(|(turn, _)| turn)) {
            seen.set(At::Interior, At::Exterior, 1);
            if self.own.back_is_boundary(turn.ops[self.which].seg_id.ring) {
                seen.set(At::Boundary, At::Exterior, 0);
            }
        }
    }
}

/// `disjoint_linestring_pred`
fn lies_apart(line: &Ring, lines: &Lines, seen: &mut Seen) {
    let (first, last) = (line[0], line[line.len() - 1]);
    if line.len() == 2 && same_point(first, last) {
        seen.set(At::Interior, At::Exterior, 0);
        return;
    }
    seen.set(At::Interior, At::Exterior, 1);
    if lines.is_boundary(first) || lines.is_boundary(last) {
        seen.set(At::Boundary, At::Exterior, 0);
    }
}

/// `relate::linear_linear`
pub(crate) fn relate_lines(a: &Shape, b: &Shape) -> Matrix {
    use Operation::{Blocked, Intersection, Union};
    let mut matrix = Matrix::default();
    let views = [View::of(a, false), View::of(b, false)];
    let mut turns = get_turns(&views, Policy::Linear);
    // `interrupt_policy_linear_linear`
    for turn in &turns {
        if turn.has(Intersection) {
            matrix.set(At::Interior, At::Interior, 1);
        } else if (turn.has(Union) || turn.has(Blocked)) && turn.ops.iter().all(|op| op.position == Position::Middle) {
            matrix.set(At::Interior, At::Interior, 0);
        }
    }
    let lines = [Lines::of(a), Lines::of(b)];
    for which in 0..2 {
        for line in lines[which].without_turns(&turns, which) {
            lies_apart(line, &lines[which], &mut seen_from(which, &mut matrix));
        }
    }
    for which in 0..2 {
        let order = |turn: &Turn| order_of(turn.ops[which].operation, true);
        sort(&mut turns, &mut |a, b| is_less(a, b, which, |a, b| order(a) < order(b)));
        let mut seen = seen_from(which, &mut matrix);
        let mut walk = LineWalk {
            which,
            own: &lines[which],
            other: &lines[1 - which],
            watcher: ExitWatcher::default(),
            line: None,
            previous: None,
            still_turn: None,
            spike_ends: false,
        };
        turns.iter().for_each(|turn| walk.step(turn, &mut seen));
        walk.end(&mut seen);
    }
    matrix
}

/// `sort_dispatch`. Of turns at one place, those with the same of several areas stay together, the area with the least operation first.
fn sort_for_areas(turns: &mut Vec<Turn>, is_multi: bool) {
    if !is_multi {
        sort(turns, &mut less_linear_areal);
        return;
    }
    let area = |turn: &Turn| turn.ops[1].seg_id.ring.multi;
    let is_here = |a: &Turn, b: &Turn| {
        let (a, b) = (&a.ops[0], &b.ops[0]);
        a.seg_id == b.seg_id && a.fraction.is_equal(b.fraction)
    };
    sort(turns, &mut |a, b| is_less(a, b, 0, |a, b| area(a) < area(b)));
    let of_one_area = turns.chunk_by(|a, b| is_here(a, b) && area(a) == area(b));
    let order = |turn: &Turn| order_of(turn.ops[0].operation, true);
    let mut ranked: Vec<(i32, Turn)> = of_one_area
        .flat_map(|group| {
            let least = group.iter().map(order).min().unwrap_or(0);
            group.iter().map(move |turn| (least, *turn))
        })
        .collect();
    for group in ranked.chunk_by_mut(|a, b| is_here(&a.1, &b.1)) {
        sort(group, &mut |a, b| {
            if area(&a.1) == area(&b.1) {
                less_linear_areal(&a.1, &b.1)
            } else {
                a.0 < b.0
            }
        });
    }
    *turns = ranked.into_iter().map(|(_, turn)| turn).collect();
}

/// `linear_areal::turns_analyser`
struct AreaWalk<'a, 'b> {
    lines: &'b Lines<'b>,
    area: &'b View,
    watcher: ExitWatcher<'a>,
    line: Option<isize>,
    previous: Option<&'a Turn>,
    boundary_count: usize,
    /// It goes on within this area (`m_interior_detected`, `m_first_interior_other_id_ptr`).
    within: Option<isize>,
    /// Where the line comes from was not to be told from the area it met first, and whether it ends there.
    from_unknown: Option<bool>,
}

impl<'a> AreaWalk<'a, '_> {
    /// The piece behind the last turn of a line, and the end of the line with it
    fn goes_to(&self, place: At, seen: &mut Seen) {
        seen.set(At::Interior, place, 1);
        let line = self.previous.map(|turn| turn.ops[0].seg_id.ring);
        if line.is_some_and(|id| self.lines.back_is_boundary(id)) {
            seen.set(At::Boundary, place, 0);
        }
    }

    fn comes_from_outside(&mut self, seen: &mut Seen) {
        if let Some(has_end) = self.from_unknown.take() {
            seen.set(At::Interior, At::Exterior, 1);
            if has_end {
                seen.set(At::Boundary, At::Exterior, 0);
            }
        }
    }

    fn step(&mut self, turn: &'a Turn, seen: &mut Seen) {
        use Operation::{Blocked, Continue, Intersection, Union};
        let op = &turn.ops[0];
        let (line, part) = (op.seg_id.ring.multi, turn.ops[1].seg_id.ring.multi);
        if op.operation == Operation::None {
            return;
        }
        let is_first = self.line.replace(line) != Some(line);
        let enters = matches!(op.operation, Intersection | Continue);
        let mut goes_on = false;
        if let Some(exit) = self.watcher.exit_by(Union, 0) {
            if !is_same_place(exit, turn, 0) {
                self.watcher.exit = None;
                if is_first {
                    self.goes_to(At::Exterior, seen);
                } else {
                    seen.set(At::Interior, At::Exterior, 1);
                }
            } else if enters {
                self.watcher.exit = None;
                goes_on = true;
            }
        } else if let Some(exit) = self.watcher.exit_by(Blocked, 0) {
            if op.operation == Blocked && self.previous.is_some_and(|turn| turn.ops[0].seg_id.ring.multi == line) {
                return;
            }
            goes_on = enters && is_same_place(exit, turn, 0);
            self.watcher.exit = None;
        }
        if let Some(previous) = self.previous {
            let is_here = is_same_place(previous, turn, 0);
            let before = &previous.ops[0];
            let was_left = match before.operation {
                Blocked => op.operation != Blocked || before.seg_id.ring.multi != line,
                Union => !is_here,
                _ => false,
            };
            if was_left {
                self.comes_from_outside(seen);
            }
            if self.within.is_some() {
                if !is_here {
                    self.within = None;
                    if is_first {
                        self.goes_to(At::Interior, seen);
                    } else {
                        seen.set(At::Interior, At::Interior, 1);
                    }
                } else if op.operation == Continue || op.operation == Union && self.within == Some(part) {
                    self.within = None;
                }
            }
        }
        if is_first {
            self.watcher = ExitWatcher::default();
            self.boundary_count = 0;
            self.from_unknown = None;
        }
        if enters {
            self.enter(turn, is_first, goes_on, seen);
        } else {
            self.leave(turn, is_first, seen);
        }
        self.previous = Some(turn);
    }

    fn enter(&mut self, turn: &'a Turn, is_first: bool, goes_on: bool, seen: &mut Seen) {
        let (op, part) = (&turn.ops[0], turn.ops[1].seg_id.ring.multi);
        let is_first = is_first || self.from_unknown.is_some();
        let was_outside = self.watcher.is_outside();
        self.watcher.enter(part);
        if op.operation == Operation::Intersection {
            if op.is_collinear {
                self.boundary_count = self.boundary_count.saturating_sub(1);
            }
            if self.boundary_count == 0 && self.within.is_none() {
                self.within = Some(part);
            }
        } else {
            self.boundary_count += (is_first || !op.is_collinear) as usize;
            seen.set(At::Interior, At::Boundary, 1);
        }
        if self.lines.has_boundary_at(turn, 0) {
            seen.set(At::Boundary, At::Boundary, 0);
        } else {
            seen.set(At::Interior, At::Boundary, 0);
            if was_outside && !goes_on && op.position != Position::Front {
                let from = self.comes_from(turn, is_first);
                seen.set(At::Interior, from, 1);
                if is_first && self.lines.front_is_boundary(op.seg_id.ring) {
                    seen.set(At::Boundary, from, 0);
                }
            }
        }
        self.from_unknown = None;
    }

    fn leave(&mut self, turn: &'a Turn, is_first: bool, seen: &mut Seen) {
        let (op, part) = (&turn.ops[0], turn.ops[1].seg_id.ring.multi);
        let is_blocked = op.operation == Operation::Blocked;
        let was_outside = self.watcher.is_outside() && self.watcher.exit.is_none();
        if is_blocked {
            self.boundary_count = 0;
        } else if op.is_collinear {
            self.boundary_count = self.boundary_count.saturating_sub(1);
        }
        if was_outside {
            let at_end = self.lines.has_boundary_at(turn, 0);
            seen.set(if at_end { At::Boundary } else { At::Interior }, At::Boundary, 0);
            if op.position != Position::Front {
                let is_first = is_first || self.from_unknown.is_some();
                let asks_end = is_first && (!at_end || is_blocked);
                let front_is_end = asks_end && self.lines.front_is_boundary(op.seg_id.ring);
                if self.comes_from(turn, is_first) == At::Interior {
                    seen.set(At::Interior, At::Interior, 1);
                    if front_is_end {
                        seen.set(At::Boundary, At::Interior, 0);
                    }
                    self.watcher.enter(part);
                    self.from_unknown = None;
                } else {
                    self.from_unknown = Some(self.from_unknown == Some(true) || front_is_end);
                    if !self.area.is_multi {
                        self.comes_from_outside(seen);
                    }
                }
            }
        } else if is_blocked && op.position == Position::Back && self.lines.is_boundary(turn.point) {
            seen.set(At::Boundary, At::Boundary, 0);
        }
        if self.boundary_count == 0 || op.is_collinear {
            self.watcher.leave(turn, part, true);
        }
    }

    /// `calculate_from_inside`: on which side of the border the segment before the turn lies
    fn comes_from(&self, turn: &Turn, is_first: bool) -> At {
        if !is_first || turn.ops[0].position == Position::Front {
            return At::Exterior;
        }
        let line = self.lines.shape.ring(turn.ops[0].seg_id.ring);
        let ring = self.area.ring(turn.ops[1].seg_id.ring);
        let (at, from) = (
            turn.ops[1].seg_id.segment as usize,
            line[turn.ops[0].seg_id.segment as usize],
        );
        let (qi, qj) = (ring[at], ring[at + 1]);
        let (middle, next) = if same_point(turn.point, qj) {
            let k = (at + 1) % (ring.len() - 1);
            let others = ring[k + 1..].iter().chain(&ring[..k]);
            (
                qj,
                others.copied().find(|&p| !same_point(ring[k], p)).unwrap_or(ring[k]),
            )
        } else {
            (turn.point, qj)
        };
        let of_line = side(qi, turn.point, from);
        let is_inside = if opposite(of_line, side(qi, turn.point, next)) {
            of_line == -1
        } else {
            side(middle, next, from) == -1
        };
        if is_inside { At::Interior } else { At::Exterior }
    }

    fn end(&mut self, seen: &mut Seen) {
        self.comes_from_outside(seen);
        let Some(last) = self.previous.map(|turn| turn.ops[0].operation) else {
            return;
        };
        if self.within.is_some() || last == Operation::Intersection {
            self.goes_to(At::Interior, seen);
        } else if last == Operation::Union {
            self.goes_to(At::Exterior, seen);
        }
        if last == Operation::Continue {
            self.goes_to(At::Exterior, seen);
        }
    }
}

/// `relate::linear_areal`; `areal_linear` if the area is the first of the two.
pub(crate) fn relate_line_area(line: &Shape, area: &Shape, area_is_first: bool) -> Matrix {
    let mut matrix = Matrix::default();
    let mut seen = seen_from(area_is_first as usize, &mut matrix);
    let views = [View::of(line, false), View::of(area, true)];
    let mut turns = get_turns(&views, Policy::LinearAreal);
    // `interrupt_policy_linear_areal`
    for turn in &turns {
        let op = &turn.ops[0];
        match op.operation {
            Operation::Intersection => {
                let part = turn.ops[1].seg_id.ring.multi.max(0) as usize;
                if area.parts[part].len() == 1 {
                    seen.set(At::Interior, At::Interior, 1);
                }
            }
            Operation::Continue => seen.set(At::Interior, At::Boundary, 1),
            Operation::Union | Operation::Blocked if op.position == Position::Middle => {
                seen.set(At::Interior, At::Boundary, 0);
            }
            _ => {}
        }
    }
    let lines = Lines::of(line);
    // `no_turns_la_linestring_pred`
    for line in lines.without_turns(&turns, 0) {
        let (first, last) = (line[0], line[line.len() - 1]);
        let place = if area.locate(first) > 0 {
            At::Interior
        } else {
            At::Exterior
        };
        seen.set(At::Interior, place, 1);
        if lines.is_boundary(first) || lines.is_boundary(last) {
            seen.set(At::Boundary, place, 0);
        }
    }
    sort_for_areas(&mut turns, area.is_multi);
    let mut walk = AreaWalk {
        lines: &lines,
        area: &views[1],
        watcher: ExitWatcher::default(),
        line: None,
        previous: None,
        boundary_count: 0,
        within: None,
        from_unknown: None,
    };
    turns.iter().for_each(|turn| walk.step(turn, &mut seen));
    walk.end(&mut seen);
    matrix
}
