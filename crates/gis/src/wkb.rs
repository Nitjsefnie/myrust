// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/wkb.cc, sql/gis/wkb_visitor.cc, sql/spatial.cc (create_from_wkb, construct).

//! Geometries as bytes: the format of the standard, and that of a value, with the reference system before it.

use crate::{Geometry, GeometryType, Point, Ring, Srid};

/// How strictly bytes are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// `Geometry::construct`: a value, in our own byte order.
    Stored,
    /// `Geometry::create_from_wkb`: what a user gives, in either byte order. A ring has to be closed.
    Given,
    /// `gis::parse_geometry`: a value that is computed with; its coordinates are finite.
    Checked,
}

struct Reader<'a> {
    data: &'a [u8],
    reading: Reading,
    /// How many geometries may stand in one another; `check_stack_overrun` in MySQL.
    most: usize,
    too_deep: bool,
}

const MOST_NESTED: usize = 1001;

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], reading: Reading, most: usize) -> Reader<'a> {
        Reader {
            data,
            reading,
            most,
            too_deep: false,
        }
    }

    fn bytes<const N: usize>(&mut self, little: bool) -> Option<[u8; N]> {
        let (&first, rest) = self.data.split_first_chunk::<N>()?;
        self.data = rest;
        let mut bytes = first;
        if !little {
            bytes.reverse();
        }
        Some(bytes)
    }

    fn number(&mut self, little: bool) -> Option<u32> {
        self.bytes(little).map(u32::from_le_bytes)
    }

    fn point(&mut self, little: bool) -> Option<Point> {
        let p = Point::new(
            f64::from_le_bytes(self.bytes(little)?),
            f64::from_le_bytes(self.bytes(little)?),
        );
        (self.reading != Reading::Checked || p.is_finite()).then_some(p)
    }

    fn points(&mut self, little: bool, is_ring: bool) -> Option<Ring> {
        let n = self.number(little)?;
        let least = match self.reading {
            Reading::Stored => 1,
            _ if is_ring => 4,
            _ => 2,
        };
        if n < least || n as usize > self.data.len() / 16 {
            return None;
        }
        let points: Ring = (0..n).map(|_| self.point(little)).collect::<Option<_>>()?;
        let is_open = || {
            let bits = |p: Option<&Point>| p.map(|p| (p.x.to_bits(), p.y.to_bits()));
            bits(points.first()) != bits(points.last())
        };
        if is_ring && self.reading == Reading::Given && is_open() {
            return None;
        }
        Some(points)
    }

    fn rings(&mut self, little: bool) -> Option<Vec<Ring>> {
        let n = self.number(little)?;
        if n == 0 {
            return None;
        }
        (0..n).map(|_| self.points(little, true)).collect()
    }

    fn header(&mut self, part_of: Option<GeometryType>) -> Option<(bool, GeometryType)> {
        let little = match self.bytes::<1>(true)? {
            [1] => true,
            [0] if self.reading != Reading::Stored => false,
            _ => return None,
        };
        // The type of a part is always read in our byte order.
        let as_is = part_of.is_some() && self.reading == Reading::Given;
        let found = GeometryType::from_number(self.number(little || as_is)?)?;
        part_of.is_none_or(|t| t == found).then_some((little, found))
    }

    fn parts<T>(
        &mut self,
        little: bool,
        part: GeometryType,
        read: impl Fn(&mut Self, bool) -> Option<T>,
    ) -> Option<Vec<T>> {
        let n = self.number(little)?;
        if n == 0 && self.reading != Reading::Given {
            return None;
        }
        (0..n)
            .map(|_| {
                let (little, _) = self.header(Some(part))?;
                read(self, little)
            })
            .collect()
    }

    fn geometry(&mut self, depth: usize) -> Option<Geometry> {
        if depth > self.most {
            self.too_deep = true;
            return None;
        }
        let (little, found) = self.header(None)?;
        Some(match found {
            GeometryType::Point => Geometry::Point(self.point(little)?),
            GeometryType::Linestring => Geometry::Linestring(self.points(little, false)?),
            GeometryType::Polygon => Geometry::Polygon(self.rings(little)?),
            GeometryType::Multipoint => Geometry::Multipoint(self.parts(little, GeometryType::Point, Self::point)?),
            GeometryType::Multilinestring => {
                let line = |r: &mut Self, little| r.points(little, false);
                Geometry::Multilinestring(self.parts(little, GeometryType::Linestring, line)?)
            }
            GeometryType::Multipolygon => {
                Geometry::Multipolygon(self.parts(little, GeometryType::Polygon, Self::rings)?)
            }
            GeometryType::Geometrycollection => {
                let n = self.number(little)?;
                Geometry::Collection((0..n).map(|_| self.geometry(depth + 1)).collect::<Option<_>>()?)
            }
        })
    }
}

/// `None`: the bytes are no geometry, or more than one.
pub fn from_wkb(data: &[u8], reading: Reading) -> Option<Geometry> {
    let mut reader = Reader::new(data, reading, MOST_NESTED);
    let geometry = reader.geometry(1)?;
    reader.data.is_empty().then_some(geometry)
}

