// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// What MySQL 9.7.4 calls of Boost.Geometry 1.87: algorithms/detail/overlay/intersection_insert.hpp, linear_linear.hpp, follow.hpp,
// follow_linear_linear.hpp, algorithms/detail/turns/compare_turns.hpp, algorithms/detail/relate/turns.hpp.

//! What lines have in common with lines and areas, and what they have beyond them.

use super::traverse::append_no_spikes;
use super::turns::{Items, Policy, get_turns, partition};
use super::{
    Method, Operation, OverlayType, Position, SegmentId, Shape, Turn, TurnOperation, View, equals, on_segment,
    range_in_geometry, same_point, sort, winding,
};
use crate::{Mbr, Point, Ring};

/// The points and lines of a result
#[derive(Debug, Default)]
pub(crate) struct Parts {
    pub points: Vec<Point>,
    pub lines: Vec<Ring>,
}

/// `point_in_geometry` of one or several lines
pub(super) fn locate_on_lines<'a>(p: Point, lines: impl Iterator<Item = &'a [Point]>) -> i32 {
    let (mut is_on, mut ends) = (false, 0);
    for line in lines.filter(|line| line.len() > 1) {
        let on = || winding(p, line.iter().copied().zip(line.iter().copied().skip(1))) == 0;
        if !is_on && !on() {
            continue;
        }
        is_on = true;
        let (first, last) = (line[0], line[line.len() - 1]);
        ends += (!same_point(first, last) && (same_point(p, first) || same_point(p, last))) as i32;
    }
    match () {
        () if !is_on => -1,
        () if ends % 2 == 1 => 0,
        () => 1,
    }
}

/// `append_no_duplicates`
fn append_no_duplicates(line: &mut Ring, p: Point) {
    if line.last().is_none_or(|&last| !same_point(last, p)) {
        line.push(p);
    }
}

/// A walk along a line (`follow`, `follow_linestring_linear`, `action_selector`): the piece that is open, and from where its points are missing.
struct Piece<'a> {
    line: &'a [Point],
    removes_spikes: bool,
    points: Ring,
    from: isize,
}

