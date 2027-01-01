// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/spatial.cc, sql/spatial.h, sql/gis/geometries.cc, sql/gis/ring_flip_visitor.cc.

/// Two coordinates, longitude first where they are on the globe.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Point {
        Point { x, y }
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }

    /// `point_xy::distance`
    pub fn distance(self, p: Point) -> f64 {
        ((self.x - p.x).powi(2) + (self.y - p.y).powi(2)).sqrt()
    }
}

/// The points of a line or of a ring, whose last point is its first.
pub type Ring = Vec<Point>;

/// `wkbType`, `Geometry_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeometryType {
    Point = 1,
    Linestring,
    Polygon,
    Multipoint,
    Multilinestring,
    Multipolygon,
    Geometrycollection,
}

impl GeometryType {
    pub fn from_number(n: u32) -> Option<GeometryType> {
        use GeometryType::*;
        let all = [
            Point,
            Linestring,
            Polygon,
            Multipoint,
            Multilinestring,
            Multipolygon,
            Geometrycollection,
        ];
        all.into_iter().find(|&t| t as u32 == n)
    }

    /// `type_to_name`
    pub fn name(self) -> &'static str {
        match self {
            GeometryType::Point => "POINT",
            GeometryType::Linestring => "LINESTRING",
            GeometryType::Polygon => "POLYGON",
            GeometryType::Multipoint => "MULTIPOINT",
            GeometryType::Multilinestring => "MULTILINESTRING",
            GeometryType::Multipolygon => "MULTIPOLYGON",
            GeometryType::Geometrycollection => "GEOMCOLLECTION",
        }
    }

    /// The type of the parts of a collection of one type.
    pub fn part(self) -> Option<GeometryType> {
        match self {
            GeometryType::Multipoint => Some(GeometryType::Point),
            GeometryType::Multilinestring => Some(GeometryType::Linestring),
            GeometryType::Multipolygon => Some(GeometryType::Polygon),
            _ => None,
        }
    }

    /// `is_subtype_of` a geometry collection.
    pub fn is_collection(self) -> bool {
        self as u32 >= GeometryType::Multipoint as u32
    }
}

/// A geometry of any type. The rings of a polygon begin with the outer one.
#[derive(Clone, Debug, PartialEq)]
pub enum Geometry {
    Point(Point),
    Linestring(Ring),
    Polygon(Vec<Ring>),
    Multipoint(Vec<Point>),
    Multilinestring(Vec<Ring>),
    Multipolygon(Vec<Vec<Ring>>),
    Collection(Vec<Geometry>),
}

/// `MBR`: the rectangle around some points.
#[derive(Clone, Copy, Debug)]
pub struct Mbr {
    pub xmin: f64,
    pub ymin: f64,
    pub xmax: f64,
    pub ymax: f64,
}

impl Default for Mbr {
    fn default() -> Mbr {
        Mbr {
            xmin: f64::MAX,
            ymin: f64::MAX,
            xmax: -f64::MAX,
            ymax: -f64::MAX,
        }
    }
}

impl Mbr {
    pub fn add(&mut self, p: Point) {
        self.xmin = self.xmin.min(p.x);
        self.xmax = self.xmax.max(p.x);
        self.ymin = self.ymin.min(p.y);
        self.ymax = self.ymax.max(p.y);
    }

    /// `add_mbr`
    pub fn join(&mut self, other: &Mbr) {
        self.xmin = self.xmin.min(other.xmin);
        self.xmax = self.xmax.max(other.xmax);
        self.ymin = self.ymin.min(other.ymin);
        self.ymax = self.ymax.max(other.ymax);
    }

    /// The rectangle has a point in common with another (`mbr_intersects`).
    pub fn intersects(&self, other: &Mbr) -> bool {
        self.xmin <= other.xmax && other.xmin <= self.xmax && self.ymin <= other.ymax && other.ymin <= self.ymax
    }

    /// `mbr_covered_by`
    pub fn is_covered_by(&self, other: &Mbr) -> bool {
        other.xmin <= self.xmin && self.xmax <= other.xmax && other.ymin <= self.ymin && self.ymax <= other.ymax
    }

