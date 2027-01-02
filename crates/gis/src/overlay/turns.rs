// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/get_turn_info*.hpp, get_turns.hpp, self_turn_points.hpp,
// algorithms/detail/sections/, algorithms/detail/partition.hpp.

//! The turns of two geometries: where a segment of one meets a segment of the other, and what both do from there.
//!
//! The order in which turns are found decides with which point a ring of the result begins. So each ring is cut into sections that run in one
//! direction, and the sections are brought together by halving the space, as Boost does it.

use super::segments::{Meeting, Ratio, meet};
use super::{
    Method, Operation, Position, RingId, SegmentId, Turn, View, direction_code, same_point, side, side_value, widened,
};
use crate::interrupt::is_stopped;
use crate::{Mbr, Point};

/// Which geometries meet, and with what flaws they are to be expected (`verify_policy_aa`, `_ll`, `_la`, `assign_policy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Policy {
    Areal {
        include_start: bool,
    },
    Linear,
    LinearAreal,
    /// Only the points (`get_turn_without_info`)
    Points,
}

impl Policy {
    fn is_areal(self) -> bool {
        matches!(self, Policy::Areal { .. })
    }
}

/// `unique_sub_range_from_section`: a segment and where its line goes on.
#[derive(Clone, Copy)]
pub(super) struct SubRange {
    pub i: Point,
    pub j: Point,
    k: Point,
    is_first: bool,
    is_last: bool,
}

impl SubRange {
    pub(super) fn of_ring(i: Point, j: Point, k: Point) -> SubRange {
        SubRange {
            i,
            j,
            k,
            is_first: false,
            is_last: false,
        }
    }

    fn at(&self, index: usize) -> Point {
        [self.i, self.j, self.k][index]
    }

    fn len(&self) -> usize {
        if self.is_last { 2 } else { 3 }
    }
}

/// `side_calculator`: on which side of a part of `q` a point of `p` lies, and the other way round.
#[derive(Clone, Copy)]
struct Sides<'a> {
    p: &'a SubRange,
    q: &'a SubRange,
}

impl Sides<'_> {
    fn pi_q1(&self) -> i32 {
        side(self.q.i, self.q.j, self.p.i)
    }
    fn pj_q1(&self) -> i32 {
        side(self.q.i, self.q.j, self.p.j)
    }
    fn pj_q2(&self) -> i32 {
        side(self.q.j, self.q.k, self.p.j)
    }
    fn qj_p1(&self) -> i32 {
        side(self.p.i, self.p.j, self.q.j)
    }
    fn qj_p2(&self) -> i32 {
        side(self.p.j, self.p.k, self.q.j)
    }
    fn pk_p1(&self) -> i32 {
        side(self.p.i, self.p.j, self.p.k)
    }
    fn pk_q1(&self) -> i32 {
        side(self.q.i, self.q.j, self.p.k)
    }
    fn qk_p1(&self) -> i32 {
        side(self.p.i, self.p.j, self.q.k)
    }
    fn qk_q1(&self) -> i32 {
        side(self.q.i, self.q.j, self.q.k)
    }
    fn pk_q2(&self) -> i32 {
        side(self.q.j, self.q.k, self.p.k)
    }
    fn qk_p2(&self) -> i32 {
        side(self.p.j, self.p.k, self.q.k)
    }

    fn swapped(&self) -> Self {
        Sides { p: self.q, q: self.p }
    }
}

/// `intersection_info`
struct Info<'a> {
    sides: Sides<'a>,
    meeting: Meeting,
}

impl Info<'_> {
    /// `is_ip_j`: the meeting is the end of the segment.
    fn is_at_end(&self, which: usize) -> bool {
        let (m, arrival) = (&self.meeting, self.meeting.arrival[which]);
        match () {
            () if m.dir_a != 0 || m.dir_b != 0 => arrival == 1,
            () if m.count == 2 => arrival != -1,
            () => arrival == 0,
        }
    }

    /// `is_spike_p`, `is_spike_q`: the line goes back where it came from.
    fn is_spike(&self, which: usize) -> bool {
        let sides = if which == 0 { self.sides } else { self.sides.swapped() };
        if sides.p.is_last || sides.pk_p1() != 0 || !self.is_at_end(which) {
            return false;
        }
        let has_k = !sides.q.is_last;
        let (of_p1, of_p2) = if has_k { (sides.qk_p1(), sides.qk_p2()) } else { (0, 0) };
        of_p1 == -of_p2 && (of_p1 != 0 || direction_code(sides.p.i, sides.p.j, sides.p.k) == -1)
    }
}

fn opposite(a: i32, b: i32) -> bool {
    a * b == -1
}

fn same(a: i32, b: i32) -> bool {
    a * b == 1
}

fn distance_measure(a: Point, b: Point) -> f64 {
    let (dx, dy) = (a.x - b.x, a.y - b.y);
    dx * dx + dy * dy
}

/// `get_distance_measure`
fn line_measure(a: Point, b: Point, p: Point) -> f64 {
    if a == p || b == p { 0.0 } else { side_value(a, b, p) }
}

impl Turn {
    fn set_both(&mut self, operation: Operation) {
        self.ops.iter_mut().for_each(|op| op.operation = operation);
    }

    /// `ui_else_iu`
    fn set_union(&mut self, first: bool) {
        let (union, other) = if first { (0, 1) } else { (1, 0) };
        self.ops[union].operation = Operation::Union;
        self.ops[other].operation = Operation::Intersection;
    }

    /// `assign_point`
    fn assign(&mut self, method: Method, meeting: &Meeting, index: usize) {
        self.method = method;
        self.point = meeting.points[index];
        for (op, fraction) in self.ops.iter_mut().zip(meeting.fractions[index]) {
            op.fraction = fraction;
        }
    }

    /// `assign_point_and_correct`
    fn assign_and_correct(&mut self, method: Method, meeting: &Meeting) {
        self.assign(method, meeting, 0);
        for (op, arrival) in self.ops.iter_mut().zip(meeting.arrival) {
            match arrival {
                1 => op.fraction = Ratio::ONE,
                -1 => op.fraction = Ratio::ZERO,
                _ => {}
            }
        }
    }

    /// `both_collinear`; where flaws are expected (`set_both_verified`), the nearer end of two lines that run together tells who turns away.
    fn set_collinear(&mut self, is_areal: bool, which: usize, p: &SubRange, q: &SubRange, index: [usize; 2]) {
        self.set_both(Operation::Continue);
        if !is_areal {
            return;
        }
        let [at_p, at_q] = index;
        let (has_p, has_q) = (at_p < p.len(), at_q < q.len());
        let remaining = |is_there: bool, range: &SubRange, at: usize| {
            if is_there {
                distance_measure(self.point, range.at(at))
            } else {
                0.0
            }
        };
        let (of_p, of_q) = (remaining(has_p, p, at_p), remaining(has_q, q, at_q));
        self.ops[which].remaining_distance = of_p;
        self.ops[1 - which].remaining_distance = of_q;
        if !has_p || !has_q {
            return;
        }
        let p_is_closer = of_p < of_q;
        let measure = if p_is_closer {
            line_measure(q.at(at_q - 1), q.at(at_q), p.at(at_p))
        } else {
            line_measure(p.at(at_p - 1), p.at(at_p), q.at(at_q))
        };
        if measure != 0.0 && !measure.is_nan() {
            self.set_union((which == 0) == (p_is_closer == (measure > 0.0)));
        }
    }
}

