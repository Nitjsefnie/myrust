// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: strategies/cartesian/intersection.hpp, policies/relate/, policies/robustness/segment_ratio.hpp.

//! Where two segments meet, and how.

use super::{equals, equals_by, same_point, side};
use crate::Point;

/// `segment_ratio`: a place on a segment, 0 at its begin and 1 at its end.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ratio {
    numerator: f64,
    denominator: f64,
    approximation: f64,
}

const SCALE: f64 = 1_000_000.0;

impl Ratio {
    pub(super) const ZERO: Ratio = Ratio {
        numerator: 0.0,
        denominator: 1.0,
        approximation: 0.0,
    };
    pub(super) const ONE: Ratio = Ratio {
        numerator: 1.0,
        denominator: 1.0,
        approximation: SCALE,
    };

    fn new(numerator: f64, denominator: f64) -> Ratio {
        let sign = if denominator < 0.0 { -1.0 } else { 1.0 };
        let (numerator, denominator) = (sign * numerator, sign * denominator);
        let approximation = if denominator == 0.0 {
            0.0
        } else {
            numerator * SCALE / denominator
        };
        Ratio {
            numerator,
            denominator,
            approximation,
        }
    }

    pub(super) fn is_zero(self) -> bool {
        equals(self.numerator, 0.0)
    }

    pub(super) fn is_one(self) -> bool {
        equals(self.numerator, self.denominator)
    }

    fn is_on_segment(self) -> bool {
        self.numerator >= 0.0 && self.numerator <= self.denominator
    }

    /// `edge_value`: 0 in the middle, 1 at an end.
    fn edge_value(self) -> f64 {
        (2.0 * (0.5 - self.approximation / SCALE).abs()).min(1.0)
    }

    fn is_close_to(self, other: Ratio) -> bool {
        (self.approximation - other.approximation).abs() < 50.0
    }

    fn value(self) -> f64 {
        self.numerator / self.denominator
    }

    pub(super) fn is_less(self, other: Ratio) -> bool {
        if !self.is_close_to(other) {
            return self.approximation < other.approximation;
        }
        let (a, b) = (self.value(), other.value());
        !equals(a, b) && a < b
    }

    pub(super) fn is_equal(self, other: Ratio) -> bool {
        self.is_close_to(other) && equals(self.value(), other.value())
    }
}

/// `segment_intersection_points` and `direction_type`
#[derive(Clone, Copy, Debug)]
pub(super) struct Meeting {
    /// a: one ends where the other begins; c: collinear; d: apart; e: equal; f, t: both begin or end there; i: crossing; m: an end in the
    /// middle of the other; s: a begin there; 0: a segment is a point.
    pub how: u8,
    pub opposite: bool,
    pub count: usize,
    pub points: [Point; 2],
    /// Where they are on the first and on the second segment
    pub fractions: [[Ratio; 2]; 2],
    pub dir_a: i32,
    pub dir_b: i32,
    /// 1: the segment arrives there; -1: it leaves; 0: neither, or the end is one of the other segment, too.
    pub arrival: [i32; 2],
    /// The begin and the end of each segment, seen from the other
    pub sides: [[i32; 2]; 2],
}

impl Meeting {
    fn new(how: u8) -> Meeting {
        Meeting {
            how,
            opposite: false,
            count: 0,
            points: [Point::default(); 2],
            fractions: [[Ratio::ZERO; 2]; 2],
            dir_a: 0,
            dir_b: 0,
            arrival: [0; 2],
            sides: [[0; 2]; 2],
        }
    }

    fn of_point(point: Point, on: [Ratio; 2]) -> Meeting {
        let mut meeting = Meeting::new(b'0');
        meeting.count = 1;
        meeting.points[0] = point;
        meeting.fractions[0] = on;
        meeting
    }

    /// `segments_direction::segments_crosses`
    fn set_direction(&mut self, sides: [[i32; 2]; 2]) {
        let on = sides.map(|ends| ends.map(|side| side == 0));
        let sign = |side: i32| if side == 1 { 1 } else { -1 };
        let (how, arrival, dir_a, dir_b) = match on {
            [[true, _], [true, _]] => (b'f', [-1, -1], -sign(sides[1][1]), sign(sides[1][1])),
            [[_, true], [_, true]] => (b't', [1, 1], -sign(sides[1][0]), sign(sides[1][0])),
            [[_, true], [true, _]] => (b'a', [1, -1], sign(sides[1][1]), sign(sides[1][1])),
            [[true, _], [_, true]] => (b'a', [-1, 1], sign(sides[1][0]), sign(sides[1][0])),
            [_, [true, _]] => (b's', [0, -1], -sign(sides[1][1]), sign(sides[1][1])),
            [[true, _], _] => (b's', [-1, 0], -sign(sides[1][1]), sign(sides[1][1])),
            [_, [_, true]] => (b'm', [0, 1], sign(sides[0][1]), sign(sides[0][1])),
            [[_, true], _] => (b'm', [1, 0], sign(sides[1][1]), sign(sides[1][1])),
            _ => (b'i', [-1, -1], -sign(sides[1][1]), sign(sides[1][1])),
        };
        (self.how, self.arrival, self.dir_a, self.dir_b, self.sides) = (how, arrival, dir_a, dir_b, sides);
    }
}

