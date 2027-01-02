// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/within.cc, equals.cc, touches.cc, crosses.cc, overlaps.cc: where one of the two is a collection.

//! How a collection lies to another geometry: part by part, once its parts do not overlap any more.

use crate::measure::intersects;
use crate::relate::{Relation, common_interior, covered_by, relation_of_single};
use crate::set_operation::{InvalidGeometry, SetOperation, Split, apply, is_empty};
use crate::{Geometry, Point};

/// The points, lines and areas of a geometry, by dimension (`split_gc`, `gc_union`)
type ByDimension = [Geometry; 3];

fn by_dimension(geometry: &Geometry) -> Result<ByDimension, InvalidGeometry> {
    let split = match geometry {
        Geometry::Collection(_) => Split::of(&[geometry])?,
        single => {
            let mut parts = Split::without_union(&[]).into_geometries();
            if let Some(part) = single
                .dimension()
                .and_then(|dimension| parts.get_mut(dimension as usize))
            {
                *part = single.clone();
            }
            return Ok(parts);
        }
    };
    Ok(split.into_geometries())
}

fn dimension(parts: &ByDimension) -> Option<usize> {
    parts.iter().rposition(|part| !is_empty(part))
}

fn single_points(points: &Geometry) -> &[Point] {
    match points {
        Geometry::Point(p) => std::slice::from_ref(p),
        Geometry::Multipoint(points) => points,
        _ => &[],
    }
}

/// What is left of a geometry without those parts of the other that can take something of it
fn beyond(from: &Geometry, parts: &[Geometry]) -> Result<Geometry, InvalidGeometry> {
    let mut left = from.clone();
    for part in parts {
        left = apply(SetOperation::Difference, &left, part)?;
    }
    Ok(left)
}

fn equals(a: &ByDimension, b: &ByDimension) -> bool {
    a.iter().zip(b).all(|(a, b)| match (is_empty(a), is_empty(b)) {
        (true, true) => true,
        (false, false) => relation_of_single(Relation::Equals, a, b) == Some(true),
        _ => false,
    })
}

