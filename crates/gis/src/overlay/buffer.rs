// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/buffer.cc, and what it calls of Boost.Geometry 1.87: algorithms/detail/buffer/, strategies/cartesian/buffer_*.hpp,
// strategies/cartesian/turn_in_ring_winding.hpp.

//! The area within a distance of a geometry.
//!
//! Each side, corner and end gives a piece: a stretch of the line at the distance, closed by the points of the geometry it belongs to. Where the
//! stretches of different pieces meet are turns; those that lie inside of a piece or of the geometry itself do not count, and the result is walked
//! along the others as in [`overlay`](super).

use super::enrich::{enrich_turns, find_clusters, gather_cluster_properties};
use super::rings::{RESULT, assemble_buffer};
use super::segments::meet;
use super::traverse::traverse;
use super::turns::{Section, SubRange, areal_turns_of, enlarge, partition_self, sectionalize};
use super::{
    OverlayType, RingId, SegmentId, Turn, TurnOperation, View, WindingState, along, direction_code, equals, in_ring,
    same_point, side, widened,
};
use crate::buffer::{End, Join, PointShape, Strategies};
use crate::interrupt::is_stopped;
use crate::measure::{ring_area, simplify_line};
use crate::{Mbr, Point, Ring};
use std::f64::consts::{FRAC_PI_2, TAU};

/// `piece_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PieceType {
    Segment,
    Join,
    RoundEnd,
    FlatEnd,
    Point,
    Concave,
}

/// `piece`, with its `piece_border`
struct Piece {
    kind: PieceType,
    left: usize,
    right: usize,
    first: SegmentId,
    /// The points of the ring from `first` to here, this one left out, are those of the piece.
    beyond: usize,
    is_flat_start: bool,
    is_flat_end: bool,
    is_deflated: bool,
    /// The points of the geometry that close the piece
    originals: Vec<Point>,
    envelope: Option<Mbr>,
    is_convex: bool,
    is_increasing: bool,
    is_decreasing: bool,
}

/// `buffered_ring`
#[derive(Default)]
struct BufferedRing {
    points: Ring,
    has_concave: bool,
    has_accepted: bool,
    has_discarded: bool,
    is_untouched_outside: bool,
}

/// `original_ring`, with the clock
struct OriginalRing {
    ring: Ring,
    sections: Vec<Section>,
    is_interior: bool,
    has_interiors: bool,
}

impl OriginalRing {
    /// `point_in_original`. What a section leaves out by its exact bounds can count otherwise than in [`in_ring`], which has a tolerance.
    fn locate(&self, p: Point) -> i32 {
        if self.sections.is_empty() || self.ring.len() - self.sections.len() < 16 {
            return in_ring(p, &self.ring);
        }
        let mut state = WindingState::default();
        let is_near = |s: &&Section| !s.is_duplicate && p.x >= s.bounds.xmin && p.x <= s.bounds.xmax;
        self.sections.iter().filter(is_near).try_for_each(|section| {
            let (segments, direction) = (self.ring[section.begin..=section.end].windows(2), section.directions[0]);
            let is_behind = |w: &[Point]| direction == 1 && p.x < w[0].x || direction == -1 && p.x > w[0].x;
            segments
                .take_while(|w| !is_behind(w))
                .try_for_each(|w| state.step(p, w[0], w[1]))
        });
        state.result()
    }
}

/// `buffer_turn_info`
#[derive(Clone, Copy)]
struct TurnState {
    is_traversable: bool,
    is_linear_end: bool,
    within_original: bool,
    count_in_original: i32,
}

/// `result_code`
#[derive(Clone, Copy, PartialEq, Eq)]
enum Code {
    Normal,
    NoOutput,
    Numerical,
}

/// `buffered_piece_collection`
struct Collection {
    strategies: Resolved,
    pieces: Vec<Piece>,
    rings: Vec<BufferedRing>,
    originals: Vec<Option<OriginalRing>>,
    linear_ends: Vec<Point>,
    sections: Vec<Section>,
    first_piece: Option<usize>,
    deflates: bool,
    has_deflated: bool,
}

/// The strategies that are used
#[derive(Clone, Copy)]
struct Resolved {
    distance: f64,
    join: Join,
    end: End,
    point: PointShape,
}

