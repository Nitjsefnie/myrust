// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/buffer.cc.

//! The area within a distance of a geometry in the plane.

pub use crate::overlay::buffer::{End, Join, PointShape, Strategies};

use crate::overlay::buffer::buffer as buffer_of;
use crate::set_operation::{InvalidGeometry, SetOperation, Split, set_operation};
use crate::{Geometry, Ring};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferError {
    /// `invalid_buffer_argument_exception`: a strategy for what the geometry does not have, or a negative distance of points or lines
    Argument,
    /// `invalid_buffer_result_exception`: nothing came of it.
    Result,
    /// `invalid_geometry_exception`
    Geometry,
}

/// Which strategies a caller has named
#[derive(Clone, Copy, Debug, Default)]
pub struct Given {
    pub join: bool,
    pub end: bool,
    pub point: bool,
}

/// `gis::buffer`
pub fn buffer(geometry: &Geometry, strategies: &Strategies, given: Given) -> Result<Geometry, BufferError> {
    let is_negative = strategies.distance < 0.0;
    let (mut points, mut lines, mut polygons) = (&[][..], &[][..], &[][..]);
    let fits = match geometry {
        Geometry::Point(p) => {
            points = std::slice::from_ref(p);
            !given.end && !given.join && !is_negative
        }
        Geometry::Multipoint(all) => {
            points = all;
            !given.end && !given.join && !is_negative
        }
        Geometry::Linestring(line) => {
            lines = std::slice::from_ref(line);
            !given.point && !is_negative
        }
        Geometry::Multilinestring(all) => {
            lines = all;
            !given.point && !is_negative
        }
        Geometry::Polygon(rings) => {
            polygons = std::slice::from_ref(rings);
            !given.point && !given.end
        }
        Geometry::Multipolygon(all) => {
            polygons = all;
            !given.point && !given.end
        }
        Geometry::Collection(_) => return buffer_of_collection(geometry, strategies),
    };
    if !fits {
        return Err(BufferError::Argument);
    }
    let mut found = buffer_of(points, lines, polygons, strategies);
    match found.len() {
        0 if is_negative => Ok(Geometry::Collection(Vec::new())),
        0 => Err(BufferError::Result),
        1 => Ok(Geometry::Polygon(found.remove(0))),
        _ => Ok(Geometry::Multipolygon(found)),
    }
}

fn buffer_of_collection(geometry: &Geometry, strategies: &Strategies) -> Result<Geometry, BufferError> {
    if geometry.is_empty() {
        return Ok(Geometry::Collection(Vec::new()));
    }
    let invalid = |_: InvalidGeometry| BufferError::Geometry;
    let Split { points, lines, areas } = Split::of(&[geometry]).map_err(invalid)?;
    if strategies.distance < 0.0 && !(points.is_empty() && lines.is_empty()) {
        return Err(BufferError::Argument);
    }
    let none: &[Ring] = &[];
    let parts = [
        buffer_of(&points, none, &[], strategies),
        buffer_of(&[], &lines, &[], strategies),
        buffer_of(&[], none, &areas, strategies),
    ];
    let mut whole = Geometry::Multipolygon(Vec::new());
    for part in parts.into_iter().filter(|part| !part.is_empty()) {
        whole = set_operation(SetOperation::Union, &whole, &Geometry::Multipolygon(part)).map_err(invalid)?;
    }
    match whole.num_geometries() {
        Some(0) => Ok(Geometry::Collection(Vec::new())),
        _ => Ok(whole),
    }
}