/// `verified_side`
fn verified_side(is_areal: bool, side: i32, p: &SubRange, q: &SubRange, at_p: usize, at_q: usize) -> i32 {
    if !is_areal || side != 0 {
        return side;
    }
    if at_p >= 1 && p.is_last || at_q >= 2 && q.is_last {
        return 0;
    }
    let measure = line_measure(p.at(at_p), p.at(at_p + 1), q.at(at_q));
    (measure > 0.0) as i32 - (measure < 0.0) as i32
}

/// `touch_interior::handle_as_touch`
fn is_nearly_touch(meeting: &Meeting, sides: Sides) -> bool {
    let has_k = !sides.p.is_last && !sides.q.is_last;
    if has_k && (same(sides.pj_q1(), sides.qj_p2()) || same(sides.pj_q2(), sides.qj_p1())) {
        return false;
    }
    super::equals(distance_measure(meeting.points[0], sides.p.j), 0.0)
}

/// `touch_interior`: `q` ends on `p`, which has the number `which` in the turn.
fn touch_interior(turn: &mut Turn, is_areal: bool, which: usize, meeting: &Meeting, sides: Sides) {
    let (p, q) = (sides.p, sides.q);
    turn.assign_and_correct(Method::TouchInterior, meeting);
    let (at_p, at_q) = (which, 1 - which);
    let has_qk = !q.is_last;
    let side_qi_p = meeting.sides[at_q][0];
    let side_qk_p = if has_qk { sides.qk_p1() } else { 0 };
    if side_qi_p == -side_qk_p {
        // Crosses
        turn.set_union((if side_qk_p == -1 { at_p } else { at_q }) == 0);
        return;
    }
    let side_qk_q = if has_qk { sides.qk_q1() } else { 0 };
    let side_pj_q2 = if has_qk { sides.pj_q2() } else { 0 };
    match (side_qi_p, side_qk_p, side_qk_q) {
        (-1, -1, 1) => {
            turn.set_both(Operation::Intersection);
            turn.touch_only = true;
        }
        (1, 1, -1) => {
            if has_qk && side_pj_q2 == -1 {
                turn.set_both(Operation::Union);
            } else {
                turn.ops[at_p].operation = Operation::Union;
                turn.ops[at_q].operation = Operation::Blocked;
            }
            turn.touch_only = true;
        }
        (qi, qk, turns) if qi == qk && qi == turns => {
            let mut index = if side_qk_q == 1 { at_q } else { at_p };
            if has_qk && side_pj_q2 == 0 {
                index = 1 - index;
            }
            if !p.is_last
                && has_qk
                && opposite(side_pj_q2, side_qi_p)
                && same(sides.qj_p1(), sides.qj_p2())
                && opposite(sides.pj_q1(), side_pj_q2)
            {
                index = 1 - index;
            }
            turn.set_union(index == 0);
            turn.touch_only = true;
        }
        (_, 0, _) => {
            if side_qk_q == side_qi_p {
                turn.set_collinear(is_areal, which, p, q, [1, 2]);
            } else {
                let turns_left = side_qk_q == 1;
                turn.ops[at_p].operation = if turns_left {
                    Operation::Intersection
                } else {
                    Operation::Union
                };
                turn.ops[at_q].operation = Operation::Blocked;
            }
        }
        _ => turn.method = Method::Error,
    }
}

/// `touch`: both end there.
fn touch(turn: &mut Turn, is_areal: bool, meeting: &Meeting, sides: Sides) {
    use Operation::{Blocked, Continue, Intersection, Union};
    let (p, q) = (sides.p, sides.q);
    turn.assign_and_correct(Method::Touch, meeting);
    let (has_pk, has_qk) = (!p.is_last, !q.is_last);
    let if_has = |has: bool, side: fn(&Sides) -> i32| if has { side(&sides) } else { 0 };
    let side_pk_q1 = if_has(has_pk, |s| s.pk_q1());
    let side_qi_p1 = verified_side(is_areal, meeting.sides[1][0], p, q, 0, 0);
    let side_qk_p1 = if has_qk {
        verified_side(is_areal, sides.qk_p1(), p, q, 0, 2)
    } else {
        0
    };
    if opposite(side_qi_p1, side_qk_p1) {
        // `q` changes the side of `p`.
        let side_pk_p = if has_pk {
            verified_side(is_areal, sides.pk_p1(), p, p, 0, 2)
        } else {
            0
        };
        let right_to_left = side_qk_p1 == 1;
        if side_pk_p == side_qi_p1 {
            if side_pk_q1 == 0 {
                turn.ops[0].operation = Blocked;
                turn.ops[1].operation = if right_to_left { Union } else { Intersection };
                return;
            }
            if side_pk_q1 == side_qk_p1 {
                turn.set_both(if right_to_left { Union } else { Intersection });
                turn.touch_only = true;
                return;
            }
        }
        if side_pk_p == side_qk_p1 {
            let side_pk_q2 = if_has(has_pk, |s| s.pk_q2());
            if side_pk_q2 == 0 {
                turn.set_both(Continue);
                return;
            }
            if side_pk_q2 == side_qk_p1 {
                turn.set_union(right_to_left);
                turn.touch_only = true;
                return;
            }
        }
        turn.set_union(!right_to_left);
        return;
    }
    let side_pk_q2 = if_has(has_pk && has_qk, |s| s.pk_q2());
    let side_pk_p = if_has(has_pk, |s| s.pk_p1());
    let side_qk_q = if_has(has_qk, |s| s.qk_q1());
    let q_turns_left = side_qk_q == 1;
    let block_q = side_qk_p1 == 0 && !same(side_qi_p1, side_qk_q);
    if side_pk_p != side_qi_p1 && side_pk_p != side_qk_p1 && (side_qi_p1 != 0 || side_qk_p1 != 0 || side_pk_p == -1) {
        // `p` turns to the other side than `q`.
        turn.ops[0].operation = if q_turns_left { Intersection } else { Union };
        turn.ops[1].operation = match () {
            () if block_q => Blocked,
            () if side_qi_p1 == 1 || side_qk_p1 == 1 => Union,
            () => Intersection,
        };
        turn.touch_only |= !block_q;
        return;
    }
    if side_qk_p1 == 0
        && side_pk_q1 == 0
        && has_pk
        && has_qk
        && opposite(sides.pi_q1(), sides.qk_p2())
        && imperfect_touch(turn, is_areal, p, q, side_pk_q2)
    {
        return;
    }
    if side_pk_q2 == 0 && !block_q {
        turn.set_collinear(is_areal, 0, p, q, [2, 2]);
    } else if side_pk_q1 == 0 {
        turn.ops[0].operation = Blocked;
        turn.ops[1].operation = match () {
            () if block_q => Blocked,
            () if q_turns_left => Intersection,
            () => Union,
        };
    } else if side_pk_q1 == side_pk_q2 && !opposite(side_pk_q1, side_qk_q) {
        turn.set_union(q_turns_left);
        if block_q {
            turn.ops[1].operation = Blocked;
        }
    } else if side_pk_q2 == -side_qk_q {
        turn.set_union(!q_turns_left);
        turn.touch_only = true;
    } else if side_pk_q1 == -side_qk_q {
        turn.set_both(if q_turns_left { Intersection } else { Union });
        if block_q {
            turn.ops[1].operation = Blocked;
        } else {
            turn.touch_only = true;
        }
    }
}