impl<'a> Piece<'a> {
    fn new(line: &'a [Point], removes_spikes: bool) -> Piece<'a> {
        Piece {
            line,
            removes_spikes,
            points: Ring::new(),
            from: -1,
        }
    }

    fn begin(&mut self, turn: &Turn) {
        append_no_duplicates(&mut self.points, turn.point);
        self.from = turn.ops[0].seg_id.segment;
    }

    /// `copy_segments_linestring`
    fn copy(&mut self, to: isize) {
        let from = self.from + 1;
        if from > to || from < 0 || to >= self.line.len() as isize {
            return;
        }
        for &p in &self.line[from as usize..=to as usize] {
            if self.removes_spikes {
                append_no_spikes(&mut self.points, p);
            } else {
                append_no_duplicates(&mut self.points, p);
            }
        }
    }

    fn end(&mut self, turn: &Turn, lines: &mut Vec<Ring>) {
        self.copy(turn.ops[0].seg_id.segment);
        append_no_duplicates(&mut self.points, turn.point);
        let points = std::mem::take(&mut self.points);
        if points.len() > 1 {
            lines.push(points);
        }
    }
}

fn order_of(operation: Operation, union_first: bool) -> i32 {
    match operation {
        Operation::None => 0,
        Operation::Union => 3 - union_first as i32,
        Operation::Intersection => 2 + union_first as i32,
        Operation::Blocked => 1,
        Operation::Continue => 4,
    }
}

/// `relate::turns::less` with `less_op_linear_areal_single`
fn less_linear_areal(a: &Turn, b: &Turn) -> bool {
    let (op_a, op_b) = (&a.ops[0], &b.ops[0]);
    if op_a.seg_id != op_b.seg_id {
        return op_a.seg_id < op_b.seg_id;
    }
    if op_a.fraction.is_equal(op_b.fraction) && same_point(a.point, b.point) {
        let union_first = a.ops[1].seg_id.ring.ring == b.ops[1].seg_id.ring.ring;
        return order_of(op_a.operation, union_first) < order_of(op_b.operation, union_first);
    }
    op_a.fraction.is_less(op_b.fraction)
}

/// `less_seg_fraction_other_op`
fn less_linear(a: &Turn, b: &Turn) -> bool {
    let (op_a, op_b) = (&a.ops[0], &b.ops[0]);
    if op_a.seg_id != op_b.seg_id {
        return op_a.seg_id < op_b.seg_id;
    }
    if !op_a.fraction.is_equal(op_b.fraction) {
        return op_a.fraction.is_less(op_b.fraction);
    }
    let (other_a, other_b) = (a.ops[1].seg_id, b.ops[1].seg_id);
    if other_a != other_b {
        return other_a < other_b;
    }
    let order = |operation: Operation| match operation {
        Operation::None => 0,
        Operation::Union => 1,
        Operation::Intersection => 2,
        Operation::Blocked => 3,
        Operation::Continue => 4,
    };
    order(op_a.operation) < order(op_b.operation)
}

/// `simple_turns_analysis`: where a line as a whole lies that an area does not cut. `None`: it does.
fn whole_line(line: &[Point], area: &Shape, turns: &[Turn]) -> Option<i32> {
    if turns.iter().any(|turn| turn.method == Method::Crosses) {
        return None;
    }
    let has = |operation: Operation| turns.iter().any(|turn| turn.ops[0].operation == operation);
    let [continues, enters, leaves] = [Operation::Continue, Operation::Intersection, Operation::Union].map(has);
    if (enters || continues) && leaves {
        return None;
    }
    if turns.iter().any(|turn| turn.ops[0].position == Position::Front) {
        return Some(enters as i32 - leaves as i32);
    }
    let inside = range_in_geometry(line.iter().copied(), area);
    let is_bad = (enters || continues) && inside == -1 || leaves && inside == 1;
    (!is_bad).then_some(inside)
}

/// `intersection_of_linestring_with_areal`: a line in an area, or outside of it.
pub(crate) fn line_with_area(line: &Ring, area: &Shape, overlay_type: OverlayType) -> Vec<Ring> {
    let keeps_inside = overlay_type == OverlayType::Intersection;
    if line.is_empty() {
        return Vec::new();
    }
    let views = [View::of(&Shape::line(line), false), View::of(area, true)];
    let mut turns = get_turns(&views, Policy::LinearAreal);
    if let Some(inside) = whole_line(line, area, &turns) {
        return if (inside >= 0) == keeps_inside {
            vec![line.clone()]
        } else {
            Vec::new()
        };
    }
    // `follow`
    sort(&mut turns, &mut less_linear_areal);
    let mut lines = Vec::new();
    let mut piece = Piece::new(line, false);
    let (mut entered, mut is_first) = (false, true);
    for turn in &turns {
        let op = &turn.ops[0];
        let last_covered = || area.locate(line[op.seg_id.segment as usize]) >= 0;
        // `was_entered`
        if is_first && matches!(turn.method, Method::Collinear | Method::Equal) && last_covered() {
            entered = true;
        }
        let enters = matches!(
            op.operation,
            Operation::Intersection | Operation::Continue | Operation::Blocked
        );
        let stays = turn.method != Method::Crosses && enters && (entered || is_first && last_covered());
        let leaves = || {
            op.operation == Operation::Union
                && (entered
                    || turn.method == Method::Crosses
                    || is_first && op.position != Position::Front && last_covered())
        };
        if stays {
            entered = true;
        } else if enters || leaves() {
            entered = enters;
            if enters == keeps_inside {
                piece.begin(turn);
            } else {
                piece.end(turn, &mut lines);
            }
        }
        is_first = false;
    }
    if entered == keeps_inside {
        piece.copy(line.len() as isize - 1);
    }
    if piece.points.len() > 1 {
        lines.push(piece.points);
    }
    lines
}

/// `intersection_linear_areal_point`: each point where a line meets the boundary of an area.
pub(crate) fn points_with_area(lines: &Shape, area: &Shape) -> Vec<Point> {
    let views = [View::of(lines, false), View::of(area, false)];
    let turns = get_turns(&views, Policy::LinearAreal);
    turns.iter().map(|turn| turn.point).collect()
}

/// `following::linear::is_…`: what a turn of two lines means for the first one.
fn follow_turn(turn: &Turn, op: &TurnOperation, is_entered: bool) -> (bool, bool, bool) {
    let touches = matches!(turn.method, Method::Touch | Method::TouchInterior);
    let is_entering = touches && op.operation == Operation::Intersection;
    let runs_along = matches!(turn.method, Method::Equal | Method::Collinear);
    let ends = op.operation == Operation::Blocked;
    let is_union = op.operation == Operation::Union;
    let is_leaving = is_entered && (touches || runs_along) && (ends || is_union && op.is_collinear);
    let is_isolated = !is_entered
        && (matches!(turn.method, Method::None | Method::Crosses) || touches && (ends || is_union && !op.is_collinear));
    (is_entering, is_leaving, is_isolated)
}

/// `follow_linestring_linear`
fn follow_line(line: &Ring, turns: &[Turn], overlay_type: OverlayType, out: &mut Parts) {
    let keeps_common = overlay_type == OverlayType::Intersection;
    let mut piece = Piece::new(line, false);
    let (mut is_entered, mut count) = (false, 0);
    for turn in turns {
        let (is_entering, is_leaving, is_isolated) = follow_turn(turn, &turn.ops[0], is_entered);
        if is_entering {
            is_entered = true;
            if count == 0 {
                if keeps_common {
                    piece.begin(turn);
                } else {
                    piece.end(turn, &mut out.lines);
                }
            }
            count += 1;
        } else if is_leaving {
            count -= 1;
            if count == 0 {
                is_entered = false;
                if keeps_common {
                    piece.end(turn, &mut out.lines);
                } else {
                    piece.begin(turn);
                }
            }
        } else if is_isolated && keeps_common {
            out.points.push(turn.point);
        }
    }
    if count != 0 {
        return;
    }
    // `process_end`
    if is_entered == keeps_common {
        piece.copy(line.len() as isize - 1);
    }
    if piece.points.len() > 1 {
        out.lines.push(piece.points);
    }
}

/// `equals_by_relate` of lines: neither has a stretch or an end beyond the other, as the turns tell it.
/// shortcut: asks the walks of the difference instead of Boost's `relate::linear_linear`; port that if an answer differs.
pub(crate) fn lines_are_equal(a: &Shape, b: &Shape) -> bool {
    let covers = |a: &Shape, b: &Shape| {
        let ends = a.each_line().flat_map(|line| [line.first(), line.last()]).flatten();
        ends.copied().all(|p| b.locate(p) >= 0) && lines_with_lines(a, b, OverlayType::Difference).lines.is_empty()
    };
    covers(a, b) && covers(b, a)
}

/// `linear_linear_linestring`: what the lines of `a` have in common with those of `b`, or beyond them.
pub(crate) fn lines_with_lines(a: &Shape, b: &Shape, overlay_type: OverlayType) -> Parts {
    let mut out = Parts::default();
    let views = [View::of(a, false), View::of(b, false)];
    let mut turns = get_turns(&views, Policy::Linear);
    sort(&mut turns, &mut less_linear);
    for (n, line) in a.each_line().enumerate() {
        let of_line = |turn: &&Turn| {
            let SegmentId { ring, .. } = turn.ops[0].seg_id;
            ring.multi.max(0) as usize == n
        };
        let of_line: Vec<Turn> = turns.iter().filter(of_line).copied().collect();
        if !of_line.is_empty() {
            follow_line(line, &of_line, overlay_type, &mut out);
        } else if overlay_type == OverlayType::Difference {
            out.lines.push(line.clone());
        }
    }
    out
}

/// `disjoint_segment_box_impl`, the other way round: whether a segment has a point in a rectangle
fn segment_meets_box(a: Point, b: Point, rectangle: &Mbr) -> bool {
    // How far along the segment the sides of the rectangle are, and by what that is to be divided
    let along = |a: f64, b: f64, min: f64, max: f64| {
        if b >= a {
            (min - a, max - a, b - a)
        } else {
            (a - max, a - min, a - b)
        }
    };
    let is_zero = |v: f64| equals(v, 0.0);
    let sign = |v: f64| (v > 0.0) as i32 - (v < 0.0) as i32;
    let (mut min, mut max, diff) = along(a.x, b.x, rectangle.xmin, rectangle.xmax);
    if is_zero(diff) {
        min = if is_zero(min) { -1.0 } else { min };
        max = if is_zero(max) { 1.0 } else { max };
        if sign(min) * sign(max) > 0 {
            return false;
        }
    }
    if min > diff || max < 0.0 {
        return false;
    }
    let (mut t_min, mut t_max) = ((min, diff), (max, diff));
    let (min, max, diff) = along(a.y, b.y, rectangle.ymin, rectangle.ymax);
    if is_zero(diff)
        && (is_zero(t_min.1) && t_min.0 > max || is_zero(t_max.1) && t_max.0 < min || sign(min) * sign(max) > 0)
    {
        return false;
    }
    let (min_diff, max_diff) = (t_min.0 * diff, t_max.0 * diff);
    if min_diff > max * t_min.1 || max_diff < min * t_max.1 {
        return false;
    }
    if min * t_min.1 > min_diff {
        t_min = (min, diff);
    }
    if max * t_max.1 < max_diff {
        t_max = (max, diff);
    }
    t_min.0 <= t_min.1 && t_max.0 >= 0.0
}

/// `multipoint_linear_point::get_common_points`. A point that lies on a segment only nearly can come into another half than it, and is missed.
pub(crate) fn points_on_lines(points: &[Point], lines: &Shape) -> Vec<Point> {
    let segments: Vec<[Point; 2]> = (lines.each_line())
        .flat_map(|line| line.windows(2).map(|w| [w[0], w[1]]))
        .collect();
    let box_of = |points: &[Point]| {
        let mut bounds = Mbr::default();
        points.iter().for_each(|&p| bounds.add(p));
        bounds
    };
    let point_boxes: Vec<Mbr> = points.iter().map(|&p| box_of(&[p])).collect();
    let segment_boxes: Vec<Mbr> = segments.iter().map(|ends| box_of(ends)).collect();
    let mut common = Vec::new();
    partition(
        &Items {
            boxes: &point_boxes,
            overlaps: &|half, i| half.intersects(&point_boxes[i]),
        },
        &Items {
            boxes: &segment_boxes,
            overlaps: &|half, i| segment_meets_box(segments[i][0], segments[i][1], half),
        },
        &mut |i, j| {
            if on_segment(points[i], segments[j][0], segments[j][1]) {
                common.push(points[i]);
            }
        },
    );
    common
}
