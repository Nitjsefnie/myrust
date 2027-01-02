// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/within.cc, equals.cc, touches.cc, crosses.cc, overlaps.cc, gc_utils.cc; `relate` stands for Boost.Geometry's.

//! How two geometries lie to each other in the plane: the matrix of interiors, boundaries and exteriors (DE-9IM) and the relations read off it.
//!
//! Each point is looked for in the other geometry; of lines and areas the turns tell it.

use crate::measure::{Parts, intersects};
use crate::overlay::areal::{Cell, areas_are_equal, relate_areas};
use crate::overlay::lineal::{relate_line_area, relate_lines};
use crate::overlay::{Shape, in_ring, on_segment, same_point, side};
use crate::set_operation::InvalidGeometry;
use crate::{Geometry, Point};
use std::ops::ControlFlow;

pub use crate::relate_collection::relation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum At {
    Interior,
    Boundary,
    Exterior,
}

/// The dimension of what each part of the first geometry has in common with each of the second; `None`: nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Matrix([[Option<u8>; 3]; 3]);

impl Matrix {
    pub(crate) fn set(&mut self, first: At, second: At, dimension: u8) {
        let cell = &mut self.0[first as usize][second as usize];
        *cell = (*cell).max(Some(dimension));
    }

    pub(crate) fn get(&self, first: At, second: At) -> Option<u8> {
        self.0[first as usize][second as usize]
    }
}

#[derive(Clone, Copy)]
struct Segment {
    a: Point,
    b: Point,
}

impl Segment {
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

    /// Or share a stretch; not where an end lies on the other.
    fn crosses(&self, o: &Segment) -> bool {
        if !self.may_meet(o) {
            return false;
        }
        let (at_a, at_b) = (side(self.a, self.b, o.a), side(self.a, self.b, o.b));
        if at_a == 0 && at_b == 0 {
            let (from, to) = (self.place(o.a), self.place(o.b));
            return from.min(to).max(0.0) < from.max(to).min(1.0);
        }
        at_a * at_b < 0 && side(o.a, o.b, self.a) * side(o.a, o.b, self.b) < 0
    }
}

const COMMON_INTERIOR: &[Cell] = &[(At::Interior, At::Interior)];
const WITHIN: &[Cell] = &[
    (At::Interior, At::Interior),
    (At::Interior, At::Exterior),
    (At::Boundary, At::Exterior),
];
const INSIDE: &[Cell] = &[
    (At::Interior, At::Interior),
    (At::Interior, At::Boundary),
    (At::Boundary, At::Interior),
    (At::Boundary, At::Boundary),
    (At::Interior, At::Exterior),
    (At::Boundary, At::Exterior),
];
const TOUCHES: &[Cell] = &[
    (At::Interior, At::Interior),
    (At::Interior, At::Boundary),
    (At::Boundary, At::Interior),
    (At::Boundary, At::Boundary),
];
const OVERLAPS: &[Cell] = &[
    (At::Interior, At::Interior),
    (At::Interior, At::Exterior),
    (At::Exterior, At::Interior),
];

fn place_of(p: Point, geometry: &Geometry) -> At {
    match Shape::of(geometry).map(|shape| shape.locate(p)) {
        Some(1) => At::Interior,
        Some(0) => At::Boundary,
        None if Parts::of(geometry).points.iter().any(|&q| same_point(p, q)) => At::Interior,
        _ => At::Exterior,
    }
}