    /// Their interiors have a point in common. A side without length is its own interior.
    fn interiors_meet(&self, other: &Mbr) -> bool {
        let meet = |a: (f64, f64), b: (f64, f64)| match (a.0 == a.1, b.0 == b.1) {
            (true, true) => a.0 == b.0,
            (true, false) => b.0 < a.0 && a.0 < b.1,
            (false, true) => a.0 < b.0 && b.0 < a.1,
            (false, false) => a.0 < b.1 && b.0 < a.1,
        };
        meet((self.xmin, self.xmax), (other.xmin, other.xmax)) && meet((self.ymin, self.ymax), (other.ymin, other.ymax))
    }

    /// `mbr_within`
    pub fn is_within(&self, other: &Mbr) -> bool {
        self.is_covered_by(other) && self.interiors_meet(other)
    }

    /// `mbr_touches`
    pub fn touches(&self, other: &Mbr) -> bool {
        self.intersects(other) && !self.interiors_meet(other)
    }

    /// `mbr_overlaps`: of rectangles or lines of the same kind, whose common part is one, too, and neither of them.
    pub fn overlaps(&self, other: &Mbr) -> bool {
        let sides = |m: &Mbr| (m.xmin < m.xmax, m.ymin < m.ymax);
        let same = sides(self) == sides(other) && sides(self) != (false, false);
        same && self.interiors_meet(other) && !self.is_covered_by(other) && !other.is_covered_by(self)
    }

    /// The rectangle as the simplest geometry: a point, a line or a polygon. `None`: nothing was added.
    pub fn to_geometry(&self) -> Option<Geometry> {
        if self.xmin > self.xmax || self.ymin > self.ymax {
            return None;
        }
        let corner = Point::new;
        let (low, high) = (corner(self.xmin, self.ymin), corner(self.xmax, self.ymax));
        Some(match (self.xmin < self.xmax, self.ymin < self.ymax) {
            (false, false) => Geometry::Point(low),
            (true, true) => {
                let (right, left) = (corner(self.xmax, self.ymin), corner(self.xmin, self.ymax));
                Geometry::Polygon(vec![vec![low, right, high, left, low]])
            }
            _ => Geometry::Linestring(vec![low, high]),
        })
    }
}

fn is_ring_closed(line: &[Point]) -> bool {
    line.first() == line.last()
}

/// Twice the area that a ring encloses, positive where it runs against the clock.
fn signed_area(ring: &[Point]) -> f64 {
    let Some(&origin) = ring.first() else {
        return 0.0;
    };
    let cross = |w: &[Point]| (w[0].x - origin.x) * (w[1].y - origin.y) - (w[1].x - origin.x) * (w[0].y - origin.y);
    ring.windows(2).map(cross).sum()
}

impl Geometry {
    pub fn geometry_type(&self) -> GeometryType {
        match self {
            Geometry::Point(_) => GeometryType::Point,
            Geometry::Linestring(_) => GeometryType::Linestring,
            Geometry::Polygon(_) => GeometryType::Polygon,
            Geometry::Multipoint(_) => GeometryType::Multipoint,
            Geometry::Multilinestring(_) => GeometryType::Multilinestring,
            Geometry::Multipolygon(_) => GeometryType::Multipolygon,
            Geometry::Collection(_) => GeometryType::Geometrycollection,
        }
    }

    /// Calls `f` for each point in the order of the value until it returns an error.
    pub fn try_points<E>(&self, f: &mut dyn FnMut(Point) -> Result<(), E>) -> Result<(), E> {
        match self {
            Geometry::Point(p) => f(*p),
            Geometry::Linestring(points) | Geometry::Multipoint(points) => points.iter().try_for_each(|&p| f(p)),
            Geometry::Polygon(lines) | Geometry::Multilinestring(lines) => {
                lines.iter().flatten().try_for_each(|&p| f(p))
            }
            Geometry::Multipolygon(polygons) => polygons.iter().flatten().flatten().try_for_each(|&p| f(p)),
            Geometry::Collection(parts) => parts.iter().try_for_each(|g| g.try_points(f)),
        }
    }

    pub fn change_points(&mut self, f: &mut dyn FnMut(&mut Point)) {
        match self {
            Geometry::Point(p) => f(p),
            Geometry::Linestring(points) | Geometry::Multipoint(points) => points.iter_mut().for_each(f),
            Geometry::Polygon(lines) | Geometry::Multilinestring(lines) => lines.iter_mut().flatten().for_each(f),
            Geometry::Multipolygon(polygons) => polygons.iter_mut().flatten().flatten().for_each(f),
            Geometry::Collection(parts) => parts.iter_mut().for_each(|g| g.change_points(f)),
        }
    }

