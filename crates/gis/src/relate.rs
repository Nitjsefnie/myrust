// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/within.cc, equals.cc, touches.cc, crosses.cc, overlaps.cc, gc_utils.cc; `relate` stands for Boost.Geometry's.

//! How two geometries lie to each other in the plane: the matrix of interiors, boundaries and exteriors (DE-9IM) and the relations read off it.
//!
//! Every segment is cut where the other geometry meets it, which is found without rounding. A piece lies on the other's line or ring as a whole
//! or not at all, so that only its middle has to be looked at. A collection counts as the union of its parts.

use crate::measure::{Parts, in_ring, intersects};
use crate::side::{on_segment, side};
use crate::{Geometry, Point};
use std::ops::ControlFlow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Interior,
    Boundary,
    Exterior,
}

/// The dimension of what each part of the first geometry has in common with each of the second; `None`: nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Matrix([[Option<u8>; 3]; 3]);

impl Matrix {
    fn set(&mut self, first: At, second: At, dimension: u8) {
        let cell = &mut self.0[first as usize][second as usize];
        *cell = (*cell).max(Some(dimension));
    }

    fn get(&self, first: At, second: At) -> Option<u8> {
        self.0[first as usize][second as usize]
    }
}

/// Of a line, or of a ring, whose inside lies left of it.
#[derive(Clone, Copy)]
struct Segment {
    a: Point,
    b: Point,
    is_ring: bool,
}

impl Segment {
    fn at(&self) -> At {
        if self.is_ring { At::Boundary } else { At::Interior }
    }

    fn point(&self, t: f64) -> Point {
        Point::new(
            self.a.x + (self.b.x - self.a.x) * t,
            self.a.y + (self.b.y - self.a.y) * t,
        )
    }

    /// Where a point of the line through the segment lies: 0 at its begin, 1 at its end.
    fn place(&self, p: Point) -> f64 {
        let (dx, dy) = (self.b.x - self.a.x, self.b.y - self.a.y);
        if dx.abs() >= dy.abs() {
            (p.x - self.a.x) / dx
        } else {
            (p.y - self.a.y) / dy
        }
    }

    fn may_meet(&self, o: &Segment) -> bool {
        self.a.x.max(self.b.x) >= o.a.x.min(o.b.x)
            && o.a.x.max(o.b.x) >= self.a.x.min(self.b.x)
            && self.a.y.max(self.b.y) >= o.a.y.min(o.b.y)
            && o.a.y.max(o.b.y) >= self.a.y.min(self.b.y)
    }

    fn runs_with(&self, o: &Segment) -> bool {
        (self.b.x - self.a.x) * (o.b.x - o.a.x) + (self.b.y - self.a.y) * (o.b.y - o.a.y) > 0.0
    }
}

/// How two segments meet, seen from the first.
enum Meeting {
    Cross(f64),
    /// An end of the other lies on it.
    Touch(f64),
    /// They have this stretch in common.
    Overlap(f64, f64),
}

fn meet(s: &Segment, o: &Segment) -> Option<Meeting> {
    if !s.may_meet(o) {
        return None;
    }
    let (sa, sb) = (side(s.a, s.b, o.a), side(s.a, s.b, o.b));
    if sa == 0 && sb == 0 {
        let (from, to) = (s.place(o.a), s.place(o.b));
        let (low, high) = (from.min(to).max(0.0), from.max(to).min(1.0));
        return (low < high).then_some(Meeting::Overlap(low, high));
    }
    if sa * sb < 0 && side(o.a, o.b, s.a) * side(o.a, o.b, s.b) < 0 {
        let cross = |p: Point| (o.b.x - o.a.x) * (p.y - o.a.y) - (o.b.y - o.a.y) * (p.x - o.a.x);
        let (from, to) = (cross(s.a), cross(s.b));
        return Some(Meeting::Cross(from / (from - to)));
    }
    let end = [(sa, o.a), (sb, o.b)]
        .into_iter()
        .find(|&(on, p)| on == 0 && on_segment(p, s.a, s.b));
    end.map(|(_, p)| Meeting::Touch(s.place(p)))
}