/// `side_straight`: the side of a segment at the distance, left of it. `Err`: there is none.
fn straight_side(a: Point, b: Point, distance: f64) -> Result<[Point; 2], Code> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = (dx * dx + dy * dy).sqrt();
    if !length.is_finite() {
        return Err(Code::Numerical);
    }
    if equals(length, 0.0) {
        return Err(Code::NoOutput);
    }
    let (px, py) = (-dy / length, dx / length);
    if equals(px, 0.0) && equals(py, 0.0) {
        return Err(Code::NoOutput);
    }
    Ok([a, b].map(|p| Point::new(p.x + px * distance, p.y + py * distance)))
}

fn on_circle(centre: Point, radius: f64, angle: f64) -> Point {
    Point::new(centre.x + radius * angle.cos(), centre.y + radius * angle.sin())
}

/// `line_line_intersection`, of the two sides at a corner. `false`: they have no common point, nor one with the line through the corner.
fn sides_meet(p: [Point; 2], q: [Point; 2], vertex: Point) -> Option<Point> {
    let line = |a: Point, b: Point| {
        let (la, lb) = (a.y - b.y, b.x - a.x);
        [la, lb, -la * a.x - lb * a.y]
    };
    let determinant = |p: [f64; 3], q: [f64; 3], i: usize, j: usize| p[i] * q[j] - p[j] * q[i];
    let between = Point::new((p[1].x + q[0].x) / 2.0, (p[1].y + q[0].y) / 2.0);
    let (p, q, r) = (line(p[0], p[1]), line(q[0], q[1]), line(vertex, between));
    let (with_q, with_r) = (determinant(p, q, 0, 1), determinant(p, r, 0, 1));
    if equals(with_q, 0.0) && equals(with_r, 0.0) {
        return None;
    }
    let (other, denominator) = if with_q.abs() > with_r.abs() {
        (q, with_q)
    } else {
        (r, with_r)
    };
    Some(Point::new(
        determinant(p, other, 1, 2) / denominator,
        determinant(p, other, 2, 0) / denominator,
    ))
}

impl Resolved {
    fn radius(&self) -> f64 {
        self.distance.abs()
    }

    /// `join_round::apply`, `join_miter::apply`. `corner` is where the sides meet.
    fn join_points(&self, corner: Point, vertex: Point, from: Point, to: Point) -> Option<Vec<Point>> {
        if same_point(from, to) {
            return None;
        }
        let radius = self.radius();
        let mut points = vec![from];
        match self.join {
            Join::Round(count) => {
                let angle = |p: Point| (p.y - vertex.y).atan2(p.x - vertex.x);
                let (first, mut last) = (angle(from), angle(to));
                while last > first {
                    last -= TAU;
                }
                let between = first - last;
                let n = ((count.max(4) as f64 * between / TAU).ceil() as usize).max(1);
                let step = between / n as f64;
                let mut angle = first - step;
                for _ in 1..n {
                    points.push(on_circle(vertex, radius, angle));
                    angle -= step;
                }
            }
            Join::Miter(limit) => {
                if same_point(corner, vertex) {
                    return None;
                }
                let (dx, dy) = (corner.x - vertex.x, corner.y - vertex.y);
                let (distance, max_distance) = ((dx * dx + dy * dy).sqrt(), limit.max(1.0) * radius);
                points.push(if distance > max_distance {
                    let proportion = max_distance / distance;
                    Point::new(vertex.x + dx * proportion, vertex.y + dy * proportion)
                } else {
                    corner
                });
            }
        }
        points.push(to);
        Some(points)
    }

    /// `end_round::apply`, `end_flat::apply`: round the end of a line that comes from `before`
    fn end_points(&self, before: Point, left: Point, end: Point, right: Point) -> Vec<Point> {
        let count = match self.end {
            End::Flat => return vec![left, right],
            End::Round(count) => count.max(4),
        };
        let mut angle = (before.y - end.y).atan2(before.x - end.x) - FRAC_PI_2;
        let mut points = Vec::with_capacity(count / 2 + 2);
        for _ in 0..=count / 2 {
            points.push(on_circle(end, self.radius(), angle));
            angle -= TAU / count as f64;
        }
        if count % 2 == 1 {
            points.push(right);
        }
        points
    }

