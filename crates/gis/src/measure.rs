// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/area.cc, length.cc, distance.cc, distance_sphere.cc, hausdorff_distance.cc, frechet_distance.cc,
// simplify.cc, line_interpolate.cc and what they and sql/item_geofunc.cc (centroid, convex hull) call of Boost.Geometry.

//! Areas, lengths, distances, centroids and hulls. The sums run in Boost's order, since the last digits are seen.

use crate::interrupt::is_stopped;
use crate::overlay::{in_ring, on_segment, same_point, segments_meet};
use crate::side::side;
use crate::{Geometry, Point, Ring, SpatialReferenceSystem};
use std::cmp::Ordering;
use std::f64::consts::{FRAC_PI_2, PI};

/// `math::equals`
fn equals(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= f64::EPSILON * a.abs().max(b.abs()).max(1.0)
}

/// How far two points are apart: in the plane, or on a spheroid with coordinates in radians (`strategy::distance::andoyer`).
#[derive(Clone, Copy, Debug)]
pub enum Metric {
    Cartesian,
    Spheroid { major: f64, minor: f64 },
}

impl Metric {
    pub fn of(srs: Option<&SpatialReferenceSystem>) -> Metric {
        match srs.filter(|srs| srs.is_geographic) {
            None => Metric::Cartesian,
            Some(srs) => Metric::Spheroid {
                major: srs.semi_major_axis,
                minor: srs.semi_minor_axis(),
            },
        }
    }

    pub fn distance(self, p: Point, q: Point) -> f64 {
        match self {
            Metric::Cartesian => p.distance(q),
            Metric::Spheroid { major, minor } => spheroid_distance(p, q, major, minor),
        }
    }

    fn length(self, line: &[Point]) -> f64 {
        line.windows(2).map(|w| self.distance(w[0], w[1])).sum()
    }
}

/// `meridian_inverse::apply(lat)` of order 1: the arc of a meridian from the equator.
fn meridian_arc(latitude: f64, major: f64, flattening: f64) -> f64 {
    let n = flattening / (2.0 - flattening);
    major / (1.0 + n) * (latitude - 1.5 * n * (2.0 * latitude).sin())
}

/// `strategy::distance::geographic` with `andoyer_inverse`
fn spheroid_distance(p: Point, q: Point, major: f64, minor: f64) -> f64 {
    let f = (major - minor) / major;
    let (lat1, lat2) = (p.y, q.y);
    let mut apart = (q.x - p.x) % (2.0 * PI);
    if apart > PI {
        apart -= 2.0 * PI;
    } else if apart < -PI {
        apart += 2.0 * PI;
    }
    let (low, high) = (lat1.min(lat2), lat1.max(lat2));
    let arc = |latitude| meridian_arc(latitude, major, f);
    if equals(apart, 0.0) || equals(high, FRAC_PI_2) && equals(low, -FRAC_PI_2) {
        return (arc(high) - arc(low)).abs();
    }
    if equals(apart.abs(), PI) {
        let sign = if low + high < 0.0 { -1.0 } else { 1.0 };
        return (sign * 2.0 * arc(FRAC_PI_2) - arc(low) - arc(high)).abs();
    }
    let (sin1, cos1) = lat1.sin_cos();
    let (sin2, cos2) = lat2.sin_cos();
    let cos_d = (sin1 * sin2 + cos1 * cos2 * (q.x - p.x).cos()).clamp(-1.0, 1.0);
    let d = cos_d.acos();
    let k = (sin1 - sin2) * (sin1 - sin2);
    let l = (sin1 + sin2) * (sin1 + sin2);
    let three_sin_d = 3.0 * d.sin();
    let part = |sum: f64, by: f64| if equals(by, 0.0) { 0.0 } else { sum / by };
    let h = part(d + three_sin_d, 1.0 - cos_d);
    let g = part(d - three_sin_d, 1.0 + cos_d);
    major * (d - f / 4.0 * (h * k + g * l))
}

/// `strategy::area::cartesian`, positive against the clock; from the end, as Boost sees such a ring.
pub(crate) fn ring_area(ring: &[Point]) -> f64 {
    let sides = ring.windows(2).rev();
    sides.fold(0.0, |sum, w| sum + (w[1].x + w[0].x) * (w[1].y - w[0].y)) / 2.0
}

/// `calculate_polygon_sum`
pub(crate) fn polygon_area(rings: &[Ring]) -> f64 {
    let (outer, holes) = rings
        .split_first()
        .map_or((0.0, rings), |(outer, holes)| (ring_area(outer), holes));
    outer + holes.iter().fold(0.0, |sum, hole| sum + ring_area(hole))
}