/// `handle_imperfect_touch`: of two lines that lie nearly on each other.
fn imperfect_touch(turn: &mut Turn, is_areal: bool, p: &SubRange, q: &SubRange, side_pk_q2: i32) -> bool {
    let has_distance =
        |a: &SubRange, b: &SubRange| line_measure(a.i, a.j, b.j) > 0.0 && line_measure(b.j, b.k, a.i) > 0.0;
    let blocked = match side_pk_q2 {
        -1 if is_areal && has_distance(p, q) => 0,
        1 if is_areal && has_distance(q, p) => 1,
        _ => return false,
    };
    turn.ops[blocked].operation = Operation::Blocked;
    turn.ops[1 - blocked].operation = Operation::Union;
    turn.touch_only = true;
    true
}

/// `non_opposite_to_index`
fn last_common(meeting: &Meeting) -> usize {
    meeting.fractions[0][1].is_less(meeting.fractions[1][1]) as usize
}

/// `equal`: both segments are the same.
fn equal(turn: &mut Turn, is_areal: bool, meeting: &Meeting, sides: Sides) {
    turn.assign(Method::Equal, meeting, last_common(meeting));
    let (has_pk, has_qk) = (!sides.p.is_last, !sides.q.is_last);
    let side_pk_q2 = if has_pk && has_qk { sides.pk_q2() } else { 0 };
    let side_pk_p = if has_pk { sides.pk_p1() } else { 0 };
    let side_qk_p = if has_qk { sides.qk_p1() } else { 0 };
    if has_pk && has_qk && side_pk_p == side_qk_p && opposite(sides.qk_p2(), side_pk_q2) {
        turn.set_union(side_pk_q2 == 1);
    } else if side_pk_q2 == 0 && side_pk_p == side_qk_p {
        turn.set_collinear(is_areal, 0, sides.p, sides.q, [2, 2]);
    } else if !opposite(side_pk_p, side_qk_p) {
        turn.set_union(side_pk_q2 != -1);
    } else {
        turn.set_union(side_pk_p != -1);
    }
}

/// `collinear::handle_as_equal`
fn is_nearly_equal(meeting: &Meeting, sides: Sides) -> bool {
    if meeting.arrival[0] * meeting.arrival[1] != -1 || meeting.count != 2 {
        return false;
    }
    let end = if meeting.arrival[0] == 1 { sides.q.j } else { sides.p.j };
    super::equals(distance_measure(meeting.points[1], end), 0.0)
}

/// `collinear`: both run together, in one direction.
fn collinear(turn: &mut Turn, meeting: &Meeting, sides: Sides) {
    turn.assign(Method::Collinear, meeting, last_common(meeting));
    let (p, q) = (sides.p, sides.q);
    let side_p = if p.is_last { 0 } else { sides.pk_p1() };
    let side_q = if q.is_last { 0 } else { sides.qk_q1() };
    let arrival = meeting.arrival[0];
    match arrival * if arrival == 1 { side_p } else { side_q } {
        0 => turn.set_both(Operation::Continue),
        product => turn.set_union(product == 1),
    }
    for (op, (range, turns)) in turn.ops.iter_mut().zip([(p, side_p), (q, side_q)]) {
        let end = if turns == 0 && !range.is_last { range.k } else { range.j };
        op.remaining_distance = distance_measure(turn.point, end);
    }
}

/// `collinear_opposite`: both run together, in opposite directions. Each gives a turn where it turns away.
fn collinear_opposite(model: &Turn, meeting: &Meeting, sides: Sides, out: &mut Vec<Turn>, change: impl Fn(&mut Turn)) {
    let mut turn = *model;
    for (which, sides) in [(0, sides), (1, sides.swapped())] {
        if meeting.arrival[which] != 1 || sides.p.is_last {
            continue;
        }
        turn.ops[which].operation = match sides.pk_p1() {
            1 => Operation::Intersection,
            -1 => Operation::Union,
            _ => continue,
        };
        turn.ops[1 - which].operation = Operation::Blocked;
        turn.assign(Method::Collinear, meeting, 1 - which);
        change(&mut turn);
        out.push(turn);
    }
}

fn crosses(turn: &mut Turn, meeting: &Meeting) {
    turn.assign(Method::Crosses, meeting, 0);
    turn.set_union(meeting.sides[1][0] == 1);
}

/// `get_turn_info`: of two rings.
fn areal_turns(info: &Info, model: &Turn, include_start: bool, out: &mut Vec<Turn>) {
    let (meeting, sides) = (&info.meeting, info.sides);
    let mut turn = *model;
    let (mut as_touch, mut as_equal) = (meeting.how == b't', meeting.how == b'e');
    match meeting.how {
        b's' if include_start => {
            if meeting.arrival[1] == -1 {
                turn.set_union(sides.qj_p1() == -1);
            } else if meeting.arrival[0] == -1 {
                turn.set_union(sides.pj_q1() == 1);
            }
            turn.assign_and_correct(Method::Start, meeting);
            out.push(turn);
        }
        b'm' => {
            let (which, sides) = if meeting.arrival[1] == 1 {
                (0, sides)
            } else {
                (1, sides.swapped())
            };
            as_touch = is_nearly_touch(meeting, sides);
            if !as_touch {
                touch_interior(&mut turn, true, which, meeting, sides);
                out.push(turn);
            }
        }
        b'i' => {
            crosses(&mut turn, meeting);
            out.push(turn);
        }
        b'c' if meeting.opposite => collinear_opposite(&turn, meeting, sides, out, |_| ()),
        b'c' => {
            as_equal = meeting.arrival[0] == 0 || is_nearly_equal(meeting, sides);
            if !as_equal {
                collinear(&mut turn, meeting, sides);
                out.push(turn);
            }
        }
        _ => {}
    }
    if as_touch {
        touch(&mut turn, true, meeting, sides);
        out.push(turn);
    }
    if as_equal && !meeting.opposite {
        equal(&mut turn, true, meeting, sides);
        if meeting.how == b'c' {
            turn.method = Method::Collinear;
        }
        out.push(turn);
    }
}

/// `get_turn_info::apply`
pub(super) fn areal_turns_of(p: &SubRange, q: &SubRange, meeting: Meeting, model: &Turn, out: &mut Vec<Turn>) {
    let info = Info {
        sides: Sides { p, q },
        meeting,
    };
    areal_turns(&info, model, true, out);
}

/// `linear_intersections::ip_info`: what the lines do at a common point, and which ends it is.
#[derive(Clone, Copy, Default)]
struct End {
    ops: [Operation; 2],
    is_i: [bool; 2],
    is_j: [bool; 2],
}