    /// `point_circle::apply`, `point_square::apply`
    fn around_point(&self, p: Point) -> Ring {
        let radius = self.radius();
        let mut ring = match self.point {
            PointShape::Circle(count) => {
                let count = count.max(3);
                let mut angle = 0.0;
                let mut ring = Ring::with_capacity(count + 1);
                for _ in 0..count {
                    ring.push(on_circle(p, radius, angle));
                    angle -= TAU / count as f64;
                }
                ring
            }
            PointShape::Square => {
                let corner = |x: f64, y: f64| Point::new(p.x + x * radius, p.y + y * radius);
                vec![
                    corner(-1.0, -1.0),
                    corner(-1.0, 1.0),
                    corner(1.0, 1.0),
                    corner(1.0, -1.0),
                ]
            }
        };
        ring.push(ring[0]);
        ring
    }
}

/// The sides of the first and of the last segment of a line (`first_p1` …, `last_p1` …)
type FirstAndLast = Option<([Point; 2], [Point; 2])>;

impl Collection {
    fn start_new_ring(&mut self, deflates: bool) {
        self.rings.push(BufferedRing::default());
        self.originals.push(None);
        self.first_piece = Some(self.pieces.len());
        self.deflates = deflates;
        self.has_deflated |= deflates;
    }

    fn ring(&mut self) -> &mut BufferedRing {
        self.rings.last_mut().expect("a ring was begun")
    }

    /// `create_piece`, `add_range_to_piece`, `finish_piece`. `goes_on`: the piece begins with the last point of the one before it.
    fn add_piece(&mut self, kind: PieceType, points: &[Point], goes_on: bool, originals: &[Point]) {
        let (index, multi, is_deflated) = (self.pieces.len(), self.rings.len() - 1, self.deflates);
        let ring = self.ring();
        ring.has_concave |= kind == PieceType::Concave;
        // `update_last_point`
        if let Some(last) = ring.points.last_mut().filter(|_| !goes_on) {
            *last = points[0];
        }
        let first = ring.points.len() as isize - goes_on as isize;
        ring.points.extend_from_slice(&points[goes_on as usize..]);
        let beyond = ring.points.len();
        let is_whole = first >= 0 && beyond as isize > first;
        self.pieces.push(Piece {
            kind,
            left: index.wrapping_sub(1),
            right: index + 1,
            first: SegmentId {
                ring: RingId {
                    source: 0,
                    multi: multi as isize,
                    ring: -1,
                },
                piece: index + 1,
                segment: first,
            },
            beyond,
            is_flat_start: false,
            is_flat_end: false,
            is_deflated,
            originals: if is_whole && kind != PieceType::Concave {
                originals.to_vec()
            } else {
                Vec::new()
            },
            envelope: None,
            is_convex: false,
            is_increasing: false,
            is_decreasing: false,
        });
    }

    fn add_end(&mut self, points: &[Point], end: Point) {
        match self.strategies.end {
            End::Flat => self.add_piece(PieceType::FlatEnd, points, true, &[]),
            End::Round(_) => self.add_piece(PieceType::RoundEnd, points, true, &[end]),
        }
    }

    /// `finish_ring`
    fn finish_ring(&mut self, code: Code) -> bool {
        if code == Code::Numerical {
            let multi = self.rings.len() as isize - 1;
            self.pieces.retain(|piece| piece.first.ring.multi != multi);
            self.rings.pop();
            self.originals.pop();
            self.first_piece = None;
            return false;
        }
        let Some(first) = self.first_piece.take() else {
            return false;
        };
        let last = self.pieces.len().wrapping_sub(1);
        if first < self.pieces.len() {
            self.pieces[first].left = last;
            self.pieces[last].right = first;
        }
        let ring = &mut self.rings.last_mut().expect("a ring was begun").points;
        if let Some(&point) = ring.first() {
            ring.pop();
            ring.push(point);
        }
        for (i, piece) in self.pieces.iter().enumerate().skip(first) {
            let id = RingId {
                source: i as isize,
                ..piece.first.ring
            };
            sectionalize(
                &ring[piece.first.segment.max(0) as usize..piece.beyond],
                id,
                2,
                &mut self.sections,
            );
        }
        true
    }

    /// `add_join`: the corner `vertex` between two sides
    fn add_join(&mut self, before: Point, vertex: Point, last: [Point; 2], after: Point, next: [Point; 2]) {
        match side(before, vertex, after) {
            1 => {
                // `join_concave`
                self.add_piece(PieceType::Concave, &[last[1], vertex], true, &[]);
                self.add_piece(PieceType::Concave, &[vertex, next[0]], true, &[]);
            }
            0 if direction_code(before, vertex, after) == 1 => {}
            0 => {
                // `join_spike`
                let points = self.strategies.end_points(before, last[1], vertex, next[0]);
                self.add_end(&points, vertex);
                self.ring().has_concave = true;
            }
            _ => {
                let corner = sides_meet(last, next, vertex);
                let points = corner.and_then(|corner| self.strategies.join_points(corner, vertex, last[1], next[0]));
                if let Some(points) = points {
                    self.add_piece(PieceType::Join, &points, true, &[vertex]);
                }
            }
        }
    }

