// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/buffer.cc, sql/gis/buffer_strategies.h, sql/gis/longitude_range_normalizer.h, and what the first calls of
// Boost.Geometry 1.87 for a point on the globe: strategies/geographic/buffer_point_circle.hpp, formulas/thomas_direct.hpp.

//! The area within a distance of a geometry: in the plane, and on the globe of a point.

use crate::overlay::buffer::buffer as buffer_in_plane;
use crate::set_operation::{InvalidGeometry, SetOperation, Split, apply, is_empty};
use crate::{Geometry, Point, Ring, SpatialReferenceSystem};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferError {
    /// `invalid_buffer_argument_exception`: a strategy for what the geometry does not have, or a negative distance of points or lines
    Argument,
    /// `invalid_buffer_result_exception`: nothing came of it.
    Result,
    /// `invalid_geometry_exception`
    Geometry,
    /// `not_implemented_exception`: on the globe only a point has one.
    NotImplemented,
}

/// `BufferStrategies`: the distance, and how corners, ends of lines and points are rounded. `None`: as usual.
#[derive(Clone, Copy, Debug, Default)]
pub struct Strategies {
    pub distance: f64,
    pub join: Option<Join>,
    pub end: Option<End>,
    pub point: Option<PointShape>,
}

#[derive(Clone, Copy, Debug)]
pub enum Join {
    /// With so many points to a circle
    Round(usize),
    /// How many times the distance a corner may be away
    Miter(f64),
}

#[derive(Clone, Copy, Debug)]
pub enum End {
    Round(usize),
    Flat,
}

#[derive(Clone, Copy, Debug)]
pub enum PointShape {
    Circle(usize),
    Square,
}

/// `gis::buffer`. The rings run as `Geometry::correct` leaves them.
pub fn buffer(
    geometry: &Geometry,
    srs: Option<&SpatialReferenceSystem>,
    strategies: &Strategies,
) -> Result<Geometry, BufferError> {
    let is_negative = strategies.distance < 0.0;
    let has_point = strategies.point.is_some();
    let (has_join, has_end) = (strategies.join.is_some(), strategies.end.is_some());
    if let Some(srs) = srs.filter(|srs| srs.is_geographic) {
        return match geometry {
            Geometry::Point(_) if has_join || has_end || has_point || is_negative => Err(BufferError::Argument),
            Geometry::Point(p) => Ok(Geometry::Polygon(vec![circle_on_globe(*p, strategies.distance, srs)])),
            _ => Err(BufferError::NotImplemented),
        };
    }
    let (none, mut lines, mut polygons) = (&[][..], &[][..], &[][..]);
    let mut points = none;
    let fits = match geometry {
        Geometry::Point(_) | Geometry::Multipoint(_) => {
            points = match geometry {
                Geometry::Multipoint(all) => all,
                Geometry::Point(p) => std::slice::from_ref(p),
                _ => none,
            };
            !has_end && !has_join && !is_negative
        }
        Geometry::Linestring(_) | Geometry::Multilinestring(_) => {
            lines = match geometry {
                Geometry::Multilinestring(all) => all,
                Geometry::Linestring(line) => std::slice::from_ref(line),
                _ => &[],
            };
            !has_point && !is_negative
        }
        Geometry::Polygon(rings) => {
            polygons = std::slice::from_ref(rings);
            !has_point && !has_end
        }
        Geometry::Multipolygon(all) => {
            polygons = all;
            !has_point && !has_end
        }
        Geometry::Collection(_) => return buffer_of_collection(geometry, strategies),
    };
    if !fits {
        return Err(BufferError::Argument);
    }
    let mut found = buffer_in_plane(points, lines, polygons, strategies);
    match found.len() {
        0 if is_negative => Ok(Geometry::Collection(Vec::new())),
        0 => Err(BufferError::Result),
        1 => Ok(Geometry::Polygon(found.remove(0))),
        _ => Ok(Geometry::Multipolygon(found)),
    }
}

/// The buffers of its points, lines and areas, as one
fn buffer_of_collection(geometry: &Geometry, strategies: &Strategies) -> Result<Geometry, BufferError> {
    if is_empty(geometry) {
        return Ok(Geometry::Collection(Vec::new()));
    }
    let invalid = |_: InvalidGeometry| BufferError::Geometry;
    let Split { points, lines, areas } = Split::of(&[geometry]).map_err(invalid)?;
    if strategies.distance < 0.0 && !(points.is_empty() && lines.is_empty()) {
        return Err(BufferError::Argument);
    }
    let of_points = Geometry::Multipolygon(buffer_in_plane(&points, &[], &[], strategies));
    let of_lines = Geometry::Multipolygon(buffer_in_plane(&[], &lines, &[], strategies));
    let of_areas = Geometry::Multipolygon(buffer_in_plane(&[], &[], &areas, strategies));
    let union = |a, b| apply(SetOperation::Union, a, b).map_err(invalid);
    let whole = union(&union(&of_points, &of_lines)?, &of_areas)?;
    match is_empty(&whole) {
        true => Ok(Geometry::Collection(Vec::new())),
        false => Ok(whole),
    }
}