/// `disjoint_by_range`
fn apart(a: f64, b: f64, c: f64, d: f64) -> bool {
    let smaller = |a: f64, b: f64| a < b && !equals(a, b);
    smaller(a.max(b), c.min(d)) || smaller(c.max(d), a.min(b))
}

/// `assign_if_exceeds`: a point that rounding put beyond an end of a segment becomes that end.
fn keep_on(point: &mut Point, a: Point, b: Point) {
    let smaller = |a: f64, b: f64| a < b && !equals(a, b);
    let beyond = |c: f64, from: f64, to: f64| from < to && smaller(c, from) || from > to && smaller(from, c);
    for (from, to) in [(a, b), (b, a)] {
        if beyond(point.x, from.x, to.x) || beyond(point.y, from.y, to.y) {
            *point = from;
            return;
        }
    }
}

/// `cartesian_segments::apply`
pub(super) fn meet(p1: Point, p2: Point, q1: Point, q2: Point) -> Meeting {
    let apart_ = Meeting::new(b'd');
    let (p_is_point, q_is_point) = (same_point(p1, p2), same_point(q1, q2));
    if p_is_point && q_is_point {
        return if same_point(p1, q2) {
            Meeting::of_point(p1, [Ratio::ZERO; 2])
        } else {
            apart_
        };
    }
    if apart(p1.x, p2.x, q1.x, q2.x) || apart(p1.y, p2.y, q1.y, q2.y) {
        return apart_;
    }
    let of_p = [side(q1, q2, p1), side(q1, q2, p2)];
    if of_p[0] * of_p[1] == 1 {
        return apart_;
    }
    let of_q = [side(p1, p2, q1), side(p1, p2, q2)];
    if of_q[0] * of_q[1] == 1 {
        return apart_;
    }
    let mut sides = [of_p, of_q];
    let (dx_a, dy_a, dx_b, dy_b) = (p2.x - p1.x, p2.y - p1.y, q2.x - q1.x, q2.y - q1.y);
    let (mut ra, mut rb) = (Ratio::ZERO, Ratio::ZERO);
    if sides != [[0; 2]; 2] {
        let (wx, wy) = (p1.x - q1.x, p1.y - q1.y);
        let (numerator_a, denominator_a) = (dx_b * wy - dy_b * wx, dx_a * dy_b - dy_a * dx_b);
        let (wx, wy) = (q1.x - p1.x, q1.y - p1.y);
        let (numerator_b, denominator_b) = (dx_a * wy - dy_a * wx, dx_b * dy_a - dy_b * dx_a);
        let factor = dx_a.abs().max(dy_a.abs()).max(dx_b.abs()).max(dy_b.abs()).max(1.0);
        if equals_by(denominator_a, 0.0, factor) || equals_by(denominator_b, 0.0, factor) {
            sides = [[0; 2]; 2];
        } else {
            (ra, rb) = (
                Ratio::new(numerator_a, denominator_a),
                Ratio::new(numerator_b, denominator_b),
            );
        }
    }
    if sides == [[0; 2]; 2] {
        // `is_x_more_significant`
        let (min_dx, min_dy) = (dx_a.abs().min(dx_b.abs()), dy_a.abs().min(dy_b.abs()));
        let (by_x, is_good) = match () {
            () if p_is_point => (dx_b.abs() >= dy_b.abs(), true),
            () if q_is_point => (dx_a.abs() >= dy_a.abs(), true),
            () if min_dx == min_dy => (true, min_dx > 0.0),
            () => (min_dx > min_dy, true),
        };
        if is_good {
            let on = |p: Point| if by_x { p.x } else { p.y };
            let on_line = |p: Point, a: Point, b: Point| Ratio::new(on(p) - on(a), on(b) - on(a));
            return match () {
                () if p_is_point => match on_line(p1, q1, q2) {
                    ratio if ratio.is_on_segment() => Meeting::of_point(p1, [Ratio::ZERO, ratio]),
                    _ => apart_,
                },
                () if q_is_point => match on_line(q1, p1, p2) {
                    ratio if ratio.is_on_segment() => Meeting::of_point(q1, [ratio, Ratio::ZERO]),
                    _ => apart_,
                },
                () => collinear([p1, p2], [q1, q2], on),
            };
        }
    }
    let mut meeting = Meeting::new(b'i');
    meeting.set_direction(sides);
    meeting.count = 1;
    meeting.fractions[0] = [ra, rb];
    meeting.points[0] = match () {
        () if same_point(p1, q1) || same_point(p1, q2) => p1,
        () if same_point(p2, q1) || same_point(p2, q2) => p2,
        () => {
            let (length_a, length_b) = (dx_a * dx_a + dy_a * dy_a, dx_b * dx_b + dy_b * dy_b);
            let longest = length_a.max(length_b);
            // The shorter segment, and the one that is met nearer to an end, gives the better point.
            let weigh = |ratio: Ratio, length: f64| 5.0 * ratio.edge_value() + (1.0 - length / longest);
            let by_a = longest <= 0.0 || weigh(ra, length_a) > weigh(rb, length_b);
            let (from, dx, dy, ratio) = if by_a {
                (p1, dx_a, dy_a, ra)
            } else {
                (q1, dx_b, dy_b, rb)
            };
            let mut point = Point::new(
                from.x + ratio.numerator * dx / ratio.denominator,
                from.y + ratio.numerator * dy / ratio.denominator,
            );
            if ra.denominator.abs() < 1.0e-3 && rb.denominator.abs() < 1.0e-3 {
                keep_on(&mut point, p1, p2);
                keep_on(&mut point, q1, q2);
            }
            point
        }
    };
    meeting
}