    /// `buffer_range::iterate`: the pieces along a line, its ends left out
    fn add_sides(&mut self, line: &[Point], is_linear: bool) -> Result<FirstAndLast, Code> {
        let marks_flat = is_linear && matches!(self.strategies.end, End::Flat);
        let mut sides: FirstAndLast = None;
        let (mut previous, mut before) = (line[0], line[0]);
        for &p in &line[1..] {
            if is_stopped() {
                return Err(Code::Numerical);
            }
            let side = match straight_side(previous, p, self.strategies.radius()) {
                Ok(side) => side,
                Err(Code::NoOutput) => continue,
                Err(code) => return Err(code),
            };
            if let Some((_, last)) = sides {
                self.add_join(before, previous, last, p, side);
            }
            self.add_piece(PieceType::Segment, &side, sides.is_some(), &[p, previous]);
            if sides.is_none() && marks_flat {
                self.pieces.last_mut().expect("there is one").is_flat_start = true;
                self.linear_ends.push(previous);
            }
            sides = Some((sides.map_or(side, |(first, _)| first), side));
            (before, previous) = (previous, p);
        }
        if marks_flat
            && sides.is_some()
            && let Some(piece) = self.pieces.last_mut()
        {
            piece.is_flat_end = true;
            self.linear_ends.push(previous);
        }
        Ok(sides)
    }

    /// `simplify_input`
    fn simplify(&self, line: &[Point]) -> Ring {
        let mut simple = simplify_line(line, self.strategies.radius() / 1000.0);
        if simple.len() == 2 && same_point(simple[0], simple[1]) {
            simple.truncate(1);
        }
        simple
    }

    fn add_point(&mut self, p: Point) {
        self.start_new_ring(false);
        let ring = self.strategies.around_point(p);
        self.add_piece(PieceType::Point, &ring, false, &[]);
        self.finish_ring(Code::Normal);
    }

    /// `buffer_inserter` of a ring that runs against the clock
    fn add_ring(&mut self, ring: &Ring, is_interior: bool, has_interiors: bool) {
        let is_negative = self.strategies.distance < 0.0;
        self.start_new_ring(is_interior != is_negative);
        let mut simple = self.simplify(ring);
        let mut code = Code::NoOutput;
        let first = simple.first().copied();
        if simple.len() >= 4 {
            if !is_negative {
                simple.reverse();
            }
            code = match self.add_sides(&simple, false) {
                Ok(Some((first, last))) => {
                    let n = simple.len();
                    self.add_join(simple[n - 2], simple[n - 1], last, simple[1], first);
                    Code::Normal
                }
                Ok(None) => Code::NoOutput,
                Err(code) => code,
            };
        }
        if code == Code::NoOutput
            && let Some(first) = first
        {
            self.add_point(first);
        }
        if self.finish_ring(code) && !ring.is_empty() {
            let ring: Ring = ring.iter().rev().copied().collect();
            let mut sections = Vec::new();
            sectionalize(&ring, RingId::default(), 1, &mut sections);
            enlarge(&mut sections);
            *self.originals.last_mut().expect("a ring was begun") = Some(OriginalRing {
                ring,
                sections,
                is_interior,
                has_interiors,
            });
        }
    }

    /// `buffer_inserter` of a line: along its left side, round its end, and back.
    fn add_line(&mut self, line: &Ring) {
        let mut simple = self.simplify(line);
        let mut code = Code::NoOutput;
        let first = simple[0];
        if simple.len() > 1 {
            self.start_new_ring(false);
            code = self.add_both_sides(&mut simple).err().unwrap_or(Code::Normal);
            self.finish_ring(code);
        }
        if code == Code::NoOutput {
            self.add_point(first);
        }
    }

    fn add_both_sides(&mut self, line: &mut Ring) -> Result<(), Code> {
        let n = line.len();
        let mut first_side = None;
        for _ in 0..2 {
            let (end, before) = (line[n - 1], line[n - 2]);
            let back = match first_side {
                Some(side) => side,
                None => straight_side(end, before, self.strategies.radius())?[0],
            };
            let (first, last) = self.add_sides(line, true)?.ok_or(Code::NoOutput)?;
            let points = self.strategies.end_points(before, last[1], end, back);
            self.add_end(&points, end);
            first_side = Some(first[0]);
            line.reverse();
        }
        Ok(())
    }