struct Shape<'a> {
    parts: Parts<'a>,
    segments: Vec<Segment>,
}

impl<'a> Shape<'a> {
    fn of(geometry: &'a Geometry) -> Shape<'a> {
        let parts = Parts::of(geometry);
        let lines = parts.lines.iter().map(|l| (&l[..], false));
        let rings = parts.polygons.iter().flat_map(|p| p.iter()).map(|r| (&r[..], true));
        let segments = lines
            .chain(rings)
            .flat_map(|(points, is_ring)| points.windows(2).map(move |w| (w[0], w[1], is_ring)))
            .filter(|(a, b, _)| a != b)
            .map(|(a, b, is_ring)| Segment { a, b, is_ring })
            .collect();
        Shape { parts, segments }
    }

    fn dimension(&self) -> u8 {
        match () {
            () if !self.parts.polygons.is_empty() => 2,
            () if !self.parts.lines.is_empty() => 1,
            () => 0,
        }
    }

    /// Where a point lies in the polygons alone.
    fn in_polygons(&self, p: Point) -> At {
        let mut at = At::Exterior;
        for rings in &self.parts.polygons {
            match in_ring(p, &rings[0]) {
                0 => at = At::Boundary,
                1 => match rings[1..].iter().map(|hole| in_ring(p, hole)).find(|&i| i >= 0) {
                    None => return At::Interior,
                    Some(0) => at = At::Boundary,
                    Some(_) => {}
                },
                _ => {}
            }
        }
        at
    }

    fn locate(&self, p: Point) -> At {
        let at = self.in_polygons(p);
        if at != At::Exterior {
            return at;
        }
        let lines = &self.parts.lines;
        if lines.iter().any(|l| l.windows(2).any(|w| on_segment(p, w[0], w[1]))) {
            // The end of an odd number of lines is a boundary.
            let ends = lines.iter().flat_map(|l| [l.first(), l.last()]);
            let is_end = ends.filter(|&end| end == Some(&p)).count() % 2 == 1;
            return if is_end { At::Boundary } else { At::Interior };
        }
        if self.parts.points.contains(&p) {
            At::Interior
        } else {
            At::Exterior
        }
    }

    /// Each point, and each end of a segment
    fn vertices(&self) -> impl Iterator<Item = Point> + '_ {
        let ends = self.segments.iter().flat_map(|s| [s.a, s.b]);
        self.parts.points.iter().copied().chain(ends)
    }

    /// What the segments of this geometry and the areas beside them have in common with the other.
    fn walk(&self, other: &Shape, set: &mut impl FnMut(At, At, u8)) {
        for s in &self.segments {
            let mut cuts = vec![0.0, 1.0];
            let mut shared: Vec<(f64, f64, &Segment)> = Vec::new();
            for o in &other.segments {
                match meet(s, o) {
                    None => {}
                    Some(Meeting::Touch(t)) => cuts.push(t),
                    Some(Meeting::Cross(t)) => {
                        set(s.at(), o.at(), 0);
                        cuts.push(t);
                    }
                    Some(Meeting::Overlap(from, to)) => {
                        cuts.extend([from, to]);
                        shared.push((from, to, o));
                    }
                }
            }
            cuts.sort_by(f64::total_cmp);
            for w in cuts.windows(2).filter(|w| w[0] < w[1]) {
                let middle = (w[0] + w[1]) / 2.0;
                let mut on = shared.iter().filter(|(from, to, _)| (*from..=*to).contains(&middle));
                let ring = on.clone().find(|(_, _, o)| o.is_ring);
                let of_areas = || match other.in_polygons(s.point(middle)) {
                    At::Interior => At::Interior,
                    _ => At::Exterior,
                };
                let at = match ring {
                    Some(_) => At::Boundary,
                    None if on.next().is_some() => At::Interior,
                    None => of_areas(),
                };
                set(s.at(), at, 1);
                if !s.is_ring {
                    continue;
                }
                let (left, right) = match ring {
                    Some((_, _, o)) if s.runs_with(o) => (At::Interior, At::Exterior),
                    Some(_) => (At::Exterior, At::Interior),
                    None => (of_areas(), of_areas()),
                };
                set(At::Interior, left, 2);
                set(At::Exterior, right, 2);
            }
        }
    }
}