/// The square of the distance of a point to a segment (`projected_point`).
fn to_segment_squared(p: Point, a: Point, b: Point) -> f64 {
    let (vx, vy) = (b.x - a.x, b.y - a.y);
    let (wx, wy) = (p.x - a.x, p.y - a.y);
    let along = wx * vx + wy * vy;
    let squared = vx * vx + vy * vy;
    let closest = if along <= 0.0 {
        a
    } else if squared <= along {
        b
    } else {
        let fraction = along / squared;
        Point::new(a.x + fraction * vx, a.y + fraction * vy)
    };
    (p.x - closest.x) * (p.x - closest.x) + (p.y - closest.y) * (p.y - closest.y)
}

/// `bashein_detmer` over the rings of polygons, seen from their first point. `None`: they have no area.
fn centroid_of_area(polygons: &[&[Ring]]) -> Option<Point> {
    let origin = *polygons.first()?.first()?.first()?;
    let (mut area, mut x, mut y) = (0.0, 0.0, 0.0);
    for w in polygons.iter().flat_map(|p| p.iter()).flat_map(|r| r.windows(2)) {
        let (x1, y1) = (w[0].x - origin.x, w[0].y - origin.y);
        let (x2, y2) = (w[1].x - origin.x, w[1].y - origin.y);
        let a = x1 * y2 - y1 * x2;
        area += a;
        x += a * (x1 + x2);
        y += a * (y1 + y2);
    }
    let three = 3.0 * area;
    (!equals(area, 0.0) && three.is_finite()).then(|| Point::new(x / three + origin.x, y / three + origin.y))
}

/// `weighted_length`
fn centroid_of_length(lines: &[&[Point]]) -> Option<Point> {
    let (mut length, mut x, mut y) = (0.0, 0.0, 0.0);
    for w in lines.iter().flat_map(|l| l.windows(2)) {
        let d = w[0].distance(w[1]);
        length += d;
        x += (w[0].x + w[1].x) * (d / 2.0);
        y += (w[0].y + w[1].y) * (d / 2.0);
    }
    (!equals(length, 0.0) && length.is_finite()).then(|| Point::new(x / length, y / length))
}

fn average(points: &[Point]) -> Option<Point> {
    let n = points.len() as f64;
    let (x, y) = points.iter().fold((0.0, 0.0), |(x, y), p| (x + p.x, y + p.y));
    (n > 0.0).then(|| Point::new(x / n, y / n))
}

/// By x, then by y; 0 and -0 are the same, so that the first one stays in front.
fn sort_points(points: &mut [Point]) {
    points.sort_by(|a, b| (a.x, a.y).partial_cmp(&(b.x, b.y)).unwrap_or(Ordering::Equal));
}

/// `graham_andrew`: a ring against the clock.
fn hull_of(mut points: Vec<Point>) -> Ring {
    sort_points(&mut points);
    let (Some(&left), Some(&right)) = (points.first(), points.last()) else {
        return Ring::new();
    };
    let half = |factor: i32| {
        let mut hull = vec![left];
        let of_half = points.iter().filter(|&&p| side(left, right, p) == factor);
        for &p in of_half.chain([&right]) {
            hull.push(p);
            while let &[.., a, b, last] = &hull[..]
                && factor * side(a, last, b) <= 0
            {
                hull.truncate(hull.len() - 2);
                hull.push(last);
            }
        }
        hull
    };
    let (mut ring, upper) = (half(-1), half(1));
    ring.extend(upper.iter().rev().skip(1));
    if ring.len() < 4 {
        ring.push(ring[0]);
    }
    ring
}

/// `douglas_peucker` between two points that stay. Boost calls itself, for a line of many points too often for a thread's stack.
fn consider(points: &[Point], keep: &mut [bool], from: usize, to: usize, limit: f64) {
    let mut todo = vec![(from, to)];
    while let Some((from, to)) = todo.pop().filter(|_| !is_stopped()) {
        let (mut farthest, mut at) = (-1.0, to);
        for i in from + 1..to {
            let d = to_segment_squared(points[i], points[from], points[to]);
            if farthest < d {
                (farthest, at) = (d, i);
            }
        }
        if limit < farthest && at != to {
            keep[at] = true;
            todo.extend([(from, at), (at, to)]);
        }
    }
}

/// `simplify_range_insert`
pub(crate) fn simplify_line(points: &[Point], max_distance: f64) -> Ring {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let mut keep = vec![false; points.len()];
    let last = points.len() - 1;
    (keep[0], keep[last]) = (true, true);
    consider(points, &mut keep, 0, last, max_distance * max_distance);
    points
        .iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(p, _)| *p)
        .collect()
}