    /// `update_piece_administration`
    fn finish_pieces(&mut self) {
        for piece in &mut self.pieces {
            if piece.originals.is_empty() {
                continue;
            }
            let ring = &self.rings[piece.first.ring.multi as usize].points;
            let points = &ring[piece.first.segment as usize..piece.beyond];
            let mut envelope = Mbr::default();
            points.iter().chain(&piece.originals).for_each(|&p| envelope.add(p));
            piece.envelope = Some(widened(&envelope, 1.0));
            if piece.is_flat_end || piece.is_flat_start {
                continue;
            }
            piece.is_convex = points.len() <= 2 || {
                let all = points[2..].iter().chain(&piece.originals).chain(&points[..2]);
                let (mut previous, mut current) = (points[0], points[1]);
                all.into_iter().all(|&next| {
                    let is_convex = side(previous, current, next) != 1;
                    if !same_point(current, next) {
                        (previous, current) = (current, next);
                    }
                    is_convex
                })
            };
            piece.is_increasing = points.windows(2).all(|w| w[0].x < w[1].x);
            piece.is_decreasing = points.windows(2).all(|w| w[0].x > w[1].x);
        }
    }

    /// `piece_turn_visitor`
    fn get_turns(&self) -> Vec<Turn> {
        let bounds: Vec<Mbr> = self.sections.iter().map(|s| s.bounds).collect();
        let mut turns = Vec::new();
        partition_self(&bounds, &mut |i, j| {
            let (a, b) = (&self.sections[i], &self.sections[j]);
            let (n, m) = (a.ring.source as usize, b.ring.source as usize);
            let (piece, other) = (&self.pieces[n], &self.pieces[m]);
            let same_ring = piece.first.ring == other.first.ring;
            let is_adjacent = same_ring && (n == other.left || n == other.right);
            let is_convex = same_ring && !self.rings[piece.first.ring.multi as usize].has_concave;
            if n == m || is_adjacent || is_convex || !bounds[i].intersects(&bounds[j]) {
                return;
            }
            let firsts = self.segments_within(piece, a, &bounds[j]);
            let seconds = self.segments_within(other, b, &bounds[i]);
            for at in firsts {
                let p = self.sub_range(piece, at);
                for to in seconds.clone() {
                    let q = self.sub_range(other, to);
                    let meeting = meet(p.i, p.j, q.i, q.j);
                    if meeting.how == b'd' {
                        continue;
                    }
                    let mut model = Turn::default();
                    for (op, (piece, segment)) in model.ops.iter_mut().zip([(piece, at), (other, to)]) {
                        op.seg_id = SegmentId {
                            segment: segment as isize,
                            ..piece.first
                        };
                    }
                    areal_turns_of(&p, &q, meeting, &model, &mut turns);
                }
            }
        });
        turns
    }

    /// `calculate_turns`, its first half: the segments of a section that may reach another one
    fn segments_within(&self, piece: &Piece, section: &Section, other: &Mbr) -> std::ops::Range<usize> {
        let ring = &self.rings[piece.first.ring.multi as usize].points;
        let first = piece.first.segment as usize;
        // Points, the last one left out
        let (mut begin, mut beyond) = (first + section.begin, first + section.end + 1);
        for dimension in 0..2 {
            let at = |i: usize| if dimension == 0 { ring[i].x } else { ring[i].y };
            let (min, max) = if dimension == 0 {
                (other.xmin, other.xmax)
            } else {
                (other.ymin, other.ymax)
            };
            let direction = section.directions[dimension];
            let is_before = |i: usize| direction == 1 && at(i) < min || direction == -1 && at(i) > max;
            let is_behind = |i: usize| direction == 1 && at(i) > max || direction == -1 && at(i) < min;
            while begin + 1 < beyond && is_before(begin + 1) {
                begin += 1;
            }
            while beyond > begin + 2 && is_behind(beyond - 2) {
                beyond -= 1;
            }
        }
        begin..(beyond - 1).max(begin)
    }