/// `linear_intersections`
fn ends(info: &Info) -> [End; 2] {
    use Operation::{Blocked, Intersection, Union};
    let (m, p, q) = (&info.meeting, info.sides.p, info.sides.q);
    let is_last = [p.is_last, q.is_last];
    let mut ends = [End::default(); 2];
    if m.dir_a != 0 || m.dir_b != 0 {
        for i in 0..2 {
            let arrives = m.arrival[i] == 1;
            ends[0].ops[i] = if arrives && is_last[i] { Blocked } else { Union };
            (ends[0].is_i[i], ends[0].is_j[i]) = (m.arrival[i] == -1, arrives);
        }
        return ends;
    }
    let union_or_blocked = |i: usize| match m.arrival[i] {
        1 => Blocked,
        -1 => Union,
        _ if is_last[i] => Blocked,
        _ => Union,
    };
    if m.count != 2 {
        for i in 0..2 {
            ends[0].ops[i] = union_or_blocked(i);
            (ends[0].is_i[i], ends[0].is_j[i]) = (m.arrival[i] == -1, m.arrival[i] == 0);
        }
    } else if !m.opposite {
        ends[0].ops = [Intersection; 2];
        ends[1].ops = [union_or_blocked(0), union_or_blocked(1)];
        ends[0].is_i = [same_point(p.i, m.points[0]), same_point(q.i, m.points[0])];
        ends[1].is_j = m.arrival.map(|arrival| arrival != -1);
    } else {
        ends[0].ops = [Intersection, union_or_blocked(1)];
        ends[1].ops = [union_or_blocked(0), Intersection];
        ends[0].is_i[0] = m.arrival[1] != 1;
        ends[0].is_j[1] = m.arrival[1] != -1;
        ends[1].is_j[0] = m.arrival[0] != -1;
        ends[1].is_i[1] = m.arrival[0] != 1;
    }
    ends
}

/// `operations_of_equal`
fn operations_of_equal(side_px_q2: i32, side_px_q1: i32, side_qk_q1: i32) -> [Operation; 2] {
    use Operation::{Continue, Intersection, Union};
    if side_px_q2 == 0 && side_px_q1 == side_qk_q1 {
        return [Continue; 2];
    }
    let of_side = if opposite(side_px_q1, side_qk_q1) {
        side_px_q1
    } else {
        side_px_q2
    };
    if of_side != -1 {
        [Union, Intersection]
    } else {
        [Intersection, Union]
    }
}

/// `get_turn_info_for_endpoint` of two lines. True: the turn needs nothing else.
fn endpoint_of_lines(info: &Info, model: &Turn, enable_first: bool, out: &mut Vec<Turn>) -> bool {
    let (m, p, q) = (&info.meeting, info.sides.p, info.sides.q);
    if m.count == 0 || !p.is_first && !q.is_first && !p.is_last && !q.is_last {
        return false;
    }
    let ends = ends(info);
    let is_last_0 = one_endpoint(info, &ends[0], model, 0, enable_first, out);
    let ignore_0 = is_last_0 && (m.count == 1 || !m.opposite);
    if ends[1].ops[0] == Operation::None {
        return ignore_0;
    }
    let is_last_1 = one_endpoint(info, &ends[1], model, 1, enable_first, out);
    ignore_0 || is_last_1 && !m.opposite
}

/// `analyse_segment_and_assign_ip`
fn one_endpoint(info: &Info, end: &End, model: &Turn, index: usize, enable_first: bool, out: &mut Vec<Turn>) -> bool {
    let (m, sides) = (&info.meeting, info.sides);
    let ranges = [sides.p, sides.q];
    let first = [0, 1].map(|i| ranges[i].is_first && end.is_i[i]);
    let last = [0, 1].map(|i| ranges[i].is_last && end.is_j[i]);
    let (append_first, append_last) = (enable_first && (first[0] || first[1]), last[0] || last[1]);
    let mut ops = end.ops;
    if !append_first && !append_last {
        return false;
    }
    if !end_within(info, 0, end, first, last, &mut ops) {
        end_within(info, 1, end, first, last, &mut ops);
    }
    if ops[0] == Operation::None {
        return append_last;
    }
    let is_end = |i: usize| end.is_i[i] || end.is_j[i];
    let method = if is_end(0) && is_end(1) {
        Method::Touch
    } else {
        Method::TouchInterior
    };
    let mut assign = |ops: [Operation; 2], is_spike: [bool; 2]| {
        let mut turn = *model;
        turn.assign(method, m, index);
        for i in 0..2 {
            let op = &mut turn.ops[i];
            op.operation = ops[i];
            op.position = match () {
                () if first[i] => Position::Front,
                () if last[i] => Position::Back,
                () => Position::Middle,
            };
            if m.count > 1 {
                if !first[i] {
                    op.is_collinear = ops[i] != Operation::Intersection || is_spike[i];
                }
            } else if ops[i] == Operation::Blocked && ops[1 - i] == Operation::Intersection {
                op.is_collinear = true;
            }
        }
        out.push(turn);
    };
    let spike = (0..2).find(|&i| end.is_j[i] && m.count == 2 && info.is_spike(i));
    match spike {
        Some(i) => {
            for operation in [Operation::Blocked, Operation::Intersection] {
                ops[i] = operation;
                assign(ops, [i == 0, i == 1]);
            }
        }
        None => assign(ops, [false; 2]),
    }
    append_last
}

/// `handle_internal`: an end of line `which` lies within the other line. True: the operations are known.
fn end_within(
    info: &Info,
    which: usize,
    end: &End,
    first: [bool; 2],
    last: [bool; 2],
    ops: &mut [Operation; 2],
) -> bool {
    use Operation::{Blocked, Continue, Intersection, Union};
    let other = 1 - which;
    if first[other] || last[other] || !first[which] && !last[which] {
        return false;
    }
    if end.is_i[other] {
        *ops = [Operation::None; 2];
        return true;
    }
    if !end.is_j[other] {
        return false;
    }
    let (range, q) = if which == 0 {
        (info.sides.p, info.sides.q)
    } else {
        (info.sides.q, info.sides.p)
    };
    let p = if first[which] { range.j } else { range.i };
    let found = operations_of_equal(side(q.j, q.k, p), side(q.i, q.j, p), side(q.i, q.j, q.k));
    let usual = if first[which] { Union } else { Blocked };
    if found == [Continue; 2] && !(ops[which] == usual && ops[other] == Union && info.is_spike(other)) {
        if first[which] {
            ops[which] = Intersection;
            ops[other] = if info.meeting.opposite { Union } else { Intersection };
        } else {
            ops[which] = Blocked;
            ops[other] = if info.meeting.count > 1 { Union } else { Intersection };
        }
    }
    true
}

/// `replace_method_and_operations_tm` of two lines
fn replace_operations_of_lines(turn: &mut Turn) {
    use Operation::{Blocked, Continue, Intersection, Union};
    if turn.both(Blocked) {
        turn.method = if turn.method == Method::Touch {
            Method::Equal
        } else {
            Method::Collinear
        };
        turn.set_both(Continue);
        return;
    }
    for op in &mut turn.ops {
        op.operation = match op.operation {
            Continue | Blocked => Intersection,
            Intersection => Union,
            operation => operation,
        };
    }
    if turn.method == Method::Error {
        turn.method = Method::TouchInterior;
        turn.set_both(Union);
    }
}

/// `turn_transformer_ec` of two lines
fn transform_lines(turn: &mut Turn, method: Method) {
    use Operation::{Blocked, Intersection, Union};
    for op in &mut turn.ops {
        op.operation = match op.operation {
            Blocked => Intersection,
            Intersection => Union,
            operation => operation,
        };
    }
    if turn.has(Intersection) || turn.has(Union) {
        turn.method = method;
    }
    for op in &mut turn.ops {
        op.is_collinear = op.operation != Intersection;
    }
}