/// `Within::eval`. Of a point only one part of the collection has to hold it: a border between two areas holds none.
fn within(a: &Geometry, b: &Geometry) -> Result<bool, InvalidGeometry> {
    let point_is_within = |p: Point| -> Result<bool, InvalidGeometry> {
        let Geometry::Collection(parts) = b else {
            return Ok(false);
        };
        for part in parts {
            if relation(Relation::Within, &Geometry::Point(p), part)? == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    match (a, b) {
        (Geometry::Point(_) | Geometry::Multipoint(_), _) => {
            let mut is_within = false;
            for &p in single_points(a) {
                is_within = is_within || point_is_within(p)?;
                if !intersects(&Geometry::Point(p), b) {
                    return Ok(false);
                }
            }
            Ok(is_within)
        }
        (Geometry::Collection(_), Geometry::Collection(_)) => {
            let ([points, lines, areas], others) = (by_dimension(a)?, by_dimension(b)?);
            for (from, parts) in [(&points, &others[..]), (&lines, &others[1..]), (&areas, &others[2..])] {
                if !is_empty(&beyond(from, parts)?) {
                    return Ok(false);
                }
            }
            let meets =
                |part: &Geometry, with: &[Geometry]| with.iter().any(|other| common_interior(part, other).is_some());
            Ok(!is_empty(&points) && within(&points, b)? || meets(&lines, &others[1..]) || meets(&areas, &others[2..]))
        }
        (Geometry::Collection(_), _) => {
            let parts = by_dimension(a)?;
            if let Geometry::Point(_) = b {
                return Ok(equals(&parts, &by_dimension(b)?));
            }
            let mut parts = parts.iter().filter(|part| !is_empty(part));
            let is_within = |part: &Geometry| relation_of_single(Relation::Within, part, b) == Some(true);
            let has_one = parts.clone().any(is_within);
            Ok(has_one && parts.all(|part| covered_by(part, b)))
        }
        _ => {
            let others = by_dimension(b)?;
            if a.dimension() == Some(2) {
                return Ok(!is_empty(&others[2]) && relation_of_single(Relation::Within, a, &others[2]) == Some(true));
            }
            let meets = others[1..].iter().any(|other| common_interior(a, other).is_some());
            Ok(meets && is_empty(&beyond(a, &others[1..])?))
        }
    }
}

/// `geometry_collection_apply_touches`
fn touches(a: &Geometry, b: &Geometry) -> Result<Option<bool>, InvalidGeometry> {
    let (a_parts, b_parts) = (by_dimension(a)?, by_dimension(b)?);
    let are_collections = [a, b].map(|g| matches!(g, Geometry::Collection(_))) == [true; 2];
    let pairs = || {
        a_parts
            .iter()
            .enumerate()
            .flat_map(|(i, a)| b_parts.iter().enumerate().map(move |(j, b)| (i + j, a, b)))
    };
    let there = || pairs().filter(|(_, a, b)| !is_empty(a) && !is_empty(b));
    // Points to points is asked first where only one is a collection.
    let of_points = there().any(|(dimensions, ..)| dimensions == 0);
    if of_points && (!are_collections || (dimension(&a_parts), dimension(&b_parts)) == (Some(0), Some(0))) {
        return Ok(None);
    }
    let touch =
        there().any(|(dimensions, a, b)| dimensions > 0 && relation_of_single(Relation::Touches, a, b) == Some(true));
    Ok(Some(touch && there().all(|(_, a, b)| common_interior(a, b).is_none())))
}

/// `geometry_collection_apply_crosses`
fn crosses(a: &Geometry, b: &Geometry) -> Result<Option<bool>, InvalidGeometry> {
    if a.dimension() == Some(2) || b.dimension() == Some(0) {
        return Ok(None);
    }
    let united = |g: &Geometry| by_dimension(&Geometry::Collection(vec![g.clone()]));
    let (a, b) = (united(a)?, united(b)?);
    let [points, lines, _] = &a;
    let with_points = || {
        let of_points = b.iter().any(|other| common_interior(points, other).is_some());
        of_points || common_interior(lines, &b[0]).is_some()
    };
    let of_lines = common_interior(lines, &b[1]);
    let share_interior = if (dimension(&a), dimension(&b)) == (Some(1), Some(1)) {
        // A stretch that both have is no crossing, whatever else they share.
        of_lines == Some(0) || of_lines.is_none() && with_points()
    } else {
        of_lines.is_some() || with_points() || common_interior(lines, &b[2]).is_some()
    };
    let goes_beyond = share_interior && (!is_empty(&beyond(points, &b)?) || !is_empty(&beyond(lines, &b[1..])?));
    Ok(Some(goes_beyond))
}

/// Of two geometries that are not empty. `None`: the relation has no meaning for these dimensions, which is NULL.
pub fn relation(which: Relation, a: &Geometry, b: &Geometry) -> Result<Option<bool>, InvalidGeometry> {
    if ![a, b].iter().any(|g| matches!(g, Geometry::Collection(_))) {
        return Ok(relation_of_single(which, a, b));
    }
    // `geometry_collection_apply_…` of these turns the two round.
    let is_turned = matches!(which, Relation::Equals | Relation::Touches | Relation::Overlaps)
        && matches!(a, Geometry::Collection(_))
        && !matches!(b, Geometry::Collection(_));
    let (a, b) = if is_turned { (b, a) } else { (a, b) };
    match which {
        Relation::Within => within(a, b).map(Some),
        Relation::Equals => Ok(Some(equals(&by_dimension(a)?, &by_dimension(b)?))),
        Relation::Touches => touches(a, b),
        Relation::Crosses => crosses(a, b),
        Relation::Overlaps => {
            let (a, b) = (by_dimension(a)?, by_dimension(b)?);
            if dimension(&a) != dimension(&b) {
                return Ok(None);
            }
            let overlap = |(a, b): (&Geometry, &Geometry)| {
                !is_empty(a) && !is_empty(b) && relation_of_single(Relation::Overlaps, a, b) == Some(true)
            };
            Ok(Some(a.iter().zip(&b).any(overlap)))
        }
    }
}