/// `bg::relation`; the rings run as `Geometry::correct` leaves them.
fn relate(a: &Shape, b: &Shape) -> Matrix {
    let mut matrix = Matrix::default();
    for p in a.vertices().chain(b.vertices()) {
        matrix.set(a.locate(p), b.locate(p), 0);
    }
    a.walk(b, &mut |of_a, of_b, dimension| matrix.set(of_a, of_b, dimension));
    b.walk(a, &mut |of_b, of_a, dimension| matrix.set(of_a, of_b, dimension));
    matrix
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    Within,
    Equals,
    Touches,
    Crosses,
    Overlaps,
}

/// A collection has polygons that touch: their union is not made yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotUnited;

impl Geometry {
    fn is_collection(&self) -> bool {
        matches!(self, Geometry::Collection(_))
    }

    fn has_touching_areas(&self) -> bool {
        let parts = Parts::of(self).polygons;
        let of = |rings: &[crate::Ring]| Geometry::Polygon(rings.to_vec());
        let touch = |a, b| {
            relate(&Shape::of(&of(a)), &Shape::of(&of(b)))
                .get(At::Boundary, At::Boundary)
                .is_some()
        };
        self.is_collection() && (1..parts.len()).any(|i| parts[..i].iter().any(|other| touch(other, parts[i])))
    }
}

/// `geometry_collection_apply_overlaps`: parts of the same dimension.
fn parts_overlap(a: &Shape, b: &Shape) -> bool {
    let points = |s: &Shape| Geometry::Multipoint(s.parts.points.clone());
    let lines = |s: &Shape| Geometry::Multilinestring(s.parts.lines.iter().map(|l| l.to_vec()).collect());
    let areas = |s: &Shape| Geometry::Multipolygon(s.parts.polygons.iter().map(|p| p.to_vec()).collect());
    let of_kind = [(points(a), points(b)), (lines(a), lines(b)), (areas(a), areas(b))];
    let overlap = |(a, b): &(Geometry, Geometry)| relation(Relation::Overlaps, a, b) == Ok(Some(true));
    of_kind
        .iter()
        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
        .any(overlap)
}

/// Of two geometries that are not empty. `None`: the relation has no meaning for these dimensions, which is NULL.
pub fn relation(which: Relation, a: &Geometry, b: &Geometry) -> Result<Option<bool>, NotUnited> {
    use At::*;
    if a.has_touching_areas() || b.has_touching_areas() {
        return Err(NotUnited);
    }
    let of_collections = (a.is_collection(), b.is_collection());
    let (a_is_point, a, b) = (matches!(a, Geometry::Point(_)), Shape::of(a), Shape::of(b));
    let dimensions = (a.dimension(), b.dimension());
    match which {
        Relation::Within | Relation::Equals => {}
        Relation::Touches if dimensions == (0, 0) => return Ok(None),
        // MySQL asks it of the points of a collection first.
        Relation::Touches if of_collections == (false, true) && dimensions.0 == 0 && !b.parts.points.is_empty() => {
            return Ok(None);
        }
        Relation::Touches if of_collections == (true, false) && dimensions.1 == 0 && !a.parts.points.is_empty() => {
            return Ok(None);
        }
        Relation::Touches => {}
        Relation::Overlaps if dimensions.0 != dimensions.1 => return Ok(None),
        Relation::Overlaps if of_collections != (false, false) => return Ok(Some(parts_overlap(&a, &b))),
        Relation::Overlaps => {}
        Relation::Crosses if dimensions.0 == 2 || dimensions.1 == 0 => return Ok(None),
        Relation::Crosses if a_is_point => return Ok(Some(false)),
        Relation::Crosses => {}
    }
    let m = relate(&a, &b);
    let has = |x, y| m.get(x, y).is_some();
    let common = m.get(Interior, Interior);
    let is_inside = !has(Interior, Exterior) && !has(Boundary, Exterior);
    let covers = !has(Exterior, Interior) && !has(Exterior, Boundary);
    Ok(Some(match which {
        Relation::Within => common.is_some() && is_inside,
        Relation::Equals => common.is_some() && is_inside && covers,
        Relation::Touches => {
            common.is_none() && (has(Interior, Boundary) || has(Boundary, Interior) || has(Boundary, Boundary))
        }
        Relation::Crosses if dimensions == (1, 1) => {
            common == Some(0) && (of_collections == (false, false) || has(Interior, Exterior))
        }
        Relation::Crosses => common.is_some() && has(Interior, Exterior),
        Relation::Overlaps => (common == Some(dimensions.0)) && has(Interior, Exterior) && has(Exterior, Interior),
    }))
}