/// `get_turn_info_linear_linear`
fn linear_turns(info: &Info, model: &Turn, out: &mut Vec<Turn>) {
    use Operation::{Blocked, Continue, None, Union};
    let (m, sides) = (&info.meeting, info.sides);
    let mut turn = *model;
    match m.how {
        b'a' | b'f' | b's' => {
            endpoint_of_lines(info, model, true, out);
        }
        b'm' if !endpoint_of_lines(info, model, false, out) => {
            if m.arrival[1] == 1 {
                touch_interior(&mut turn, false, 0, m, sides);
            } else {
                touch_interior(&mut turn, false, 1, m, sides.swapped());
            }
            for i in 0..2 {
                if turn.ops[i].operation == Blocked {
                    turn.ops[1 - i].is_collinear = true;
                }
            }
            replace_operations_of_lines(&mut turn);
            out.push(turn);
        }
        b'i' => {
            crosses(&mut turn, m);
            turn.set_both(Union);
            out.push(turn);
        }
        b't' if !endpoint_of_lines(info, model, false, out) => {
            touch(&mut turn, false, m, sides);
            let blocked = (0..2).find(|&i| turn.ops[i].operation == Blocked);
            if turn.both(Blocked) {
                if info.is_spike(0) && info.is_spike(1) {
                    turn.set_both(Union);
                } else {
                    turn.ops.iter_mut().for_each(|op| op.is_collinear = true);
                }
            } else if let Some(i) = blocked {
                let sides = if i == 0 { sides } else { sides.swapped() };
                match () {
                    () if !info.is_spike(i) => turn.ops[1 - i].is_collinear = true,
                    () if sides.qk_p1() == 0 => turn.ops[i].is_collinear = true,
                    () => turn.ops[i].operation = Union,
                }
            } else if turn.both(Continue) {
                if sides.pk_q1() == -sides.qk_q1() && info.is_spike(0) {
                    turn.set_both(Union);
                }
            } else if turn.both(None) {
                let is_spike = [info.is_spike(0), info.is_spike(1)];
                if is_spike[0] || is_spike[1] {
                    turn.set_both(Union);
                    for (i, on_line) in [(0, sides.pk_q2() == 0), (1, sides.qk_p2() == 0)] {
                        if on_line {
                            turn.ops[i].operation = Continue;
                            turn.ops[i].is_collinear |= is_spike[i];
                        }
                    }
                }
            }
            replace_operations_of_lines(&mut turn);
            if !opposite_spikes_of_lines(&mut turn, info, true, out) {
                out.push(turn);
            }
        }
        b'e' if !endpoint_of_lines(info, model, true, out) && !m.opposite => {
            equal(&mut turn, false, m, sides);
            let spike = if turn.both(Continue) { Continue } else { Union };
            transform_lines(&mut turn, Method::Touch);
            if !collinear_spikes_of_lines(&mut turn, info, Method::Touch, spike, out) {
                out.push(turn);
            }
        }
        b'c' if !endpoint_of_lines(info, model, true, out) => {
            turn.ops.iter_mut().for_each(|op| op.is_collinear = true);
            if m.opposite {
                opposite_spikes_of_lines(&mut turn, info, false, out);
                collinear_opposite(&turn, m, sides, out, |turn| {
                    transform_lines(turn, Method::TouchInterior)
                });
                return;
            }
            let (method, spike) = if m.arrival[0] == 0 {
                equal(&mut turn, false, m, sides);
                (Method::Touch, if turn.both(Continue) { Continue } else { Union })
            } else {
                collinear(&mut turn, m, sides);
                (Method::TouchInterior, Continue)
            };
            transform_lines(&mut turn, method);
            if !collinear_spikes_of_lines(&mut turn, info, method, spike, out) {
                out.push(turn);
            }
        }
        b'0' => {
            // `only_convert`
            turn.assign(Method::None, m, 0);
            turn.set_both(Continue);
            let ends = [(0, sides.p), (1, sides.q)];
            let at = ends.into_iter().find_map(|(i, range)| match () {
                () if range.is_first && same_point(range.i, turn.point) => Some((i, Position::Front)),
                () if range.is_last && same_point(range.j, turn.point) => Some((i, Position::Back)),
                () => Option::None,
            });
            if let Some((i, position)) = at {
                turn.ops[i].position = position;
            }
            out.push(turn);
        }
        _ => {}
    }
}

/// `append_collinear_spikes` of two lines
fn collinear_spikes_of_lines(
    turn: &mut Turn,
    info: &Info,
    method: Method,
    spike: Operation,
    out: &mut Vec<Turn>,
) -> bool {
    use Operation::{Blocked, Continue, Intersection, Union};
    let is_spike = [0, 1].map(|i| turn.ops[i].operation == spike && info.is_spike(i));
    if is_spike == [false; 2] || is_spike == [true; 2] && turn.method == Method::Equal && turn.both(Continue) {
        return false;
    }
    turn.method = method;
    for operation in [Blocked, Intersection] {
        for i in 0..2 {
            turn.ops[i].operation = if is_spike[i] { operation } else { Union };
        }
        out.push(*turn);
    }
    true
}

/// `append_opposite_spikes` of two lines
fn opposite_spikes_of_lines(turn: &mut Turn, info: &Info, of_touch: bool, out: &mut Vec<Turn>) -> bool {
    use Operation::{Blocked, Continue, Intersection};
    let is_spike =
        [0, 1].map(|i| (!of_touch || matches!(turn.ops[i].operation, Continue | Intersection)) && info.is_spike(i));
    let mut is_done = false;
    for i in (0..2).filter(|&i| is_spike[i]) {
        if !of_touch && info.meeting.arrival[i] != 1 {
            continue;
        }
        turn.ops[i].is_collinear = true;
        turn.ops[1 - i].is_collinear = false;
        if of_touch {
            turn.method = Method::Touch;
        } else {
            turn.assign(Method::TouchInterior, &info.meeting, 1 - i);
        }
        turn.ops[1 - i].operation = Intersection;
        for operation in [Blocked, Intersection] {
            turn.ops[i].operation = operation;
            out.push(*turn);
        }
        is_done = true;
    }
    is_done
}

/// `turn_transformer_ec` of a line and a ring
fn transform_linear_areal(turn: &mut Turn, method: Method, is_front: bool) {
    use Operation::{Blocked, Continue, Intersection, Union};
    if is_front || turn.has(Intersection) || turn.has(Union) {
        turn.method = method;
    }
    turn.ops[0].is_collinear = turn.ops[0].operation != Blocked;
    if turn.ops[0].operation == Blocked {
        turn.ops[0].operation = Continue;
    }
    turn.ops[1].operation = match turn.ops[1].operation {
        Blocked => Continue,
        Intersection => Union,
        operation => operation,
    };
}

/// `replace_method_and_operations_tm` of a line and a ring
fn replace_operations_linear_areal(turn: &mut Turn) {
    use Operation::{Blocked, Continue, Intersection, Union};
    if turn.both(Blocked) {
        turn.method = if turn.method == Method::Touch {
            Method::Equal
        } else {
            Method::Collinear
        };
    }
    if turn.ops[0].operation == Blocked {
        turn.ops[0].operation = Continue;
    }
    turn.ops[1].operation = match turn.ops[1].operation {
        Blocked => Continue,
        Intersection => Union,
        operation => operation,
    };
    if turn.method == Method::Error {
        turn.method = Method::TouchInterior;
        turn.set_both(Union);
    }
}

