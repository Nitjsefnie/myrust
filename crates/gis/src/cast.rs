// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc (Item_typecast_point::cast and the others).

//! A geometry as one of another type.

use crate::{Geometry, GeometryType, Ring};

/// Why a geometry cannot be cast; `from` is what the message names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastError {
    /// `ER_INVALID_CAST_TO_GEOMETRY`
    Invalid(GeometryType),
    /// `ER_INVALID_CAST_POLYGON_RING_DIRECTION`
    Direction(GeometryType),
}

/// A closed line as the ring with this number of a polygon. It has to run as such a ring does.
fn ring_of(line: Ring, number: usize, from: GeometryType) -> Result<Ring, CastError> {
    if line.first() != line.last() || line.len() < 4 {
        return Err(CastError::Invalid(from));
    }
    let mut rings = vec![line.clone(); number + 1];
    let mut polygon = Geometry::Polygon(std::mem::take(&mut rings));
    polygon.correct();
    match polygon {
        Geometry::Polygon(rings) if rings[number] == line => Ok(line),
        _ => Err(CastError::Direction(from)),
    }
}

impl Geometry {
    /// `narrowest_multigeometry`: points, lines or polygons alone are no collection of any geometries.
    pub fn narrowest(parts: Vec<Geometry>) -> Geometry {
        let kind = parts.first().map(Geometry::geometry_type);
        let to = match kind {
            Some(GeometryType::Point) => GeometryType::Multipoint,
            Some(GeometryType::Linestring) => GeometryType::Multilinestring,
            Some(GeometryType::Polygon) => GeometryType::Multipolygon,
            _ => GeometryType::Geometrycollection,
        };
        let all_same = parts.iter().all(|part| Some(part.geometry_type()) == kind);
        let to = if all_same { to } else { GeometryType::Geometrycollection };
        Geometry::Collection(parts).cast(to).expect("its parts are of the type")
    }

    /// The parts of a collection of any type; `self` if it is none.
    pub fn into_parts(self) -> Vec<Geometry> {
        match self {
            Geometry::Multipoint(points) => points.into_iter().map(Geometry::Point).collect(),
            Geometry::Multilinestring(lines) => lines.into_iter().map(Geometry::Linestring).collect(),
            Geometry::Multipolygon(polygons) => polygons.into_iter().map(Geometry::Polygon).collect(),
            Geometry::Collection(parts) => parts,
            single => vec![single],
        }
    }

    pub fn cast(self, to: GeometryType) -> Result<Geometry, CastError> {
        use Geometry::*;
        let from = self.geometry_type();
        let invalid = CastError::Invalid(from);
        if from == to {
            return Ok(self);
        }
        Ok(match (to, self) {
            (GeometryType::Geometrycollection, g) => Collection(g.into_parts()),
            (GeometryType::Linestring, Polygon(mut rings)) if rings.len() == 1 => Linestring(rings.remove(0)),
            (GeometryType::Linestring, Multipoint(points)) if points.len() >= 2 => Linestring(points),
            (GeometryType::Polygon, Linestring(line)) => Polygon(vec![ring_of(line, 0, from)?]),
            (GeometryType::Polygon, Multilinestring(lines)) => {
                let rings = lines.into_iter().enumerate();
                let rings = rings.map(|(i, line)| ring_of(line, i, GeometryType::Linestring));
                Polygon(rings.collect::<Result<_, _>>()?)
            }
            (GeometryType::Multipoint, Point(p)) => Multipoint(vec![p]),
            (GeometryType::Multipoint, Linestring(points)) => Multipoint(points),
            (GeometryType::Multilinestring, Linestring(line)) => Multilinestring(vec![line]),
            (GeometryType::Multilinestring, Polygon(rings)) => Multilinestring(rings),
            (GeometryType::Multilinestring, Multipolygon(polygons)) => {
                let rings = polygons.into_iter().map(|mut rings| match rings.len() {
                    1 => Ok(rings.remove(0)),
                    _ => Err(invalid),
                });
                Multilinestring(rings.collect::<Result<_, _>>()?)
            }
            (GeometryType::Multipolygon, Polygon(rings)) => Multipolygon(vec![rings]),
            (GeometryType::Multipolygon, Multilinestring(lines)) => {
                let rings = lines.into_iter().map(|line| Ok(vec![ring_of(line, 0, from)?]));
                Multipolygon(rings.collect::<Result<_, _>>()?)
            }
            // The only part of a collection
            (GeometryType::Point | GeometryType::Linestring | GeometryType::Polygon, g) if from.is_collection() => {
                let mut parts = g.into_parts();
                match parts.pop() {
                    Some(part) if parts.is_empty() && part.geometry_type() == to => part,
                    _ => return Err(invalid),
                }
            }
            (_, Collection(parts)) if !parts.is_empty() => {
                if parts.iter().any(|p| Some(p.geometry_type()) != to.part()) {
                    return Err(invalid);
                }
                let (mut points, mut lines, mut polygons) = (Vec::new(), Vec::new(), Vec::new());
                for part in parts {
                    match part {
                        Point(p) => points.push(p),
                        Linestring(line) => lines.push(line),
                        Polygon(rings) => polygons.push(rings),
                        _ => {}
                    }
                }
                match to {
                    GeometryType::Multipoint => Multipoint(points),
                    GeometryType::Multilinestring => Multilinestring(lines),
                    _ => Multipolygon(polygons),
                }
            }
            _ => return Err(invalid),
        })
    }
}