/// `simplify_range`. `None`: only one point is left.
fn simplify_open(line: &[Point], max_distance: f64) -> Option<Ring> {
    let simple = simplify_line(line, max_distance);
    (simple.iter().any(|p| *p != simple[0]) || simple.len() > 2).then_some(simple)
}

/// `simplify_ring`: begun at a point far from the first one, so that it does not hang on where the ring begins.
fn simplify_ring(ring: &[Point], max_distance: f64) -> Ring {
    let sign = |ring: &[Point]| ring_area(ring).partial_cmp(&0.0);
    let size = ring.len();
    let mut visited = Vec::new();
    let mut index = 0;
    for step in [0, size / 4, size / 8, size / 4] {
        let from = ring[(index + step) % size];
        let mut farthest = -1.0;
        for (i, p) in ring.iter().enumerate() {
            let d = (p.x - from.x) * (p.x - from.x) + (p.y - from.y) * (p.y - from.y);
            if d > farthest {
                (farthest, index) = (d, i);
            }
        }
        if visited.contains(&index) {
            continue;
        }
        let start = if index == size - 1 { 0 } else { index };
        let mut rotated = ring[..size - 1].to_vec();
        rotated.rotate_left(start);
        rotated.push(ring[start]);
        let simple = simplify_line(&rotated, max_distance);
        if sign(&simple) == sign(ring) {
            return simple;
        }
        if visited.is_empty() && Metric::Cartesian.length(ring) < 3.0 * max_distance {
            break;
        }
        visited.push(index);
    }
    Ring::new()
}

fn simplify_polygon(rings: &[Ring], max_distance: f64) -> Option<Vec<Ring>> {
    let outer = simplify_ring(&rings[0], max_distance);
    if outer.len() < 4 {
        return None;
    }
    let inner = rings[1..].iter().map(|r| simplify_ring(r, max_distance));
    Some([outer].into_iter().chain(inner.filter(|r| r.len() >= 4)).collect())
}

fn in_polygon(p: Point, rings: &[Ring]) -> bool {
    in_ring(p, &rings[0]) >= 0 && rings[1..].iter().all(|r| in_ring(p, r) <= 0)
}

/// What a geometry is made of, for a look at every pair.
#[derive(Default)]
pub(crate) struct Parts<'a> {
    pub points: Vec<Point>,
    pub lines: Vec<&'a [Point]>,
    pub polygons: Vec<&'a [Ring]>,
}

impl<'a> Parts<'a> {
    fn add(&mut self, geometry: &'a Geometry) {
        match geometry {
            Geometry::Point(p) => self.points.push(*p),
            Geometry::Multipoint(points) => self.points.extend(points),
            Geometry::Linestring(line) => self.lines.push(line),
            Geometry::Multilinestring(lines) => self.lines.extend(lines.iter().map(|l| &l[..])),
            Geometry::Polygon(rings) => self.polygons.push(rings),
            Geometry::Multipolygon(polygons) => self.polygons.extend(polygons.iter().map(|p| &p[..])),
            Geometry::Collection(parts) => parts.iter().for_each(|g| self.add(g)),
        }
    }

    pub fn of(geometry: &'a Geometry) -> Parts<'a> {
        let mut parts = Parts::default();
        parts.add(geometry);
        parts
    }

    fn segments(&self) -> impl Iterator<Item = (Point, Point)> + Clone + '_ {
        let rings = self.polygons.iter().flat_map(|p| p.iter()).map(|r| &r[..]);
        let lines = self.lines.iter().copied().chain(rings);
        lines.flat_map(|l| l.windows(2)).map(|w| (w[0], w[1]))
    }

    /// A point of each part
    fn starts(&self) -> impl Iterator<Item = Point> + '_ {
        let of_polygons = self.polygons.iter().map(|p| p[0][0]);
        (self.points.iter().copied())
            .chain(self.lines.iter().map(|l| l[0]))
            .chain(of_polygons)
    }

    fn holds_start_of(&self, other: &Parts) -> bool {
        other
            .starts()
            .any(|p| self.polygons.iter().any(|rings| in_polygon(p, rings)))
    }
}

