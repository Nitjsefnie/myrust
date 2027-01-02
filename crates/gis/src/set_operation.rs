// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/union_functor.cc, difference_functor.cc, intersection_functor.cc, symdifference_functor.cc, so_utils.cc,
// gc_utils.cc.

//! Union, intersection and differences of geometries in the plane.

use crate::measure::Parts;
use crate::overlay::linear::{line_with_area, lines_with_lines, points_on_lines, points_with_area};
use crate::overlay::{OverlayType, Shape, overlay, same_point};
use crate::relate::{Relation, relation};
use crate::{Geometry, Point, Ring};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOperation {
    Union,
    Difference,
    Intersection,
    SymDifference,
}

/// `invalid_geometry_exception`: all that a collection holds cancels out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidGeometry;

type Found<T = Geometry> = Result<T, InvalidGeometry>;

/// A geometry without collections, by its dimension
enum Simple<'a> {
    Points(&'a [Point]),
    Lines(Shape<'a>),
    Areas(Shape<'a>),
}

fn simple(geometry: &Geometry) -> Simple<'_> {
    match geometry {
        Geometry::Point(p) => Simple::Points(std::slice::from_ref(p)),
        Geometry::Multipoint(points) => Simple::Points(points),
        Geometry::Linestring(line) => Simple::Lines(Shape::line(line)),
        Geometry::Multilinestring(lines) => Simple::Lines(Shape::lines(lines)),
        Geometry::Polygon(rings) => Simple::Areas(Shape::polygon(rings)),
        Geometry::Multipolygon(polygons) => Simple::Areas(Shape::polygons(polygons)),
        Geometry::Collection(_) => unreachable!("collections are taken apart before"),
    }
}

/// The points, lines and polygons of a collection (`split_gc`)
#[derive(Default)]
pub(crate) struct Split {
    pub points: Vec<Point>,
    pub lines: Vec<Ring>,
    pub areas: Vec<Vec<Ring>>,
}

impl Split {
    fn add(&mut self, geometry: &Geometry) {
        match geometry {
            Geometry::Point(p) => self.points.push(*p),
            Geometry::Multipoint(points) => self.points.extend_from_slice(points),
            Geometry::Linestring(line) => self.lines.push(line.clone()),
            Geometry::Multilinestring(lines) => self.lines.extend_from_slice(lines),
            Geometry::Polygon(rings) => self.areas.push(rings.clone()),
            Geometry::Multipolygon(polygons) => self.areas.extend_from_slice(polygons),
            Geometry::Collection(parts) => parts.iter().for_each(|part| self.add(part)),
        }
    }

    /// `split_gc`
    pub(crate) fn without_union(parts: &[&Geometry]) -> Split {
        let mut split = Split::default();
        parts.iter().for_each(|part| split.add(part));
        split
    }

    /// `gc_union`: what is left of a collection once its parts do not overlap.
    pub(crate) fn of(parts: &[&Geometry]) -> Found<Split> {
        let split = Split::without_union(parts);
        let mut union = Split::default();
        for rings in split.areas {
            let areas = Geometry::Multipolygon(std::mem::take(&mut union.areas));
            union.add(&apply(SetOperation::Union, &areas, &Geometry::Polygon(rings))?);
        }
        let areas = Geometry::Multipolygon(std::mem::take(&mut union.areas));
        let lines = apply(
            SetOperation::Difference,
            &Geometry::Multilinestring(split.lines),
            &areas,
        )?;
        let points = apply(SetOperation::Difference, &Geometry::Multipoint(split.points), &lines)?;
        let points = apply(SetOperation::Difference, &points, &areas)?;
        [areas, lines, points].iter().for_each(|geometry| union.add(geometry));
        if union.is_empty() {
            return Err(InvalidGeometry);
        }
        Ok(union)
    }

    fn is_empty(&self) -> bool {
        self.points.is_empty() && self.lines.is_empty() && self.areas.is_empty()
    }

    pub(crate) fn into_geometries(self) -> [Geometry; 3] {
        [
            Geometry::Multipoint(self.points),
            Geometry::Multilinestring(self.lines),
            Geometry::Multipolygon(self.areas),
        ]
    }

    /// Those of its three parts that are not empty, areas first
    fn into_parts(self) -> Vec<Geometry> {
        let parts = self.into_geometries().into_iter().rev();
        parts.filter(|part| !is_empty(part)).collect()
    }
}

/// `remove_duplicates`: of parts that are equal only the first stays.
fn remove_duplicates(geometry: Geometry) -> Geometry {
    fn unique<T: Clone>(parts: Vec<T>, make: impl Fn(T) -> Geometry) -> Vec<T> {
        let mut kept: Vec<(T, Geometry)> = Vec::new();
        for part in parts {
            let geometry = make(part.clone());
            if !kept.iter().any(|(_, other)| are_equal(&geometry, other)) {
                kept.push((part, geometry));
            }
        }
        kept.into_iter().map(|(part, _)| part).collect()
    }
    match geometry {
        Geometry::Multipoint(points) => {
            let mut kept: Vec<Point> = Vec::with_capacity(points.len());
            for p in points {
                if !kept.iter().any(|&q| same_point(p, q)) {
                    kept.push(p);
                }
            }
            Geometry::Multipoint(kept)
        }
        Geometry::Multilinestring(lines) => Geometry::Multilinestring(unique(lines, Geometry::Linestring)),
        Geometry::Multipolygon(polygons) => Geometry::Multipolygon(unique(polygons, Geometry::Polygon)),
        Geometry::Collection(parts) => {
            let parts = parts.into_iter().filter(|part| !is_empty(part));
            Geometry::Collection(unique(parts.map(remove_duplicates).collect(), |part| part))
        }
        single => single,
    }
}

/// `Equals`. With other rectangles two are not equal, but for a line that stands still on the other.
fn are_equal(a: &Geometry, b: &Geometry) -> bool {
    let (m, n) = (a.mbr(), b.mbr());
    let same_corners = same_point(Point::new(m.xmin, m.ymin), Point::new(n.xmin, n.ymin))
        && same_point(Point::new(m.xmax, m.ymax), Point::new(n.xmax, n.ymax));
    let stands_still = |line: &&[Point]| line.windows(2).any(|w| same_point(w[0], w[1]));
    let is_odd = |geometry: &Geometry| Parts::of(geometry).lines.iter().any(stands_still);
    (same_corners || is_odd(a) || is_odd(b)) && relation(Relation::Equals, a, b) == Ok(Some(true))
}

/// `narrow_geometry`: a collection of one part is that part.
fn narrow(geometry: Geometry) -> Geometry {
    match geometry {
        Geometry::Multipoint(points) if points.len() == 1 => Geometry::Point(points[0]),
        Geometry::Multilinestring(mut lines) if lines.len() == 1 => Geometry::Linestring(lines.remove(0)),
        Geometry::Multipolygon(mut polygons) if polygons.len() == 1 => Geometry::Polygon(polygons.remove(0)),
        Geometry::Collection(mut parts) if parts.len() == 1 => narrow(parts.remove(0)),
        geometry => geometry,
    }
}

/// `Geometry::is_empty`. A point without a number, as an overflow gives it, is empty.
pub(crate) fn is_empty(geometry: &Geometry) -> bool {
    let is_nowhere = |p: &Point| p.x.is_nan() || p.y.is_nan();
    match geometry {
        Geometry::Point(p) => is_nowhere(p),
        Geometry::Multipoint(points) => points.iter().all(is_nowhere),
        Geometry::Collection(parts) => parts.iter().all(is_empty),
        geometry => geometry.num_geometries() == Some(0),
    }
}

/// The parts one by one, as a collection or as what holds only such parts
fn collect(areas: &Geometry, lines: Vec<Ring>, points: Vec<Point>) -> Geometry {
    if lines.is_empty() && points.is_empty() {
        return areas.clone();
    }
    let mut parts = areas.clone().into_parts();
    parts.extend(lines.into_iter().map(Geometry::Linestring));
    parts.extend(points.into_iter().map(Geometry::Point));
    Geometry::Collection(parts)
}

fn points_beyond(points: &[Point], shape: &Shape) -> Vec<Point> {
    points_by(points, shape, false)
}

/// The points that the shape holds, or those that it does not
fn points_by(points: &[Point], shape: &Shape, are_held: bool) -> Vec<Point> {
    let on_lines = (!shape.is_areal()).then(|| points_on_lines(points, shape));
    let is_held = |p: Point| match &on_lines {
        Some(common) => common.iter().any(|&q| same_point(p, q)),
        None => shape.locate(p) >= 0,
    };
    points.iter().copied().filter(|&p| is_held(p) == are_held).collect()
}

fn lines_beyond_area(lines: &Shape, area: &Shape) -> Vec<Ring> {
    let lines = lines.each_line();
    lines
        .flat_map(|line| line_with_area(line, area, OverlayType::Difference))
        .collect()
}

fn union(a: &Geometry, b: &Geometry) -> Geometry {
    match (simple(a), simple(b)) {
        (Simple::Points(a), Simple::Points(b)) => {
            let beyond = b.iter().filter(|q| !a.iter().any(|p| same_point(**q, *p)));
            Geometry::Multipoint(a.iter().chain(beyond).copied().collect())
        }
        (Simple::Points(a), Simple::Lines(shape) | Simple::Areas(shape)) => {
            collect(b, Vec::new(), points_beyond(a, &shape))
        }
        (Simple::Lines(shape) | Simple::Areas(shape), Simple::Points(b)) => {
            collect(a, Vec::new(), points_beyond(b, &shape))
        }
        (Simple::Lines(a), Simple::Lines(b)) => {
            let mut lines: Vec<Ring> = a.each_line().cloned().collect();
            lines.extend(lines_with_lines(&b, &a, OverlayType::Difference).lines);
            Geometry::Multilinestring(lines)
        }
        (Simple::Lines(lines), Simple::Areas(area)) => collect(b, lines_beyond_area(&lines, &area), Vec::new()),
        (Simple::Areas(area), Simple::Lines(lines)) => collect(a, lines_beyond_area(&lines, &area), Vec::new()),
        (Simple::Areas(a), Simple::Areas(b)) => Geometry::Multipolygon(overlay(&a, &b, OverlayType::Union)),
    }
}

/// What `a` has beyond `b`; one of a higher dimension is as it was.
fn difference(a: &Geometry, b: &Geometry) -> Geometry {
    match (simple(a), simple(b)) {
        (Simple::Points(a), Simple::Points(b)) => {
            let beyond = a.iter().filter(|p| !b.iter().any(|q| same_point(**p, *q)));
            Geometry::Multipoint(beyond.copied().collect())
        }
        (Simple::Points(a), Simple::Lines(shape) | Simple::Areas(shape)) => {
            Geometry::Multipoint(points_beyond(a, &shape))
        }
        (Simple::Lines(a), Simple::Lines(b)) => {
            Geometry::Multilinestring(lines_with_lines(&a, &b, OverlayType::Difference).lines)
        }
        (Simple::Lines(lines), Simple::Areas(area)) => Geometry::Multilinestring(lines_beyond_area(&lines, &area)),
        (Simple::Areas(a), Simple::Areas(b)) => Geometry::Multipolygon(overlay(&a, &b, OverlayType::Difference)),
        _ => a.clone(),
    }
}

/// `remove_overlapping_mpt_mls_mpy`: points and lines only where there is nothing larger.
fn without_overlaps(points: Vec<Point>, lines: Vec<Ring>, areas: Vec<Vec<Ring>>) -> Geometry {
    let points = points_beyond(&points, &Shape::lines(&lines));
    let points = points_beyond(&points, &Shape::polygons(&areas));
    let lines = match areas.is_empty() {
        true => lines,
        false => lines_beyond_area(&Shape::lines(&lines), &Shape::polygons(&areas)),
    };
    let parts = [
        Geometry::Multipoint(points),
        Geometry::Multilinestring(lines),
        Geometry::Multipolygon(areas),
    ];
    Geometry::Collection(parts.into_iter().filter(|part| !is_empty(part)).map(narrow).collect())
}

fn intersection(a: &Geometry, b: &Geometry) -> Geometry {
    match (simple(a), simple(b)) {
        (Simple::Points(mut a), Simple::Points(mut b)) => {
            if a.len() > b.len() {
                std::mem::swap(&mut a, &mut b);
            }
            let common = a.iter().filter(|p| b.iter().any(|q| same_point(**p, *q)));
            without_overlaps(common.copied().collect(), Vec::new(), Vec::new())
        }
        (Simple::Points(points), Simple::Lines(shape) | Simple::Areas(shape))
        | (Simple::Lines(shape) | Simple::Areas(shape), Simple::Points(points)) => {
            without_overlaps(points_by(points, &shape, true), Vec::new(), Vec::new())
        }
        (Simple::Lines(a), Simple::Lines(b)) => {
            let common = lines_with_lines(&a, &b, OverlayType::Intersection);
            without_overlaps(common.points, common.lines, Vec::new())
        }
        (Simple::Lines(lines), Simple::Areas(area)) | (Simple::Areas(area), Simple::Lines(lines)) => {
            // `apply_bg_brute_force_intersection`
            let points = points_with_area(&lines, &area);
            let inside = lines
                .each_line()
                .flat_map(|line| line_with_area(line, &area, OverlayType::Intersection));
            let inside: Vec<Ring> = inside.collect();
            let points = points_beyond(&points, &Shape::lines(&inside));
            let lines = inside.into_iter().map(Geometry::Linestring);
            Geometry::Collection(lines.chain(points.into_iter().map(Geometry::Point)).collect())
        }
        (Simple::Areas(a), Simple::Areas(b)) => {
            let areas = overlay(&a, &b, OverlayType::Intersection);
            let mut common = lines_with_lines(&a.boundary(), &b.boundary(), OverlayType::Intersection);
            if !areas.is_empty() {
                let boundary = Shape::polygons(&areas).boundary();
                common.lines = lines_with_lines(&Shape::lines(&common.lines), &boundary, OverlayType::Difference).lines;
                common.points = points_beyond(&common.points, &boundary);
            }
            without_overlaps(common.points, common.lines, areas)
        }
    }
}

fn sym_difference(a: &Geometry, b: &Geometry) -> Geometry {
    match (simple(a), simple(b)) {
        (Simple::Points(_), Simple::Points(_)) => {
            let Geometry::Multipoint(all) = union(a, b) else {
                return Geometry::Multipoint(Vec::new());
            };
            let both = |p: &Point| {
                [a, b]
                    .iter()
                    .all(|g| matches!(simple(g), Simple::Points(points) if points.iter().any(|q| same_point(*p, *q))))
            };
            Geometry::Multipoint(all.into_iter().filter(|p| !both(p)).collect())
        }
        // The larger one as it is, and what the smaller one has beyond it
        (Simple::Points(points), Simple::Lines(shape) | Simple::Areas(shape)) => {
            let parts = std::iter::once(b.clone()).filter(|g| !is_empty(g));
            let points = points_beyond(points, &shape).into_iter().map(Geometry::Point);
            Geometry::Collection(parts.chain(points).collect())
        }
        (Simple::Lines(lines), Simple::Areas(area)) => {
            let parts = std::iter::once(b.clone()).filter(|g| !is_empty(g));
            let lines = lines_beyond_area(&lines, &area).into_iter().map(Geometry::Linestring);
            Geometry::Collection(parts.chain(lines).collect())
        }
        (Simple::Lines(a), Simple::Lines(b)) => {
            let mut lines = lines_with_lines(&a, &b, OverlayType::Difference).lines;
            lines.extend(lines_with_lines(&b, &a, OverlayType::Difference).lines);
            Geometry::Multilinestring(lines)
        }
        (Simple::Areas(a), Simple::Areas(b)) => {
            // `sym_difference_areal_areal`
            let beyond_b = overlay(&a, &b, OverlayType::Difference);
            let beyond_a = overlay(&b, &a, OverlayType::Difference);
            Geometry::Multipolygon(overlay(
                &Shape::polygons(&beyond_b),
                &Shape::polygons(&beyond_a),
                OverlayType::Union,
            ))
        }
        _ => sym_difference(b, a),
    }
}

/// `geometry_collection_apply_difference`, `geometry_collection_apply_intersection`: part by part
fn apply_to_parts(operation: SetOperation, collection: &Geometry, other: &Geometry) -> Found {
    let mut parts = Split::of(&[collection])?.into_parts();
    if parts.len() == 1 {
        return apply(operation, &parts.remove(0), other);
    }
    let mut result = Vec::new();
    for part in parts {
        let found = apply(operation, &part, other)?;
        result.extend(found.into_parts());
    }
    Ok(Geometry::Collection(result))
}

/// `symdifference_pointlike_geomcol`, `symdifference_linear_geomcol`, `symdifference_areal_geomcol`
fn sym_difference_with_collection(a: &Geometry, collection: &Geometry) -> Found {
    if is_empty(collection) {
        return Ok(a.clone());
    }
    let Split { points, lines, areas } = Split::of(&[collection])?;
    let (points, lines) = (Geometry::Multipoint(points), Geometry::Multilinestring(lines));
    let areas = Geometry::Multipolygon(areas);
    let parts = match a.dimension() {
        Some(0) => {
            let beyond = difference(&difference(&sym_difference(a, &points), &lines), &areas);
            vec![beyond, lines, areas]
        }
        Some(1) => {
            let beyond = difference(a, &areas);
            let of_lines = apply(SetOperation::SymDifference, &lines, &beyond)?;
            vec![areas, of_lines, difference(&points, a)]
        }
        _ => {
            let of_areas = apply(SetOperation::SymDifference, a, &areas)?;
            vec![of_areas, difference(&lines, a), difference(&points, a)]
        }
    };
    Ok(Geometry::Collection(
        parts.into_iter().filter(|part| !is_empty(part)).collect(),
    ))
}

/// `Union::operator()` and those of the other three
pub(crate) fn apply(operation: SetOperation, a: &Geometry, b: &Geometry) -> Found {
    let is_collection = |g: &Geometry| matches!(g, Geometry::Collection(_));
    let result = match (operation, is_collection(a), is_collection(b)) {
        (SetOperation::Difference, false, false) => difference(a, b),
        (SetOperation::Difference, true, _) => match a.is_empty() {
            true => Geometry::Collection(Vec::new()),
            false => apply_to_parts(operation, a, b)?,
        },
        (SetOperation::Difference, false, true) => {
            // A single geometry becomes one of several: that decides with which turn a ring begins.
            let mut rest = match a.clone() {
                Geometry::Point(p) => Geometry::Multipoint(vec![p]),
                Geometry::Linestring(line) => Geometry::Multilinestring(vec![line]),
                Geometry::Polygon(rings) => Geometry::Multipolygon(vec![rings]),
                several => several,
            };
            for part in b.clone().into_parts() {
                rest = apply(operation, &rest, &part)?;
            }
            rest
        }
        // The simpler one comes first.
        (_, false, false) if a.geometry_type() as u32 > b.geometry_type() as u32 => return apply(operation, b, a),
        (SetOperation::Union, false, false) => union(a, b),
        (SetOperation::Intersection, false, false) => intersection(a, b),
        (SetOperation::SymDifference, false, false) => sym_difference(a, b),
        (SetOperation::Union, ..) => {
            let (a, b) = if is_collection(a) { (a, b) } else { (b, a) };
            if is_empty(a) && is_empty(b) {
                Geometry::Collection(Vec::new())
            } else {
                let mut parts = Split::of(&[a, b])?.into_parts();
                match parts.len() {
                    1 => parts.remove(0),
                    _ => Geometry::Collection(parts.into_iter().flat_map(Geometry::into_parts).collect()),
                }
            }
        }
        (SetOperation::Intersection, ..) => {
            let (a, b) = if is_collection(a) { (a, b) } else { (b, a) };
            match is_empty(a) || is_empty(b) {
                true => Geometry::Collection(Vec::new()),
                false => apply_to_parts(operation, a, b)?,
            }
        }
        (SetOperation::SymDifference, true, true) => {
            if is_empty(a) {
                b.clone()
            } else {
                let Split { points, lines, areas } = Split::of(&[a])?;
                let of_areas = apply(operation, &Geometry::Multipolygon(areas), b)?;
                let of_lines = apply(operation, &Geometry::Multilinestring(lines), &of_areas)?;
                apply(operation, &Geometry::Multipoint(points), &of_lines)?
            }
        }
        (SetOperation::SymDifference, true, false) => return apply(operation, b, a),
        (SetOperation::SymDifference, false, true) => sym_difference_with_collection(a, b)?,
    };
    if operation == SetOperation::SymDifference && is_empty(&result) {
        return Ok(result);
    }
    Ok(narrow(remove_duplicates(result)))
}

/// `union_`, `difference`, `intersection`, `symdifference`. An empty result is an empty collection.
pub fn set_operation(operation: SetOperation, a: &Geometry, b: &Geometry) -> Found {
    let result = apply(operation, a, b)?;
    if matches!(result, Geometry::Collection(_)) || !is_empty(&result) {
        return Ok(result);
    }
    match operation {
        SetOperation::Union => Err(InvalidGeometry),
        _ => Ok(Geometry::Collection(Vec::new())),
    }
}