    /// `unique_sub_range_from_piece`
    fn sub_range(&self, piece: &Piece, at: usize) -> SubRange {
        let ring = &self.rings[piece.first.ring.multi as usize].points;
        let next = |i: usize| if i + 1 == ring.len() { 1 } else { i + 1 };
        let mut k = next(at + 1);
        while same_point(ring[at + 1], ring[k]) && k != at + 1 {
            k = next(k);
        }
        SubRange::of_ring(ring[at], ring[at + 1], ring[k])
    }

    /// `check_turn_in_original`: with a positive distance a turn has to lie outside of the geometry, with a negative one inside.
    fn check_turns_in_originals(&self, turns: &[Turn], states: &mut [TurnState]) {
        let originals: Vec<(&OriginalRing, Mbr)> = (self.originals.iter().flatten())
            .map(|original| {
                let mut envelope = Mbr::default();
                original.ring.iter().for_each(|&p| envelope.add(p));
                (original, envelope)
            })
            .collect();
        for (turn, state) in turns.iter().zip(states).take_while(|_| !is_stopped()) {
            for (original, envelope) in &originals {
                if !state.is_traversable || state.within_original || !envelope.covers(turn.point) {
                    continue;
                }
                let place = original.locate(turn.point);
                if place == -1 {
                    continue;
                }
                state.is_traversable = place != 0;
                match () {
                    () if original.is_interior => state.count_in_original -= 1,
                    () if original.has_interiors => state.count_in_original += 1,
                    () => (state.within_original, state.count_in_original) = (true, 1),
                }
            }
            state.is_traversable &= (self.strategies.distance < 0.0) == (state.count_in_original > 0);
        }
    }

    /// `turn_in_piece_visitor`
    fn check_turns_in_pieces(&self, turns: &[Turn], states: &mut [TurnState]) {
        for (turn, state) in turns.iter().zip(states).take_while(|_| !is_stopped()) {
            for (index, piece) in self.pieces.iter().enumerate() {
                let Some(envelope) = piece.envelope.as_ref().filter(|_| state.is_traversable) else {
                    continue;
                };
                // `skip`
                let is_own = turn.ops.iter().any(|op| {
                    let own = piece_of(op);
                    let of_turn = &self.pieces[own];
                    own == index
                        || (of_turn.left == index || of_turn.right == index)
                            && matches!(of_turn.kind, PieceType::FlatEnd | PieceType::Concave)
                });
                if !is_own && envelope.covers(turn.point) && self.is_inside(piece, turn.point, state.is_linear_end) {
                    state.is_traversable = false;
                }
            }
        }
    }

    /// `point_on_piece`, `turn_in_ring_winding`
    fn is_inside(&self, piece: &Piece, p: Point, is_linear_end: bool) -> bool {
        let ring = &self.rings[piece.first.ring.multi as usize].points;
        let points = &ring[piece.first.segment as usize..piece.beyond];
        let (front, back) = (points[0], points[points.len() - 1]);
        let of_edge = |place: Place| if is_linear_end { Place::Offsetted } else { place };
        let mut winding = Winding::new(p, piece.is_convex);
        let goes_on = match piece.originals[..] {
            [one] => {
                winding.step(back, one, of_edge(Place::FromOffsetted))
                    && winding.step(one, front, of_edge(Place::ToOffsetted))
            }
            [one, other] => {
                winding.step(back, one, of_edge(Place::FromOffsetted))
                    && winding.step(one, other, of_edge(Place::Original))
                    && winding.step(other, front, of_edge(Place::ToOffsetted))
            }
            _ => true,
        };
        if goes_on {
            // `get_range_around`: of points in the order of x, those around this one
            let less = |a: f64, b: f64| if piece.is_increasing { a < b } else { b < a };
            let less = |a: f64, b: f64| less(a, b) && !equals(a, b);
            let range = match piece.is_increasing || piece.is_decreasing {
                false => 0..points.len(),
                true if less(p.x, front.x) || less(back.x, p.x) => 0..0,
                true => {
                    let lower = points.partition_point(|q| less(q.x, p.x));
                    let upper = points.partition_point(|q| !less(p.x, q.x));
                    lower.saturating_sub(1)..(upper + 1).min(points.len())
                }
            };
            let _ = points[range]
                .windows(2)
                .all(|w| winding.step(w[0], w[1], Place::Offsetted));
        }
        winding.is_inside() && !winding.is_on_boundary()
    }