/// `bg::intersects` in the plane
pub fn intersects(a: &Geometry, b: &Geometry) -> bool {
    let (a, b) = (Parts::of(a), Parts::of(b));
    a.points.iter().any(|&p| b.points.iter().any(|&q| same_point(p, q)))
        || a.points.iter().any(|&p| b.segments().any(|(c, d)| on_segment(p, c, d)))
        || b.points.iter().any(|&p| a.segments().any(|(c, d)| on_segment(p, c, d)))
        || a.segments()
            .any(|(p, q)| b.segments().any(|(c, d)| segments_meet(p, q, c, d)))
        || a.holds_start_of(&b)
        || b.holds_start_of(&a)
}

/// `Distance`: of two geometries that are not empty. On the globe only between points: `None` for others.
pub fn distance(a: &Geometry, b: &Geometry, metric: Metric) -> Option<f64> {
    let (pa, pb) = (Parts::of(a), Parts::of(b));
    let pairs = pa.points.iter().flat_map(|&p| pb.points.iter().map(move |&q| (p, q)));
    if let Metric::Spheroid { .. } = metric {
        let only_points = |p: &Parts| p.lines.is_empty() && p.polygons.is_empty();
        let nearest = pairs.map(|(p, q)| metric.distance(p, q)).fold(f64::INFINITY, f64::min);
        return (only_points(&pa) && only_points(&pb)).then_some(nearest);
    }
    if intersects(a, b) {
        return Some(0.0);
    }
    let mut nearest = f64::INFINITY;
    let mut see = |d: f64| nearest = d.min(nearest);
    pairs.for_each(|(p, q)| see((p.x - q.x) * (p.x - q.x) + (p.y - q.y) * (p.y - q.y)));
    for (points, other) in [(&pa, &pb), (&pb, &pa)] {
        let ends = points.segments().flat_map(|(p, q)| [p, q]);
        for p in points.points.iter().copied().chain(ends) {
            other.segments().for_each(|(c, d)| see(to_segment_squared(p, c, d)));
        }
    }
    Some(nearest.sqrt())
}

/// `strategy::distance::haversine`: of points in radians.
pub fn distance_sphere(a: &[Point], b: &[Point], radius: f64) -> f64 {
    let hav = |t: f64| (t / 2.0).sin() * (t / 2.0).sin();
    let of = |p: Point, q: Point| {
        let a = hav(q.y - p.y) + p.y.cos() * q.y.cos() * hav(q.x - p.x);
        radius * 2.0 * a.sqrt().asin()
    };
    let pairs = a.iter().flat_map(|&p| b.iter().map(move |&q| of(p, q)));
    pairs.fold(f64::INFINITY, f64::min)
}

/// `discrete_hausdorff_distance`: of points, which are those of a line or of several points.
fn hausdorff(a: &[Point], b: &[Point], metric: Metric) -> f64 {
    let nearest = |p: Point| b.iter().map(|&q| metric.distance(p, q)).fold(f64::INFINITY, f64::min);
    a.iter().map(|&p| nearest(p)).fold(0.0, f64::max)
}

/// `Hausdorff_distance`. `None`: not of these types.
pub fn hausdorff_distance(a: &Geometry, b: &Geometry, metric: Metric) -> Option<f64> {
    use Geometry::*;
    let lines = |g: &Geometry| match g {
        Linestring(line) => vec![line.clone()],
        Multilinestring(lines) => lines.clone(),
        _ => Vec::new(),
    };
    match (a, b) {
        (Point(p), Multipoint(q)) | (Multipoint(q), Point(p)) => Some(hausdorff(&[*p], q, metric)),
        (Multipoint(p), Multipoint(q)) | (Linestring(p), Linestring(q)) => Some(hausdorff(p, q, metric)),
        (Linestring(_) | Multilinestring(_), Linestring(_) | Multilinestring(_)) => {
            let (single, several) = if let Linestring(_) = a {
                (lines(a), lines(b))
            } else {
                (lines(b), lines(a))
            };
            let all = single
                .iter()
                .flat_map(|p| several.iter().map(move |q| hausdorff(p, q, metric)));
            Some(all.fold(0.0, f64::max))
        }
        _ => None,
    }
}

/// `discrete_frechet_distance` of two lines
pub fn frechet_distance(a: &[Point], b: &[Point], metric: Metric) -> f64 {
    let mut row: Vec<f64> = Vec::with_capacity(b.len());
    for (i, &p) in a.iter().enumerate() {
        let mut diagonal = f64::INFINITY;
        for (j, &q) in b.iter().enumerate() {
            let d = metric.distance(p, q);
            let left = if j > 0 { row[j - 1] } else { f64::INFINITY };
            let above = if i > 0 { row[j] } else { f64::INFINITY };
            let before = if i == 0 && j == 0 {
                0.0
            } else {
                left.min(above).min(diagonal)
            };
            diagonal = above;
            let value = d.max(before);
            if i == 0 {
                row.push(value);
            } else {
                row[j] = value;
            }
        }
    }
    row.last().copied().unwrap_or(0.0)
}

