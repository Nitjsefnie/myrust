// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/spatial.cc (create_from_wkt, as_wkt), sql/gstream.cc.

//! Geometries as text.

use crate::{Geometry, GeometryType, Point, Ring};
use mysys::dtoa::{FLOATING_POINT_BUFFER, GcvtArg, my_gcvt, my_strtod};

/// The text has another name for a collection than `GeometryType::name`.
const COLLECTION: &[u8] = b"GEOMETRYCOLLECTION";

/// `Gis_read_stream`
struct Stream<'a> {
    text: &'a [u8],
}

impl<'a> Stream<'a> {
    fn peek(&mut self) -> Option<u8> {
        let skipped = self.text.iter().take_while(|c| matches!(c, b' ' | 9..=13)).count();
        self.text = &self.text[skipped..];
        self.text.first().copied()
    }

    /// `check_next_symbol`
    fn symbol(&mut self, symbol: u8) -> Option<()> {
        (self.peek()? == symbol).then(|| self.text = &self.text[1..])
    }

    /// `get_next_word`
    fn word(&mut self) -> Option<&'a [u8]> {
        let is_word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_' || *c >= 0x80;
        if self.peek()?.is_ascii_digit() {
            return None;
        }
        let (word, rest) = self.text.split_at(self.text.iter().take_while(|c| is_word(c)).count());
        self.text = rest;
        (!word.is_empty()).then_some(word)
    }

    /// `get_next_number`
    fn number(&mut self) -> Option<f64> {
        let begins = match (self.peek()?, self.text.get(1)) {
            (b'0'..=b'9' | b'-' | b'+', _) => true,
            (b'.', next) => next.is_some_and(u8::is_ascii_digit),
            _ => false,
        };
        let parsed = begins.then(|| my_strtod(self.text))?;
        self.text = &self.text[parsed.end..];
        (!parsed.overflow && parsed.end > 0).then_some(parsed.value)
    }

    fn point(&mut self) -> Option<Point> {
        Some(Point::new(self.number()?, self.number()?))
    }

    /// What stands in parentheses with commas between.
    fn list<T>(&mut self, one: impl Fn(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        self.symbol(b'(')?;
        let mut list = vec![one(self)?];
        while self.symbol(b',').is_some() {
            list.push(one(self)?);
        }
        self.symbol(b')')?;
        Some(list)
    }

    fn line(&mut self) -> Option<Ring> {
        self.list(Self::point).filter(|points| points.len() >= 2)
    }

    fn ring(&mut self) -> Option<Ring> {
        self.line()
            .filter(|ring| ring.len() >= 4 && ring.first() == ring.last())
    }

    fn multipoint(&mut self) -> Option<Vec<Point>> {
        let mut ahead = Stream { text: self.text };
        ahead.symbol(b'(')?;
        let in_parentheses = ahead.peek() == Some(b'(');
        self.list(|s| {
            if !in_parentheses {
                return s.point();
            }
            s.symbol(b'(')?;
            let point = s.point()?;
            s.symbol(b')')?;
            Some(point)
        })
    }

    fn collection(&mut self, depth: u32) -> Option<Vec<Geometry>> {
        if self.peek()? != b'(' {
            return self.word()?.eq_ignore_ascii_case(b"EMPTY").then(Vec::new);
        }
        let mut ahead = Stream { text: &self.text[1..] };
        if ahead.peek() == Some(b')') {
            self.text = &ahead.text[1..];
            return Some(Vec::new());
        }
        self.list(|s| s.geometry(depth + 1))
    }

    fn geometry(&mut self, depth: u32) -> Option<Geometry> {
        // `check_stack_overrun`
        if depth > 1000 {
            return None;
        }
        let name = self.word()?;
        let is = |t: GeometryType| name.eq_ignore_ascii_case(t.name().as_bytes());
        Some(if is(GeometryType::Point) {
            self.symbol(b'(')?;
            let point = self.point()?;
            self.symbol(b')')?;
            Geometry::Point(point)
        } else if is(GeometryType::Linestring) {
            Geometry::Linestring(self.line()?)
        } else if is(GeometryType::Polygon) {
            Geometry::Polygon(self.list(Self::ring)?)
        } else if is(GeometryType::Multipoint) {
            Geometry::Multipoint(self.multipoint()?)
        } else if is(GeometryType::Multilinestring) {
            Geometry::Multilinestring(self.list(Self::line)?)
        } else if is(GeometryType::Multipolygon) {
            Geometry::Multipolygon(self.list(|s| s.list(Self::ring))?)
        } else if name.eq_ignore_ascii_case(COLLECTION) {
            Geometry::Collection(self.collection(depth)?)
        } else {
            return None;
        })
    }
}

/// `create_from_wkt`
pub fn from_wkt(text: &[u8]) -> Option<Geometry> {
    let mut stream = Stream { text };
    let geometry = stream.geometry(0)?;
    stream.peek().is_none().then_some(geometry)
}

/// `qs_append(double)`
fn put_number(out: &mut Vec<u8>, v: f64) {
    const MAX_DIGITS_IN_DOUBLE: usize = 25;
    let mut buf = [0; FLOATING_POINT_BUFFER];
    let (len, _) = my_gcvt(v, GcvtArg::Double, MAX_DIGITS_IN_DOUBLE, &mut buf);
    out.extend_from_slice(&buf[..len]);
}

fn put_point(out: &mut Vec<u8>, p: &Point) {
    put_number(out, p.x);
    out.push(b' ');
    put_number(out, p.y);
}

fn put_list<T>(out: &mut Vec<u8>, list: &[T], one: impl Fn(&mut Vec<u8>, &T)) {
    out.push(b'(');
    for (i, item) in list.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        one(out, item);
    }
    out.push(b')');
}

fn put_line(out: &mut Vec<u8>, points: &Ring) {
    put_list(out, points, put_point);
}

/// Whether `as_wkt` writes the geometry: a point or a line with a number that is not finite it does not, others it does.
pub fn has_wkt(geometry: &Geometry) -> bool {
    match geometry {
        Geometry::Point(_) | Geometry::Linestring(_) => geometry.is_finite(),
        Geometry::Collection(parts) => parts.iter().all(has_wkt),
        _ => true,
    }
}

/// `as_wkt`
pub fn to_wkt(geometry: &Geometry, out: &mut Vec<u8>) {
    out.extend_from_slice(match geometry {
        Geometry::Collection(_) => COLLECTION,
        _ => geometry.geometry_type().name().as_bytes(),
    });
    match geometry {
        Geometry::Point(p) => put_list(out, std::slice::from_ref(p), put_point),
        Geometry::Linestring(points) => put_line(out, points),
        Geometry::Polygon(lines) | Geometry::Multilinestring(lines) => put_list(out, lines, put_line),
        Geometry::Multipoint(points) => {
            put_list(out, points, |out, p| put_list(out, std::slice::from_ref(p), put_point))
        }
        Geometry::Multipolygon(polygons) => put_list(out, polygons, |out, rings| put_list(out, rings, put_line)),
        Geometry::Collection(parts) if parts.is_empty() => out.extend_from_slice(b" EMPTY"),
        Geometry::Collection(parts) => put_list(out, parts, |out, part| to_wkt(part, out)),
    }
}