    fn point_covered_by_original(&self, p: Point) -> bool {
        let mut count = 0;
        for original in self.originals.iter().flatten() {
            if in_ring(p, &original.ring) == -1 {
                continue;
            }
            match () {
                () if original.is_interior => count -= 1,
                () if original.has_interiors => count += 1,
                () => return true,
            }
        }
        count > 0
    }

    /// `buffer_inserter`, after all pieces are there
    fn finish(mut self, is_areal: bool) -> Vec<Vec<Ring>> {
        enlarge(&mut self.sections);
        let is_negative = self.strategies.distance < 0.0;
        self.finish_pieces();
        let mut turns = self.get_turns();
        let is_linear_end = |turn: &Turn| self.linear_ends.iter().any(|&p| same_point(turn.point, p));
        let mut states: Vec<TurnState> = (turns.iter())
            .map(|turn| TurnState {
                is_traversable: true,
                is_linear_end: !is_stopped() && is_linear_end(turn),
                within_original: false,
                count_in_original: 0,
            })
            .collect();
        if is_stopped() {
            return Vec::new();
        }
        if is_areal {
            self.check_turns_in_originals(&turns, &mut states);
        }
        let of_rings = self.rings.iter().map(|ring| vec![ring.points.clone()]).collect();
        let views = [of_rings, Vec::new()].map(|parts| View {
            is_multi: true,
            is_areal: true,
            parts,
        });
        // `handle_colocations`
        let mut clusters = find_clusters(&mut turns, OverlayType::Buffer);
        if is_stopped() {
            return Vec::new();
        }
        gather_cluster_properties(&mut turns, &mut clusters, &views, OverlayType::Buffer);
        for cluster in clusters.values().filter(|c| c.open_count == 0 && c.spike_count == 0) {
            cluster.turns.iter().for_each(|&i| states[i].is_traversable = false);
        }
        self.check_turns_in_pieces(&turns, &mut states);
        if is_stopped() {
            return Vec::new();
        }
        // `make_traversable_consistent_per_cluster`
        for cluster in clusters.values() {
            let is_any = cluster.turns.iter().any(|&i| states[i].is_traversable);
            cluster.turns.iter().for_each(|&i| states[i].is_traversable = is_any);
        }
        for (turn, state) in turns.iter_mut().zip(&states) {
            for op in &turn.ops {
                let ring = &mut self.rings[op.seg_id.ring.multi as usize];
                ring.has_accepted |= state.is_traversable;
                ring.has_discarded |= !state.is_traversable;
            }
            turn.discarded |= !state.is_traversable;
        }
        enrich_turns(&mut turns, &mut clusters, &views, None, OverlayType::Buffer);
        if is_stopped() {
            return Vec::new();
        }
        if is_areal && self.has_deflated {
            // `deflate_check_turns`
            for (i, turn) in turns.iter_mut().enumerate().filter(|(i, _)| states[*i].is_traversable) {
                for op in &mut turn.ops {
                    let is_deflated = self.pieces[piece_of(op)].is_deflated;
                    op.startable &= op.following_turn() != Some(i) || !is_deflated;
                }
            }
        }
        let (mut walked, _) = traverse(&mut turns, &clusters, &views, OverlayType::Buffer);
        // `reverse`: the rings of the result run against the clock.
        if !(is_negative && is_areal) {
            walked.iter_mut().for_each(|ring| ring.reverse());
            for ring in self
                .rings
                .iter_mut()
                .filter(|ring| !ring.has_accepted && !ring.has_discarded)
            {
                ring.points.reverse();
            }
        }
        for i in 0..self.rings.len() {
            let ring = &self.rings[i];
            let is_alone = !ring.has_accepted && !ring.has_discarded && !ring.points.is_empty();
            if is_areal && is_negative && is_alone && ring_area(&ring.points) < 0.0 {
                self.rings[i].is_untouched_outside = !self.point_covered_by_original(ring.points[0]);
            }
        }
        let is_whole = |ring: &BufferedRing| !ring.has_accepted && !ring.has_discarded && !ring.is_untouched_outside;
        let alone = self.rings.into_iter().enumerate().filter(|(_, ring)| is_whole(ring));
        let alone = alone.map(|(i, ring)| ((0, i), ring.points));
        let walked = walked.into_iter().enumerate().map(|(i, ring)| ((RESULT, i), ring));
        assemble_buffer(alone.chain(walked).filter(|(_, ring)| !ring.is_empty()).collect())
    }
}

/// The pieces are counted from 1 in a turn.
fn piece_of(op: &TurnOperation) -> usize {
    op.seg_id.piece - 1
}