/// `interpolate_range` in the plane: the points at each multiple of a distance, or only the first.
pub fn line_interpolate(line: &[Point], distance: f64, several: bool) -> Vec<Point> {
    if distance <= 0.0 {
        return vec![line[0]];
    }
    let mut found = Vec::new();
    let (mut next, mut behind) = (distance, 0.0);
    for w in line.windows(2) {
        let end = behind + w[0].distance(w[1]);
        let mut start = w[0];
        while end >= next {
            let fraction = (next - behind) / (end - behind);
            let between = |a: f64, b: f64| b * fraction + a * (1.0 - fraction);
            start = Point::new(between(start.x, w[1].x), between(start.y, w[1].y));
            found.push(start);
            if !several {
                return found;
            }
            (behind, next) = (next, next + distance);
        }
        behind = end;
    }
    if found.is_empty() {
        found.extend(line.last());
    }
    found
}

impl Geometry {
    /// `Area` in the plane, of polygons whose rings are right (`correct`).
    pub fn area(&self) -> Option<f64> {
        match self {
            Geometry::Polygon(rings) => Some(polygon_area(rings)),
            Geometry::Multipolygon(polygons) => Some(polygons.iter().map(|p| polygon_area(p)).sum()),
            _ => None,
        }
    }

    /// `Length` of lines
    pub fn length(&self, metric: Metric) -> Option<f64> {
        match self {
            Geometry::Linestring(line) => Some(metric.length(line)),
            Geometry::Multilinestring(lines) => Some(lines.iter().map(|l| metric.length(l)).sum()),
            _ => None,
        }
    }

    /// `bg_centroid`, `geometry_collection_centroid`: of a collection that of its parts with the most dimensions.
    pub fn centroid(&self) -> Option<Point> {
        if let Geometry::Point(p) = self {
            return Some(*p);
        }
        let parts = Parts::of(self);
        if let Some(polygon) = parts.polygons.first() {
            // `point_on_border`
            return centroid_of_area(&parts.polygons).or(Some(polygon[0][0]));
        }
        if let Some(line) = parts.lines.first() {
            return centroid_of_length(&parts.lines).or(Some(line[0]));
        }
        average(&parts.points)
    }

    /// `bg_convex_hull`
    pub fn convex_hull(&self) -> Option<Geometry> {
        if let Geometry::Point(_) = self {
            return Some(self.clone());
        }
        // Of a polygon only the outer ring counts, also where a hole reaches out of it.
        let parts = Parts::of(self);
        let outer = parts.polygons.iter().map(|p| &p[0][..]);
        let lines = parts.lines.iter().copied().chain(outer);
        let mut points: Vec<Point> = lines.flatten().copied().collect();
        points.extend(&parts.points);
        sort_points(&mut points);
        let first = *points.first()?;
        let last = *points.iter().find(|p| Some(*p) == points.last())?;
        if first == last {
            return Some(Geometry::Point(first));
        }
        if points.iter().all(|&p| side(first, last, p) == 0) {
            return Some(Geometry::Linestring(vec![first, last]));
        }
        Some(Geometry::Polygon(vec![hull_of(points)]))
    }

    /// `Simplify`. `None`: nothing is left.
    pub fn simplify(&self, max_distance: f64) -> Option<Geometry> {
        Some(match self {
            Geometry::Point(_) | Geometry::Multipoint(_) => self.clone(),
            Geometry::Linestring(line) => Geometry::Linestring(simplify_open(line, max_distance)?),
            Geometry::Multilinestring(lines) => {
                let left: Vec<_> = lines.iter().filter_map(|l| simplify_open(l, max_distance)).collect();
                (!left.is_empty()).then_some(Geometry::Multilinestring(left))?
            }
            Geometry::Polygon(rings) => Geometry::Polygon(simplify_polygon(rings, max_distance)?),
            Geometry::Multipolygon(polygons) => {
                let left: Vec<_> = (polygons.iter())
                    .filter_map(|p| simplify_polygon(p, max_distance))
                    .collect();
                (!left.is_empty()).then_some(Geometry::Multipolygon(left))?
            }
            Geometry::Collection(parts) => {
                let left: Vec<_> = parts.iter().filter_map(|g| g.simplify(max_distance)).collect();
                (!left.is_empty()).then_some(Geometry::Collection(left))?
            }
        })
    }
}