/// `calculate_spike_operation`: into or out of the area.
fn spike_operation(operation: &mut Operation, info: &Info) -> bool {
    use Operation::{Intersection, Union};
    if !matches!(*operation, Union | Intersection) || !info.is_spike(0) {
        return false;
    }
    let sides = info.sides;
    let (pk_q1, qk_q1) = (sides.pk_q1(), sides.qk_q1());
    let (mut going_in, mut going_out) = (pk_q1 < 0, pk_q1 > 0);
    if same_point(sides.p.j, sides.q.j) {
        if qk_q1 < 0 && !going_out {
            let pk_q2 = sides.pk_q2();
            (going_in, going_out) = (pk_q1 < 0 && pk_q2 < 0, pk_q1 > 0 || pk_q2 > 0);
        } else if qk_q1 > 0 && !going_in {
            let pk_q2 = sides.pk_q2();
            (going_in, going_out) = (pk_q1 < 0 || pk_q2 < 0, pk_q1 > 0 && pk_q2 > 0);
        }
    }
    if going_in {
        *operation = Intersection;
    } else if going_out {
        *operation = Union;
    }
    going_in || going_out
}

/// `get_turn_info_for_endpoint` of a line and a ring
fn endpoint_linear_areal(info: &Info, model: &Turn, enable_first: bool, out: &mut Vec<Turn>) -> bool {
    use Operation::{Blocked, Continue, Union};
    let (m, p, q) = (&info.meeting, info.sides.p, info.sides.q);
    if m.count == 0 || !p.is_first && !p.is_last {
        return false;
    }
    let ends = ends(info);
    let of_line = |point: Point, at_end: bool| {
        if at_end {
            operations_of_equal(side(q.j, q.k, point), side(q.i, q.j, point), side(q.i, q.j, q.k))
        } else {
            let side = side(q.i, q.j, point);
            operations_of_equal(side, side, 0)
        }
    };
    let method = |at_end: bool| if at_end { Method::Touch } else { Method::TouchInterior };
    let mut is_first_handled = false;
    if enable_first && p.is_first && ends[0].is_i[0] && !ends[0].is_i[1] {
        let mut turn = *model;
        let at_end = ends[0].is_j[1];
        if m.opposite {
            [turn.ops[0].operation, turn.ops[1].operation] = [Continue, Union];
            turn.method = method(at_end);
        } else {
            [turn.ops[0].operation, turn.ops[1].operation] = of_line(p.j, at_end);
            transform_linear_areal(&mut turn, method(at_end), true);
        }
        turn.assign(turn.method, m, 0);
        turn.ops[0].position = Position::Front;
        turn.ops[0].is_collinear = false;
        out.push(turn);
        is_first_handled = true;
    }
    let end = &ends[(m.count > 1) as usize];
    if p.is_last && end.is_j[0] && !end.is_i[1] {
        let mut turn = *model;
        if m.count > 1 {
            turn.ops[0].is_collinear = true;
            turn.ops[1].operation = if m.opposite { Continue } else { Union };
        } else {
            [turn.ops[0].operation, turn.ops[1].operation] = of_line(p.i, end.is_j[1]);
            transform_linear_areal(&mut turn, Method::None, false);
            turn.ops[0].is_collinear = turn.both(Continue);
        }
        turn.ops[0].operation = Blocked;
        turn.ops[0].position = Position::Back;
        turn.assign(method(end.is_j[1]), m, (m.count > 1) as usize);
        out.push(turn);
        return !(m.opposite && m.count > 1) || is_first_handled;
    }
    false
}

/// `get_turn_info_linear_areal`
fn linear_areal_turns(info: &Info, model: &Turn, out: &mut Vec<Turn>) {
    use Operation::{Blocked, Continue, Intersection, None, Union};
    let (m, sides) = (&info.meeting, info.sides);
    let mut turn = *model;
    // `append_opposite_spikes`, `append_collinear_spikes`
    let push_spike = |turn: &mut Turn, other: Operation, out: &mut Vec<Turn>| {
        turn.ops[1].operation = other;
        for operation in [Blocked, Continue] {
            turn.ops[0].operation = operation;
            out.push(*turn);
        }
    };
    match m.how {
        b'a' | b'f' | b's' => {
            endpoint_linear_areal(info, model, true, out);
        }
        b'm' if !endpoint_linear_areal(info, model, false, out) => {
            if m.arrival[1] == 1 {
                touch_interior(&mut turn, false, 0, m, sides);
            } else {
                touch_interior(&mut turn, false, 1, m, sides.swapped());
            }
            turn.ops[0].is_collinear |= turn.ops[1].operation == Blocked;
            replace_operations_linear_areal(&mut turn);
            spike_operation(&mut turn.ops[0].operation, info);
            out.push(turn);
        }
        b'i' => {
            crosses(&mut turn, m);
            turn.ops[1].operation = Union;
            out.push(turn);
        }
        b't' if !endpoint_linear_areal(info, model, false, out) => {
            touch(&mut turn, false, m, sides);
            turn.ops[0].is_collinear |= turn.ops[1].operation == Blocked;
            if turn.ops[0].operation == Blocked {
                if info.is_spike(0) {
                    if sides.qk_p1() == 0 {
                        turn.ops[0].is_collinear = true;
                    } else {
                        turn.ops[0].operation = Union;
                    }
                }
            } else if turn.both(Continue) {
                if sides.pk_q1() == -sides.qk_q1() && info.is_spike(0) {
                    turn.set_both(Union);
                }
            } else if turn.both(None) && info.is_spike(0) {
                turn.set_union(false);
                if sides.pk_q2() == 0 {
                    turn.ops[0].operation = Continue;
                    turn.ops[0].is_collinear = true;
                }
            }
            replace_operations_linear_areal(&mut turn);
            let ignore_spike = spike_operation(&mut turn.ops[0].operation, info);
            let may_be_spike = matches!(turn.ops[0].operation, Continue | Intersection);
            if !ignore_spike && may_be_spike && info.is_spike(0) {
                turn.ops[0].is_collinear = true;
                turn.method = Method::Touch;
                push_spike(&mut turn, Continue, out);
            } else {
                out.push(turn);
            }
        }
        b'e' if !endpoint_linear_areal(info, model, true, out) && !m.opposite => {
            equal(&mut turn, false, m, sides);
            transform_linear_areal(&mut turn, Method::Touch, false);
            push_collinear(turn, info, Method::Touch, true, out, push_spike);
        }
        b'c' if !endpoint_linear_areal(info, model, true, out) => {
            turn.ops[0].is_collinear = true;
            if m.opposite {
                if m.arrival[0] == 1 && info.is_spike(0) {
                    turn.assign(Method::TouchInterior, m, 1);
                    push_spike(&mut turn, Continue, out);
                }
                let change = |turn: &mut Turn| transform_linear_areal(turn, Method::TouchInterior, false);
                collinear_opposite(&turn, m, sides, out, change);
                return;
            }
            let is_equal = m.arrival[0] == 0;
            let method = if is_equal {
                equal(&mut turn, false, m, sides);
                Method::Touch
            } else {
                collinear(&mut turn, m, sides);
                Method::TouchInterior
            };
            transform_linear_areal(&mut turn, method, false);
            push_collinear(turn, info, method, is_equal, out, push_spike);
        }
        _ => {}
    }
}