/// `place_on_ring_type`: which edge of a piece a point lies on
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Offsetted,
    Original,
    ToOffsetted,
    FromOffsetted,
}

/// `turn_in_ring_winding`
struct Winding {
    p: Point,
    is_convex: bool,
    count: i32,
    on_offsetted: i32,
    on_origin: i32,
    on_edge: i32,
    min_fraction: f64,
}

impl Winding {
    fn new(p: Point, is_convex: bool) -> Winding {
        Winding {
            p,
            is_convex,
            count: 0,
            on_offsetted: 0,
            on_origin: 0,
            on_edge: 0,
            min_fraction: f64::MAX,
        }
    }

    fn is_inside(&self) -> bool {
        self.count < 0 || self.on_origin > 0
    }

    fn is_on_boundary(&self) -> bool {
        self.on_origin == 0 && (self.on_offsetted > 0 || self.on_edge > 0 && self.min_fraction < 1.0e-3)
    }

    /// False: the point is outside, and nothing else needs to be asked.
    fn step(&mut self, a: Point, b: Point, place: Place) -> bool {
        let p = self.p;
        let side = rounded_side(a, b, p);
        if self.is_convex && side > 0 {
            self.count = 1;
            return false;
        }
        let between = |v: f64, a: f64, b: f64| if a < b { v >= a && v <= b } else { v >= b && v <= a };
        let in_range = between(p.x, a.x, b.x);
        if side == 0 && (in_range || a.x == b.x && between(p.y, a.y, b.y)) {
            self.on_boundary(a, b, place);
        }
        if in_range && self.on_offsetted + self.on_edge + self.on_origin == 0 {
            self.count += if a.x == p.x || b.x == p.x { side } else { 2 * side };
        }
        true
    }

    fn on_boundary(&mut self, a: Point, b: Point, place: Place) {
        match place {
            Place::Offsetted => self.on_offsetted += 1,
            Place::Original => self.on_origin += 1,
            Place::ToOffsetted | Place::FromOffsetted => {
                self.on_edge += 1;
                let (from_a, from_b) = (along(a, b, a, self.p), along(b, a, b, self.p));
                let length = from_a + from_b;
                if from_a >= 0.0 && from_b >= 0.0 && length > 0.0 {
                    let part = if place == Place::ToOffsetted { from_b } else { from_a };
                    self.min_fraction = self.min_fraction.min(part / length);
                }
            }
        }
    }
}

/// `side_rounded_input`: the side where the coordinates may be off by their last bit
fn rounded_side(a: Point, b: Point, p: Point) -> i32 {
    const EPSILON: f64 = f64::EPSILON / 2.0;
    let determinant = (a.x - p.x) * (b.y - p.y) - (a.y - p.y) * (b.x - p.x);
    let bound = (5.0 * EPSILON + 32.0 * EPSILON * EPSILON)
        * ((a.x.abs() + p.x.abs()) * (b.y.abs() + p.y.abs()) + (b.x.abs() + p.x.abs()) * (a.y.abs() + p.y.abs()));
    (determinant > bound) as i32 - (determinant < -bound) as i32
}

/// The polygons of the buffer of points, lines and polygons of one kind
pub(crate) fn buffer(
    points: &[Point],
    lines: &[Ring],
    polygons: &[Vec<Ring>],
    strategies: &Strategies,
) -> Vec<Vec<Ring>> {
    let mut collection = Collection {
        strategies: Resolved {
            distance: strategies.distance,
            join: strategies.join.unwrap_or(Join::Round(32)),
            end: strategies.end.unwrap_or(End::Round(32)),
            point: strategies.point.unwrap_or(PointShape::Circle(32)),
        },
        pieces: Vec::new(),
        rings: Vec::new(),
        originals: Vec::new(),
        linear_ends: Vec::new(),
        sections: Vec::new(),
        first_piece: None,
        deflates: false,
        has_deflated: false,
    };
    let is_wanted = || !is_stopped();
    points
        .iter()
        .take_while(|_| is_wanted())
        .for_each(|&p| collection.add_point(p));
    lines
        .iter()
        .take_while(|_| is_wanted())
        .for_each(|line| collection.add_line(line));
    for rings in polygons {
        for (i, ring) in rings.iter().enumerate().take_while(|_| is_wanted()) {
            collection.add_ring(ring, i > 0, i == 0 && rings.len() > 1);
        }
    }
    collection.finish(!polygons.is_empty())
}