/// The segments of lines or rings, each with the number of its line and its place in there
fn numbered(lines: &[&[Point]], is_ring: bool) -> Vec<(usize, usize, Segment)> {
    let of_line = |(n, line): (usize, &&[Point])| {
        let segments = line.windows(2).filter(|w| w[0] != w[1]);
        let segments = segments.map(|w| Segment {
            a: w[0],
            b: w[1],
            is_ring,
        });
        segments.enumerate().map(|(i, s)| (n, i, s)).collect::<Vec<_>>()
    };
    lines.iter().enumerate().flat_map(of_line).collect()
}

fn has_duplicates(line: &[Point]) -> bool {
    line.windows(2).any(|w| w[0] == w[1])
}

/// `bg::is_simple` of a line or several: none meets itself but where it closes, or another but where both end.
fn lines_are_simple(lines: &[&[Point]]) -> bool {
    if lines.iter().any(|l| has_duplicates(l)) {
        return false;
    }
    let segments = numbered(lines, false);
    let is_closed = |line: usize| lines[line].first() == lines[line].last();
    let is_end =
        |line: usize, p: Point| !is_closed(line) && (lines[line].first() == Some(&p) || lines[line].last() == Some(&p));
    let bad = segments.iter().enumerate().try_for_each(|(k, (n, i, s))| {
        for (m, j, o) in &segments[k + 1..] {
            let common = [o.a, o.b].into_iter().filter(|&p| on_segment(p, s.a, s.b));
            let common = common.chain([s.a, s.b].into_iter().filter(|&p| on_segment(p, o.a, o.b)));
            let closes = *i == 0 && *j + 2 == lines[*n].len() && is_closed(*n);
            let good = match meet(s, o).or_else(|| meet(o, s)) {
                Some(Meeting::Cross(_) | Meeting::Overlap(..)) => false,
                _ if n == m && *j == i + 1 => true,
                _ if n == m => common.into_iter().all(|p| closes && p == s.a),
                _ => common.into_iter().all(|p| is_end(*n, p) && is_end(*m, p)),
            };
            if !good {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    bad.is_continue()
}

/// `interiors_intersect`
fn interiors_meet(a: &Geometry, b: &Geometry) -> Result<bool, NotUnited> {
    if a.is_empty() || b.is_empty() || !intersects(a, b) {
        return Ok(false);
    }
    Ok(relation(Relation::Touches, a, b)? != Some(true))
}

/// `bg::is_valid` of rings whose first is the outer one: closed, without spikes, no two of them crossing, the holes inside and what is left in
/// one piece.
fn polygon_is_valid(rings: &[crate::Ring]) -> bool {
    let lines: Vec<&[Point]> = rings.iter().map(|r| &r[..]).collect();
    let segments = numbered(&lines, true);
    let mut counts = vec![0; rings.len()];
    segments.iter().for_each(|(n, ..)| counts[*n] += 1);
    if counts.iter().any(|&n| n < 3) {
        return false;
    }
    // Rings that touch: a circle of them would cut the inside in two.
    let mut group: Vec<usize> = (0..rings.len()).collect();
    let mut touching: Vec<(usize, usize, Point)> = Vec::new();
    for (k, (n, i, s)) in segments.iter().enumerate() {
        for (m, j, o) in &segments[k + 1..] {
            if let Some(Meeting::Cross(_) | Meeting::Overlap(..)) = meet(s, o) {
                return false;
            }
            let ends = [o.a, o.b].into_iter().filter(|&p| on_segment(p, s.a, s.b));
            let other_ends = [s.a, s.b].into_iter().filter(|&p| on_segment(p, o.a, o.b));
            if n == m {
                let is_next = *j == i + 1 || (*i == 0 && *j + 1 == counts[*n]);
                if !is_next && ends.chain(other_ends).next().is_some() {
                    return false;
                }
                continue;
            }
            for p in ends.chain(other_ends) {
                let known = (*n, *m, p);
                if touching.contains(&known) {
                    continue;
                }
                touching.push(known);
                let (x, y) = (group[*n], group[*m]);
                if x == y {
                    return false;
                }
                group.iter_mut().filter(|g| **g == y).for_each(|g| *g = x);
            }
        }
    }
    // A point of each hole that is not on the outer ring, or on another hole, tells where the hole is.
    let place = |hole: &crate::Ring, of: &crate::Ring| hole.iter().map(|&p| in_ring(p, of)).find(|&i| i != 0);
    let holes = &rings[1..];
    holes.iter().all(|hole| place(hole, &rings[0]) == Some(1))
        && holes.iter().enumerate().all(|(i, hole)| {
            let others = holes.iter().enumerate().filter(|(j, _)| *j != i);
            others.into_iter().all(|(_, other)| place(hole, other) != Some(1))
        })
}

impl Geometry {
    /// `Is_simple`
    pub fn is_simple(&self) -> Result<bool, NotUnited> {
        let rings_are_simple = |rings: &Vec<crate::Ring>| !rings.iter().any(|r| has_duplicates(r));
        Ok(match self {
            Geometry::Point(_) => true,
            Geometry::Polygon(rings) => rings_are_simple(rings),
            Geometry::Multipolygon(polygons) => polygons.iter().all(rings_are_simple),
            Geometry::Multipoint(points) => points.iter().enumerate().all(|(i, p)| !points[i + 1..].contains(p)),
            Geometry::Linestring(line) => lines_are_simple(&[line]),
            Geometry::Multilinestring(lines) => {
                let lines: Vec<&[Point]> = lines.iter().map(|l| &l[..]).collect();
                lines_are_simple(&lines)
            }
            Geometry::Collection(parts) => {
                for (i, part) in parts.iter().enumerate() {
                    if !part.is_simple()? {
                        return Ok(false);
                    }
                    for before in &parts[..i] {
                        if interiors_meet(part, before)? {
                            return Ok(false);
                        }
                    }
                }
                true
            }
        })
    }

    /// `Is_valid`, of a geometry whose rings are right (`correct`).
    pub fn is_valid(&self) -> bool {
        match self {
            Geometry::Point(_) | Geometry::Multipoint(_) => true,
            Geometry::Linestring(line) => line.iter().any(|p| *p != line[0]),
            Geometry::Multilinestring(lines) => lines.iter().all(|l| l.iter().any(|p| *p != l[0])),
            Geometry::Polygon(rings) => polygon_is_valid(rings),
            Geometry::Multipolygon(polygons) => {
                let apart = |a: &Vec<crate::Ring>, b: &Vec<crate::Ring>| {
                    let (a, b) = (Geometry::Polygon(a.clone()), Geometry::Polygon(b.clone()));
                    let m = relate(&Shape::of(&a), &Shape::of(&b));
                    m.get(At::Interior, At::Interior).is_none() && m.get(At::Boundary, At::Boundary) != Some(1)
                };
                polygons.iter().all(|p| polygon_is_valid(p))
                    && (polygons.iter().enumerate()).all(|(i, a)| polygons[i + 1..].iter().all(|b| apart(a, b)))
            }
            Geometry::Collection(parts) => parts.iter().all(Geometry::is_valid),
        }
    }
}