/// `bg::relate` of two that are no collections, with masks that look at the cells in `asked`; others may be missing.
fn relate(a: &Geometry, b: &Geometry, asked: &[Cell]) -> Matrix {
    if let (Some(a), Some(b)) = (Shape::of(a), Shape::of(b)) {
        return match (a.is_areal(), b.is_areal()) {
            (true, true) => relate_areas(&a, &b, asked),
            (false, false) => relate_lines(&a, &b),
            (false, true) => relate_line_area(&a, &b, false),
            (true, false) => relate_line_area(&b, &a, true),
        };
    }
    let mut matrix = Matrix::default();
    for p in Parts::of(a).points {
        matrix.set(At::Interior, place_of(p, b), 0);
    }
    for p in Parts::of(b).points {
        matrix.set(place_of(p, a), At::Interior, 0);
    }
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

/// `bg::relate` with the mask `T********`: the dimension of what the interiors share
pub(crate) fn common_interior(a: &Geometry, b: &Geometry) -> Option<u8> {
    relate(a, b, COMMON_INTERIOR).get(At::Interior, At::Interior)
}

/// `bg::covered_by`, which MySQL does not ask for more dimensions in fewer.
pub(crate) fn covered_by(a: &Geometry, b: &Geometry) -> bool {
    if a.dimension() > b.dimension() {
        return false;
    }
    let m = relate(a, b, INSIDE);
    m.get(At::Interior, At::Exterior).is_none() && m.get(At::Boundary, At::Exterior).is_none()
}

/// [`relation`] of two that are no collections
pub(crate) fn relation_of_single(which: Relation, a: &Geometry, b: &Geometry) -> Option<bool> {
    use At::*;
    // `reverse_dispatch`, by `geometry_id`
    let id = |geometry: &Geometry| {
        let is_multi = matches!(
            geometry,
            Geometry::Multipoint(_) | Geometry::Multilinestring(_) | Geometry::Multipolygon(_)
        );
        (is_multi, geometry.dimension())
    };
    let (a, b) = if which == Relation::Touches && id(a) > id(b) {
        (b, a)
    } else {
        (a, b)
    };
    let dimensions = (a.dimension(), b.dimension());
    match which {
        Relation::Touches if dimensions == (Some(0), Some(0)) => return None,
        Relation::Overlaps if dimensions.0 != dimensions.1 => return None,
        Relation::Crosses if dimensions.0 == Some(2) || dimensions.1 == Some(0) => return None,
        Relation::Crosses if matches!(a, Geometry::Point(_)) => return Some(false),
        // Even where a line is but a point
        Relation::Equals if dimensions.0 != dimensions.1 => return Some(false),
        Relation::Within if dimensions.0 > dimensions.1 => return Some(false),
        _ => {}
    }
    if let (Relation::Equals, Some(a), Some(b)) = (which, Shape::of(a), Shape::of(b))
        && a.is_areal()
    {
        return Some(areas_are_equal(&a, &b));
    }
    let asked = match which {
        Relation::Within => WITHIN,
        Relation::Touches => TOUCHES,
        // Of areas only the first comes here.
        Relation::Overlaps | Relation::Crosses | Relation::Equals => OVERLAPS,
    };
    let m = relate(a, b, asked);
    let has = |x, y| m.get(x, y).is_some();
    let common = m.get(Interior, Interior);
    let is_inside = !has(Interior, Exterior) && !has(Boundary, Exterior);
    let covers = !has(Exterior, Interior) && !has(Exterior, Boundary);
    Some(match which {
        Relation::Within => common.is_some() && is_inside,
        Relation::Equals => common.is_some() && is_inside && covers,
        Relation::Touches => {
            common.is_none() && (has(Interior, Boundary) || has(Boundary, Interior) || has(Boundary, Boundary))
        }
        Relation::Crosses if dimensions == (Some(1), Some(1)) => common == Some(0),
        Relation::Crosses => common.is_some() && has(Interior, Exterior),
        Relation::Overlaps => {
            common.map(u32::from) == dimensions.0 && has(Interior, Exterior) && has(Exterior, Interior)
        }
    })
}

/// The segments of lines or rings, each with the number of its line and its place in there
fn numbered(lines: &[&[Point]]) -> Vec<(usize, usize, Segment)> {
    let of_line = |(n, line): (usize, &&[Point])| {
        let segments = line.windows(2).filter(|w| w[0] != w[1]);
        let segments = segments.map(|w| Segment { a: w[0], b: w[1] });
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
    let segments = numbered(lines);
    let is_closed = |line: usize| lines[line].first() == lines[line].last();
    let is_end =
        |line: usize, p: Point| !is_closed(line) && (lines[line].first() == Some(&p) || lines[line].last() == Some(&p));
    let bad = segments.iter().enumerate().try_for_each(|(k, (n, i, s))| {
        for (m, j, o) in &segments[k + 1..] {
            let common = [o.a, o.b].into_iter().filter(|&p| on_segment(p, s.a, s.b));
            let common = common.chain([s.a, s.b].into_iter().filter(|&p| on_segment(p, o.a, o.b)));
            let closes = *i == 0 && *j + 2 == lines[*n].len() && is_closed(*n);
            let good = match () {
                () if s.crosses(o) || o.crosses(s) => false,
                () if n == m && *j == i + 1 => true,
                () if n == m => common.into_iter().all(|p| closes && p == s.a),
                () => common.into_iter().all(|p| is_end(*n, p) && is_end(*m, p)),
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
fn interiors_meet(a: &Geometry, b: &Geometry) -> Result<bool, InvalidGeometry> {
    if a.is_empty() || b.is_empty() || !intersects(a, b) {
        return Ok(false);
    }
    Ok(relation(Relation::Touches, a, b)? != Some(true))
}

/// `bg::is_valid` of rings whose first is the outer one: closed, without spikes, no two of them crossing, the holes inside and what is left in
/// one piece.
fn polygon_is_valid(rings: &[crate::Ring]) -> bool {
    let lines: Vec<&[Point]> = rings.iter().map(|r| &r[..]).collect();
    let segments = numbered(&lines);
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
            if s.crosses(o) {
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
    pub fn is_simple(&self) -> Result<bool, InvalidGeometry> {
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
                    let m = relate_areas(&Shape::polygon(a), &Shape::polygon(b), TOUCHES);
                    m.get(At::Interior, At::Interior).is_none() && m.get(At::Boundary, At::Boundary) != Some(1)
                };
                polygons.iter().all(|p| polygon_is_valid(p))
                    && (polygons.iter().enumerate()).all(|(i, a)| polygons[i + 1..].iter().all(|b| apart(a, b)))
            }
            Geometry::Collection(parts) => parts.iter().all(Geometry::is_valid),
        }
    }
}