    /// `reverse_coordinates`: x and y change places.
    pub fn swap_axes(&mut self) {
        self.change_points(&mut |p| std::mem::swap(&mut p.x, &mut p.y));
    }

    pub fn is_finite(&self) -> bool {
        self.try_points(&mut |p| if p.is_finite() { Ok(()) } else { Err(()) })
            .is_ok()
    }

    /// `is_empty_geocollection`: a collection with nothing but empty collections in it.
    pub fn is_empty(&self) -> bool {
        matches!(self, Geometry::Collection(parts) if parts.iter().all(Geometry::is_empty))
    }

    pub fn mbr(&self) -> Mbr {
        let mut mbr = Mbr::default();
        let _ = self.try_points::<()>(&mut |p| {
            mbr.add(p);
            Ok(())
        });
        mbr
    }

    /// `envelope`. `None`: the value is no good.
    pub fn envelope(&self) -> Option<Geometry> {
        if self.is_empty() {
            return Some(Geometry::Collection(Vec::new()));
        }
        self.mbr().to_geometry().filter(|_| self.is_finite())
    }

    /// `dimension`; an empty collection has none.
    pub fn dimension(&self) -> Option<u32> {
        match self {
            Geometry::Point(_) | Geometry::Multipoint(_) => Some(0),
            Geometry::Linestring(_) | Geometry::Multilinestring(_) => Some(1),
            Geometry::Polygon(_) | Geometry::Multipolygon(_) => Some(2),
            Geometry::Collection(parts) => {
                let dimensions: Option<Vec<u32>> = parts.iter().map(Geometry::dimension).collect();
                dimensions?.into_iter().max()
            }
        }
    }

    /// `num_geometries`
    pub fn num_geometries(&self) -> Option<usize> {
        match self {
            Geometry::Multipoint(points) => Some(points.len()),
            Geometry::Multilinestring(lines) => Some(lines.len()),
            Geometry::Multipolygon(polygons) => Some(polygons.len()),
            Geometry::Collection(parts) => Some(parts.len()),
            _ => None,
        }
    }

    /// `geometry_n`, counted from 1.
    pub fn geometry_n(&self, n: i64) -> Option<Geometry> {
        let i = usize::try_from(n).ok()?.checked_sub(1)?;
        match self {
            Geometry::Multipoint(points) => points.get(i).map(|&p| Geometry::Point(p)),
            Geometry::Multilinestring(lines) => lines.get(i).cloned().map(Geometry::Linestring),
            Geometry::Multipolygon(polygons) => polygons.get(i).cloned().map(Geometry::Polygon),
            Geometry::Collection(parts) => parts.get(i).cloned(),
            _ => None,
        }
    }

    /// `exterior_ring` (0) and `interior_ring_n` of a polygon.
    pub fn ring(&self, n: i64) -> Option<Geometry> {
        match self {
            Geometry::Polygon(rings) => rings.get(usize::try_from(n).ok()?).cloned().map(Geometry::Linestring),
            _ => None,
        }
    }

    /// The points of a line.
    pub fn line(&self) -> Option<&[Point]> {
        match self {
            Geometry::Linestring(points) => Some(points),
            _ => None,
        }
    }

    /// `is_closed`
    pub fn is_closed(&self) -> Option<bool> {
        match self {
            Geometry::Linestring(points) => Some(is_ring_closed(points)),
            Geometry::Multilinestring(lines) => Some(lines.iter().all(|line| is_ring_closed(line))),
            _ => None,
        }
    }

    /// `Ring_flip_visitor`: outer rings run against the clock and inner ones with it, and every ring is closed.
    /// shortcut: on the globe the direction is that in the plane, wrong for a ring around a pole or the 180th meridian; mend it with `area`.
    pub fn correct(&mut self) {
        let polygons: &mut dyn Iterator<Item = &mut Vec<Ring>> = match self {
            Geometry::Polygon(rings) => &mut std::iter::once(rings),
            Geometry::Multipolygon(polygons) => &mut polygons.iter_mut(),
            Geometry::Collection(parts) => return parts.iter_mut().for_each(Geometry::correct),
            _ => return,
        };
        for rings in polygons {
            for (i, ring) in rings.iter_mut().enumerate() {
                if !is_ring_closed(ring) {
                    ring.push(ring[0]);
                }
                let area = signed_area(ring);
                if if i == 0 { area < 0.0 } else { area > 0.0 } {
                    ring.reverse();
                }
            }
        }
    }
}