/// `geographic_point_circle`, `Longitude_range_normalizer`: a ring of 32 points round a point with coordinates in radians
fn circle_on_globe(centre: Point, distance: f64, srs: &SpatialReferenceSystem) -> Ring {
    const COUNT: usize = 32;
    let mut angle = -PI;
    let mut ring = Ring::with_capacity(COUNT + 1);
    for _ in 0..COUNT {
        // Straight north it is turned a little.
        let azimuth = angle + if angle == 0.0 { 1.0e-10 } else { 0.0 };
        let mut p = destination(centre, distance, azimuth, srs);
        let mut longitude = p.x - srs.prime_meridian * srs.angular_unit;
        if !srs.positive_east() {
            longitude = -longitude;
        }
        if longitude <= -PI {
            p.x = longitude + TAU;
        } else if longitude > PI {
            p.x = longitude - TAU;
        }
        ring.push(p);
        angle += TAU / COUNT as f64;
    }
    ring.push(ring[0]);
    // It was made with the clock.
    ring.reverse();
    ring
}

/// `thomas_direct` of the first order: where one comes to from a point in a direction, which is counted from north
fn destination(from: Point, distance: f64, azimuth: f64, srs: &SpatialReferenceSystem) -> Point {
    let equals = crate::overlay::equals;
    let (major, minor) = (srs.semi_major_axis, srs.semi_minor_axis());
    let flattening = (major - minor) / major;
    let one_minus_f = 1.0 - flattening;
    // `vflip_if_south`
    let to_south = azimuth.abs() > FRAC_PI_2;
    let (latitude, direction) = match to_south {
        true => (-from.y, if azimuth > 0.0 { PI - azimuth } else { -PI - azimuth }),
        false => (from.y, azimuth),
    };
    let theta1 = if equals(latitude.abs(), FRAC_PI_2) {
        latitude
    } else {
        (one_minus_f * latitude.tan()).atan()
    };
    let (sin_theta1, cos_theta1) = (theta1.sin(), theta1.cos());
    let (sin_a12, cos_a12) = (direction.sin(), direction.cos());
    let m = cos_theta1 * sin_a12;
    let sin_theta0 = m.acos().sin();
    let n = cos_theta1 * cos_a12;
    let (c1, c2) = (flattening * m, flattening * (1.0 - m * m) / 4.0);
    let d = 1.0 - 2.0 * c2 - c1 * m;
    let p = c2 / d;
    let cos_sigma1 = match equals(sin_theta0, 0.0) {
        true => 1.0,
        false => (sin_theta1 / sin_theta0).clamp(-1.0, 1.0),
    };
    let sigma1 = cos_sigma1.acos();
    let d = distance / (major * d);
    let u = 2.0 * (sigma1 - d);
    let w = 1.0 - 2.0 * p * u.cos();
    let v = u.cos() * d.cos() - u.sin() * d.sin();
    let y = 2.0 * p * v * w * d.sin();
    let d_sigma = d - y;
    let (sin_d_sigma, cos_d_sigma) = (d_sigma.sin(), d_sigma.cos());
    let mut reverse = m.atan2(n * cos_d_sigma - sin_theta1 * sin_d_sigma);
    if to_south {
        // `vflip_rev_azi`
        reverse = match () {
            () if reverse == 0.0 => PI.copysign(azimuth),
            () if reverse > 0.0 => PI - reverse,
            () => -PI - reverse,
        };
    }
    let d_eta = (sin_d_sigma * sin_a12).atan2(cos_theta1 * cos_d_sigma - sin_theta1 * sin_d_sigma * cos_a12);
    let mut longitude = from.x + (d_eta - c1 * d_sigma);
    let tangent = if equals(m, 0.0) {
        let sigma2 = 2.0 * sigma1 - d_sigma - sigma1;
        sigma2.cos() / sigma2.sin().abs()
    } else {
        (sin_theta1 * cos_d_sigma + n * sin_d_sigma) * reverse.sin() / m
    };
    let latitude = (tangent / one_minus_f).atan();
    if longitude > PI {
        longitude -= TAU;
    } else if longitude <= -PI {
        longitude += TAU;
    }
    Point::new(longitude, if to_south { -latitude } else { latitude })
}