/// `append_collinear_spikes` of a line and a ring, or the turn itself
fn push_collinear(
    mut turn: Turn,
    info: &Info,
    method: Method,
    is_equal: bool,
    out: &mut Vec<Turn>,
    push_spike: impl Fn(&mut Turn, Operation, &mut Vec<Turn>),
) {
    use Operation::{Continue, Intersection, Union};
    let operation = turn.ops[0].operation;
    let may_be_spike = if is_equal {
        matches!(operation, Union | Intersection)
    } else {
        operation == Continue
    };
    if may_be_spike && info.is_spike(0) {
        turn.method = method;
        push_spike(&mut turn, Union, out);
    } else {
        out.push(turn);
    }
}

/// `section`: segments of a ring or line that run in one direction.
pub(super) struct Section {
    /// Of a buffer, the source is the piece.
    pub ring: RingId,
    pub directions: [i32; 2],
    pub bounds: Mbr,
    pub begin: usize,
    pub end: usize,
    /// How many points the whole ring has
    range_count: usize,
    pub is_duplicate: bool,
    is_first: bool,
    is_last: bool,
}

/// `sectionalize`
fn sections(view: &View, source: usize) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for (n, rings) in view.parts.iter().enumerate() {
        for (k, ring) in rings.iter().enumerate().filter(|(_, ring)| ring.len() > 1) {
            let id = RingId {
                source: source as isize,
                multi: if view.is_multi { n as isize } else { -1 },
                ring: k as isize - 1,
            };
            sectionalize(ring, id, 2, &mut sections);
        }
    }
    enlarge(&mut sections);
    sections
}

/// `sectionalize_part`, by the direction in x, or in x and y
pub(super) fn sectionalize(points: &[Point], id: RingId, dimensions: usize, sections: &mut Vec<Section>) {
    const MAX_COUNT: usize = 10;
    let begin = sections.len();
    let mut is_first = true;
    for (index, w) in points.windows(2).enumerate() {
        let direction = |a: f64, b: f64| (b > a) as i32 - (b < a) as i32;
        let mut directions = [direction(w[0].x, w[1].x), direction(w[0].y, w[1].y)];
        if dimensions == 1 {
            directions[1] = 0;
        }
        let is_duplicate = directions[0] == 0 && same_point(w[0], w[1]);
        if is_duplicate {
            directions = [-99; 2];
        }
        let goes_on = sections[begin..]
            .last()
            .is_some_and(|s| s.directions == directions && s.end - s.begin <= MAX_COUNT);
        if !goes_on {
            sections.push(Section {
                ring: id,
                directions,
                bounds: Mbr::default(),
                begin: index,
                end: index,
                range_count: points.len(),
                is_duplicate,
                is_first: is_first && !is_duplicate,
                is_last: false,
            });
            is_first &= is_duplicate;
        }
        let section = sections.last_mut().expect("there is one");
        section.bounds.add(w[0]);
        section.bounds.add(w[1]);
        section.end = index + 1;
    }
    if let Some(last) = sections[begin..].iter_mut().rev().find(|s| !s.is_duplicate) {
        last.is_last = true;
    }
}

/// `enlarge_sections`
pub(super) fn enlarge(sections: &mut [Section]) {
    // `corner_by_epsilon` hands its factor of 1000 on for x alone.
    for section in sections {
        section.bounds = widened(&section.bounds, 1000.0);
    }
}

/// How few boxes are compared each with each
const MIN_ELEMENTS: usize = 16;

fn halves(bounds: &Mbr, by_x: bool) -> [Mbr; 2] {
    let (mut lower, mut upper) = (*bounds, *bounds);
    if by_x {
        lower.xmax = (bounds.xmin + bounds.xmax) / 2.0;
        upper.xmin = lower.xmax;
    } else {
        lower.ymax = (bounds.ymin + bounds.ymax) / 2.0;
        upper.ymin = lower.ymax;
    }
    [lower, upper]
}

fn bounds_of<'a>(boxes: impl Iterator<Item = &'a Mbr>) -> Mbr {
    let mut bounds = Mbr::default();
    boxes.for_each(|b| bounds.join(b));
    bounds
}

/// What is divided: a box round each, and whether one has a point in a rectangle (`OverlapsPolicy`)
#[derive(Clone, Copy)]
pub(super) struct Items<'a> {
    pub boxes: &'a [Mbr],
    pub overlaps: &'a dyn Fn(&Mbr, usize) -> bool,
}

/// The items in the lower half alone, in the upper half alone, and in both (`divide_into_subsets`).
fn divide(halves: &[Mbr; 2], items: &Items, input: &[usize]) -> [Vec<usize>; 3] {
    let mut sets = [Vec::new(), Vec::new(), Vec::new()];
    for &i in input {
        match ((items.overlaps)(&halves[0], i), (items.overlaps)(&halves[1], i)) {
            (true, true) => sets[2].push(i),
            (true, false) => sets[0].push(i),
            (false, true) => sets[1].push(i),
            (false, false) => {}
        }
    }
    sets
}

/// What `partition` calls for two boxes that may meet
type Visit<'a> = dyn FnMut(usize, usize) + 'a;

/// `partition_one_range`
fn partition_one(bounds: &Mbr, items: &Items, input: &[usize], level: usize, visit: &mut Visit) {
    if input.len() < MIN_ELEMENTS || level > 100 {
        for (n, &i) in input.iter().enumerate().take_while(|_| !is_stopped()) {
            input[n + 1..].iter().for_each(|&j| visit(i, j));
        }
        return;
    }
    if is_stopped() {
        return;
    }
    let halves = halves(bounds, level % 2 == 1);
    let [lower, upper, both] = divide(&halves, items, input);
    if !both.is_empty() {
        let of_both = bounds_of(both.iter().map(|&i| &items.boxes[i]));
        partition_one(&of_both, items, &both, level + 1, visit);
        for half in [&lower, &upper] {
            if both.len() >= MIN_ELEMENTS && half.len() >= MIN_ELEMENTS && level < 100 {
                partition_two(&of_both, [items; 2], [&both, half], level + 1, visit);
            } else {
                visit_all(&both, half, visit);
            }
        }
    }
    partition_one(&halves[0], items, &lower, level + 1, visit);
    partition_one(&halves[1], items, &upper, level + 1, visit);
}

/// `handle_two`
fn visit_all(a: &[usize], b: &[usize], visit: &mut Visit) {
    let wanted = a.iter().take_while(|_| !is_stopped());
    wanted.for_each(|&i| b.iter().for_each(|&j| visit(i, j)));
}