/// `position_value`: 0 before the segment, 1 at its begin, 2 in it, 3 at its end, 4 behind it.
fn position_value(at: f64, from: f64, to: f64) -> i32 {
    let (at, from_, to_) = if from < to { (at, from, to) } else { (-at, -from, -to) };
    match () {
        () if equals(at, from_) => 1,
        () if equals(at, to_) => 3,
        () if at < from_ => 0,
        () if at > to_ => 4,
        () => 2,
    }
}

/// `relate_collinear`, `segments_collinear`
fn collinear(p: [Point; 2], q: [Point; 2], on: impl Fn(Point) -> f64) -> Meeting {
    let (a, b) = (p.map(&on), q.map(&on));
    let (length_a, length_b) = (a[1] - a[0], b[1] - b[0]);
    let mut of_a = a.map(|at| Ratio::new(at - b[0], length_b));
    let mut of_b = b.map(|at| Ratio::new(at - a[0], length_a));
    let a_on_b = a.map(|at| position_value(at, b[0], b[1]));
    let b_on_a = b.map(|at| position_value(at, a[0], a[1]));
    for (i, end) in [Ratio::ZERO, Ratio::ONE].into_iter().enumerate() {
        if a_on_b[i] == 1 {
            (of_a[i], of_b[0]) = (Ratio::ZERO, end);
        } else if a_on_b[i] == 3 {
            (of_a[i], of_b[1]) = (Ratio::ONE, end);
        }
    }
    if a_on_b.iter().all(|&at| at < 1) || a_on_b.iter().all(|&at| at > 3) {
        return Meeting::new(b'd');
    }
    let sign = |v: f64| (v > 0.0) as i32 - (v < 0.0) as i32;
    let mut meeting = Meeting::new(b'c');
    meeting.opposite = sign(length_a) != sign(length_b);
    let arrival = |to: i32| match to {
        2 => 1,
        1 | 3 => 0,
        _ => -1,
    };
    meeting.arrival = [arrival(a_on_b[1]), arrival(b_on_a[1])];
    let count = |ends: [i32; 2], which: fn(i32) -> bool| ends.into_iter().filter(|&at| which(at)).count();
    let (at_end, outside): (fn(i32) -> bool, fn(i32) -> bool) = (|at| at == 1 || at == 3, |at| at == 0 || at == 4);
    match (count(a_on_b, at_end), count(b_on_a, at_end)) {
        (1, 1) if count(a_on_b, outside) == 1 && count(b_on_a, outside) == 1 => {
            meeting.how = match () {
                () if !meeting.opposite => b'a',
                () if meeting.arrival[0] == 0 => b't',
                () => b'f',
            }
        }
        (2, 2) => meeting.how = b'e',
        _ => {}
    }
    let ends = [
        ((1..=3).contains(&a_on_b[0]), p[0], [Ratio::ZERO, of_a[0]]),
        (b_on_a[0] == 2, q[0], [of_b[0], Ratio::ZERO]),
        ((1..=3).contains(&a_on_b[1]), p[1], [Ratio::ONE, of_a[1]]),
        (b_on_a[1] == 2, q[1], [of_b[1], Ratio::ONE]),
    ];
    for (_, point, fraction) in ends.into_iter().filter(|(is_common, ..)| *is_common).take(2) {
        (meeting.points[meeting.count], meeting.fractions[meeting.count]) = (point, fraction);
        meeting.count += 1;
    }
    if meeting.count == 2 && meeting.fractions[1][0].is_less(meeting.fractions[0][0]) {
        meeting.points.swap(0, 1);
        meeting.fractions.swap(0, 1);
    }
    meeting
}