/// A value of a column: the number of its reference system, then the geometry.
pub fn from_value(value: &[u8], reading: Reading) -> Option<(Srid, Geometry)> {
    let (srid, data) = value.split_first_chunk::<4>()?;
    Some((Srid::from_le_bytes(*srid), from_wkb(data, reading)?))
}

/// Why a value cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreadable {
    Invalid,
    /// More geometries stand in one another than the caller can take.
    TooDeep,
}

/// A value of which at most `most` geometries stand in one another; what follows it is not looked at.
pub fn from_value_within(value: &[u8], most: usize) -> Result<(Srid, Geometry), Unreadable> {
    let (srid, data) = value.split_first_chunk::<4>().ok_or(Unreadable::Invalid)?;
    let mut reader = Reader::new(data, Reading::Stored, most);
    match reader.geometry(1) {
        Some(geometry) => Ok((Srid::from_le_bytes(*srid), geometry)),
        None if reader.too_deep => Err(Unreadable::TooDeep),
        None => Err(Unreadable::Invalid),
    }
}

/// Cuts off the first `n` bytes.
fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (bytes, rest) = data.split_at_checked(n)?;
    *data = rest;
    Some(bytes)
}

fn take_count(data: &mut &[u8]) -> Option<usize> {
    let bytes = take(data, 4)?.try_into().expect("four bytes");
    Some(u32::from_le_bytes(bytes) as usize)
}

fn skip_points(data: &mut &[u8], least: usize) -> Option<()> {
    let n = take_count(data)?;
    take(data, n.checked_mul(16).filter(|_| n >= least)?)?;
    Some(())
}

/// `wkb_scanner`. `None`: what stands there is no geometry in our byte order.
fn skip_geometry(data: &mut &[u8], depth: u32) -> Option<GeometryType> {
    // `check_stack_overrun`
    if depth > 1000 || take(data, 1)? != [1] {
        return None;
    }
    let found = GeometryType::from_number(take_count(data)? as u32)?;
    match found {
        GeometryType::Point => drop(take(data, 16)?),
        GeometryType::Linestring => skip_points(data, 2)?,
        GeometryType::Polygon => {
            let n = take_count(data).filter(|&n| n > 0)?;
            (0..n).try_for_each(|_| skip_points(data, 4))?;
        }
        GeometryType::Geometrycollection => {
            let n = take_count(data)?;
            (0..n).try_for_each(|_| skip_geometry(data, depth + 1).map(drop))?;
        }
        _ => {
            let n = take_count(data).filter(|&n| n > 0)?;
            (0..n).try_for_each(|_| (skip_geometry(data, depth + 1) == found.part()).then_some(()))?;
        }
    }
    Some(found)
}

/// `Geometry::is_well_formed`: a value can be stored in a column of the type `expected`; `None` is GEOMETRY.
pub fn is_well_formed(value: &[u8], expected: Option<GeometryType>) -> bool {
    let Some((_, mut data)) = value.split_at_checked(4) else {
        return false;
    };
    let Some(found) = skip_geometry(&mut data, 0) else {
        return false;
    };
    let is_subtype = |of| of == GeometryType::Geometrycollection && found.part().is_some();
    data.is_empty() && expected.is_none_or(|of| of == found || is_subtype(of))
}

fn put_header(out: &mut Vec<u8>, t: GeometryType) {
    out.push(1);
    out.extend((t as u32).to_le_bytes());
}

fn put_count(out: &mut Vec<u8>, n: usize) {
    out.extend((n as u32).to_le_bytes());
}

fn put_point(out: &mut Vec<u8>, p: &Point) {
    out.extend(p.x.to_le_bytes());
    out.extend(p.y.to_le_bytes());
}

fn put_points(out: &mut Vec<u8>, points: &[Point]) {
    put_count(out, points.len());
    points.iter().for_each(|p| put_point(out, p));
}

fn put_rings(out: &mut Vec<u8>, rings: &[Ring]) {
    put_count(out, rings.len());
    rings.iter().for_each(|ring| put_points(out, ring));
}

/// `Wkb_visitor`
pub fn to_wkb(geometry: &Geometry, out: &mut Vec<u8>) {
    put_header(out, geometry.geometry_type());
    match geometry {
        Geometry::Point(p) => put_point(out, p),
        Geometry::Linestring(points) => put_points(out, points),
        Geometry::Polygon(rings) => put_rings(out, rings),
        Geometry::Multipoint(points) => {
            put_count(out, points.len());
            for p in points {
                put_header(out, GeometryType::Point);
                put_point(out, p);
            }
        }
        Geometry::Multilinestring(lines) => {
            put_count(out, lines.len());
            for line in lines {
                put_header(out, GeometryType::Linestring);
                put_points(out, line);
            }
        }
        Geometry::Multipolygon(polygons) => {
            put_count(out, polygons.len());
            for rings in polygons {
                put_header(out, GeometryType::Polygon);
                put_rings(out, rings);
            }
        }
        Geometry::Collection(parts) => {
            put_count(out, parts.len());
            parts.iter().for_each(|part| to_wkb(part, out));
        }
    }
}

/// `write_geometry`
pub fn to_value(srid: Srid, geometry: &Geometry, out: &mut Vec<u8>) {
    out.extend(srid.to_le_bytes());
    to_wkb(geometry, out);
}