/// `partition_two_ranges`; `level` counts from 1 and says by what is halved.
fn partition_two(bounds: &Mbr, items: [&Items; 2], input: [&[usize]; 2], level: usize, visit: &mut Visit) {
    if is_stopped() {
        return;
    }
    let halves = halves(bounds, level % 2 == 1);
    let [lower_1, upper_1, both_1] = divide(&halves, items[0], input[0]);
    let [lower_2, upper_2, both_2] = divide(&halves, items[1], input[1]);
    let many = |sets: &[&Vec<usize>]| level < 100 && sets.iter().all(|set| set.len() >= MIN_ELEMENTS);
    let of_set = |set: &[usize], which: usize| bounds_of(set.iter().map(|&i| &items[which].boxes[i]));
    let mut next = |bounds: Option<&Mbr>, a: &[usize], b: &[usize]| match bounds {
        Some(bounds) => partition_two(bounds, items, [a, b], level + 1, visit),
        None => visit_all(a, b, visit),
    };
    if !both_1.is_empty() {
        let mut of_both = of_set(&both_1, 0);
        of_both.join(&of_set(&both_2, 1));
        next(many(&[&both_1, &both_2]).then_some(&of_both), &both_1, &both_2);
        let bounds = many(&[&lower_2, &upper_2, &both_1]).then(|| of_set(&both_1, 0));
        next(bounds.as_ref(), &both_1, &lower_2);
        next(bounds.as_ref(), &both_1, &upper_2);
    }
    if !both_2.is_empty() {
        let bounds = many(&[&lower_1, &upper_1, &both_2]).then(|| of_set(&both_2, 1));
        next(bounds.as_ref(), &lower_1, &both_2);
        next(bounds.as_ref(), &upper_1, &both_2);
    }
    next(many(&[&lower_1, &lower_2]).then_some(&halves[0]), &lower_1, &lower_2);
    next(many(&[&upper_1, &upper_2]).then_some(&halves[1]), &upper_1, &upper_2);
}

/// `partition::apply` of two lists
pub(super) fn partition(a: &Items, b: &Items, visit: &mut Visit) {
    let (all_a, all_b) = (Vec::from_iter(0..a.boxes.len()), Vec::from_iter(0..b.boxes.len()));
    if all_a.len() > MIN_ELEMENTS && all_b.len() > MIN_ELEMENTS {
        let bounds = bounds_of(a.boxes.iter().chain(b.boxes));
        partition_two(&bounds, [a, b], [&all_a, &all_b], 1, visit);
    } else {
        visit_all(&all_a, &all_b, visit);
    }
}

/// `partition::apply` of one list with itself
pub(super) fn partition_self(boxes: &[Mbr], visit: &mut Visit) {
    let all = Vec::from_iter(0..boxes.len());
    if boxes.len() > MIN_ELEMENTS {
        let overlaps = |half: &Mbr, i: usize| half.intersects(&boxes[i]);
        let items = Items {
            boxes,
            overlaps: &overlaps,
        };
        partition_one(&bounds_of(boxes.iter()), &items, &all, 1, visit);
    } else {
        for &i in &all {
            all[i + 1..].iter().for_each(|&j| visit(i, j));
        }
    }
}

/// `get_start_point_iterator`, `exceeding`: the segments of a section from where it reaches another box to where it leaves it.
fn within<'a>(section: &'a Section, ring: &'a [Point], other: &'a Mbr) -> impl Iterator<Item = usize> + 'a {
    let direction = section.directions[0];
    let is_before = move |p: Point| direction == 1 && p.x < other.xmin || direction == -1 && p.x > other.xmax;
    let is_behind = move |p: Point| direction == 1 && p.x > other.xmax || direction == -1 && p.x < other.xmin;
    (section.begin..section.end)
        .skip_while(move |&i| is_before(ring[i + 1]))
        .take_while(move |&i| !is_behind(ring[i]))
}

/// The segment with a number, and the next point that is another one.
fn sub_range(view: &View, section: &Section, ring: &[Point], index: usize) -> SubRange {
    let is_last = !view.is_areal && section.is_last && index + 1 >= section.end;
    let (n, j) = (ring.len(), ring[index + 1]);
    // The last point of a ring is its first.
    let next = |at: usize| if at + 1 < n { at + 1 } else { 1 };
    let mut k = next(index + 1);
    if !is_last {
        for _ in 0..section.range_count {
            if !same_point(j, ring[k]) {
                break;
            }
            k = next(k);
        }
    }
    SubRange {
        i: ring[index],
        j,
        k: ring[k.min(n - 1)],
        is_first: !view.is_areal && section.is_first && index == section.begin,
        is_last,
    }
}

/// `get_turns_in_sections`
fn turns_in_sections(views: [&View; 2], sections: [&Section; 2], policy: Policy, out: &mut Vec<Turn>) {
    let [a, b] = sections;
    if [a, b]
        .iter()
        .any(|s| s.is_duplicate && s.end - s.begin + 1 < s.range_count)
        || !a.bounds.intersects(&b.bounds)
    {
        return;
    }
    let rings = [views[0].ring(a.ring), views[1].ring(b.ring)];
    for i in within(a, rings[0], &b.bounds) {
        let mut p = None;
        for j in within(b, rings[1], &a.bounds) {
            let [p1, p2] = [rings[0][i], rings[0][i + 1]];
            let meeting = meet(p1, p2, rings[1][j], rings[1][j + 1]);
            if meeting.how == b'd' {
                continue;
            }
            let mut model = Turn::default();
            for (op, (ring, segment)) in model.ops.iter_mut().zip([(a.ring, i), (b.ring, j)]) {
                op.seg_id = SegmentId {
                    ring,
                    piece: 0,
                    segment: segment as isize,
                };
            }
            if policy == Policy::Points {
                for &point in &meeting.points[..meeting.count] {
                    out.push(Turn { point, ..model });
                }
                continue;
            }
            let p = p.get_or_insert_with(|| sub_range(views[0], a, rings[0], i));
            let q = sub_range(views[1], b, rings[1], j);
            let info = Info {
                sides: Sides { p, q: &q },
                meeting,
            };
            match policy {
                Policy::Areal { include_start } => areal_turns(&info, &model, include_start, out),
                Policy::Linear => linear_turns(&info, &model, out),
                _ => linear_areal_turns(&info, &model, out),
            }
        }
    }
}

/// `get_turns`
pub(super) fn get_turns(views: &[View; 2], policy: Policy) -> Vec<Turn> {
    // `reverse_dispatch`: a polygon is asked before several.
    let order = if policy.is_areal() && views[0].is_multi && !views[1].is_multi {
        [1, 0]
    } else {
        [0, 1]
    };
    let sections = order.map(|source| sections(&views[source], source));
    let boxes = [0, 1].map(|i| sections[i].iter().map(|s| s.bounds).collect::<Vec<_>>());
    let mut turns = Vec::new();
    let overlaps = [0, 1].map(|n| {
        let boxes = &boxes[n];
        move |half: &Mbr, i: usize| half.intersects(&boxes[i])
    });
    let items = [0, 1].map(|n| Items {
        boxes: &boxes[n],
        overlaps: &overlaps[n],
    });
    partition(&items[0], &items[1], &mut |i, j| {
        let views = order.map(|source| &views[source]);
        turns_in_sections(views, [&sections[0][i], &sections[1][j]], policy, &mut turns);
    });
    turns
}

/// `self_turns`: of the rings of a geometry with each other
pub(super) fn self_turns(views: &[View; 2], source: usize, turns: &mut Vec<Turn>) {
    let view = &views[source];
    let sections = sections(view, source);
    let boxes: Vec<Mbr> = sections.iter().map(|s| s.bounds).collect();
    partition_self(&boxes, &mut |i, j| {
        if !sections[i].is_duplicate && !sections[j].is_duplicate {
            let policy = Policy::Areal { include_start: true };
            turns_in_sections([view; 2], [&sections[i], &sections[j]], policy, turns);
        }
    });
}
