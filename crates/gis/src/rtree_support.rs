// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/gis/rtree_support.cc, sql/gis/rtree_support.h.

//! What an R-tree asks of rectangles. In an index a rectangle is four numbers: xmin, xmax, ymin, ymax.
//!
//! shortcut: systems of the plane only, to be extended by Boost's rectangles on an ellipsoid. [`get_mbr_from_store`] gives no rectangle for
//! a geographic system, so that no index has one.

use crate::wkb::{Reading, from_value};
use crate::{Mbr, SpatialReferenceSystem, Srid};

/// `DATA_MBR_LEN`
pub const MBR_LEN: usize = 32;

type Srs<'a> = Option<&'a SpatialReferenceSystem>;

/// `rtr_read_mbr`. `bytes` has at least [`MBR_LEN`] of them.
pub fn read_mbr(bytes: &[u8]) -> Mbr {
    let at = |i: usize| f64::from_le_bytes(bytes[8 * i..8 * i + 8].try_into().expect("eight bytes"));
    Mbr {
        xmin: at(0),
        xmax: at(1),
        ymin: at(2),
        ymax: at(3),
    }
}

/// `rtr_write_mbr`
pub fn write_mbr(mbr: &Mbr) -> [u8; MBR_LEN] {
    let mut bytes = [0; MBR_LEN];
    for (to, from) in bytes
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip([mbr.xmin, mbr.xmax, mbr.ymin, mbr.ymax])
    {
        *to = from.to_le_bytes();
    }
    bytes
}

fn assert_plane(srs: Srs<'_>) {
    assert!(
        srs.is_none_or(|s| s.is_cartesian()),
        "a rectangle of a geographic reference system"
    );
}

/// `a` covers `b`.
pub fn mbr_contain_cmp(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> bool {
    assert_plane(srs);
    b.is_covered_by(a)
}

/// `b` covers `a`. Everything covers the rectangle of nothing ([`Mbr::default`]): who asks for that one wants all entries. In an index of 5.7
/// it stands for an empty collection, which covers everything now.
pub fn mbr_within_cmp(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> bool {
    assert_plane(srs);
    if a.xmax < a.xmin || a.ymax < a.ymin {
        return true;
    }
    let b = Mbr {
        xmin: b.xmin.min(b.xmax),
        xmax: b.xmin.max(b.xmax),
        ymin: b.ymin.min(b.ymax),
        ymax: b.ymin.max(b.ymax),
    };
    a.is_covered_by(&b)
}

pub fn mbr_intersect_cmp(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> bool {
    assert_plane(srs);
    a.intersects(b)
}

pub fn mbr_disjoint_cmp(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> bool {
    !mbr_intersect_cmp(srs, a, b)
}

pub fn mbr_equal_physically(a: &Mbr, b: &Mbr) -> bool {
    (a.xmin, a.xmax, a.ymin, a.ymax) == (b.xmin, b.xmax, b.ymin, b.ymax)
}

/// Equal but for the rounding of the last digit, as Boost has it (`math::equals`)
pub fn mbr_equal_logically(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> bool {
    assert_plane(srs);
    let equal = |a: f64, b: f64| {
        a == b || a.is_finite() && b.is_finite() && (a - b).abs() <= f64::EPSILON * a.abs().max(b.abs()).max(1.0)
    };
    equal(a.xmin, b.xmin) && equal(a.xmax, b.xmax) && equal(a.ymin, b.ymin) && equal(a.ymax, b.ymax)
}

/// Makes `a` cover `b` too.
pub fn mbr_join(srs: Srs<'_>, a: &mut Mbr, b: &Mbr) {
    assert_plane(srs);
    a.join(b);
}

pub fn compute_area(srs: Srs<'_>, a: &Mbr) -> f64 {
    assert_plane(srs);
    (a.xmax - a.xmin) * (a.ymax - a.ymin)
}

/// The area of both joined
pub fn mbr_join_area(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> f64 {
    let mut joined = *a;
    mbr_join(srs, &mut joined, b);
    let area = compute_area(srs, &joined);
    if area.is_finite() { area } else { f64::MAX }
}

/// By how much `a` grows if it is to cover `b`, and its area then. One without area counts as a very small one.
pub fn rtree_area_increase(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> (f64, f64) {
    let finite = |area: f64| if area.is_infinite() { f64::MAX } else { area };
    let mut area = compute_area(srs, a);
    if area == 0.0 {
        area = 0.001 * 0.001;
    }
    let mut joined = *a;
    mbr_join(srs, &mut joined, b);
    let joined = finite(compute_area(srs, &joined));
    (joined - finite(area), joined)
}

/// The area that both have in common
pub fn rtree_area_overlapping(srs: Srs<'_>, a: &Mbr, b: &Mbr) -> f64 {
    if !mbr_intersect_cmp(srs, a, b) {
        return 0.0;
    }
    let common = Mbr {
        xmin: a.xmin.max(b.xmin),
        xmax: a.xmax.min(b.xmax),
        ymin: a.ymin.max(b.ymin),
        ymax: a.ymax.min(b.ymax),
    };
    let area = compute_area(srs, &common);
    if area.is_nan() { 0.0 } else { area }
}

/// The rectangle around a stored geometry, and the number of its reference system. An empty geometry has the whole plane. `None`: the
/// value is no geometry, or the system is not one of the plane.
pub fn get_mbr_from_store(srs: Srs<'_>, store: &[u8]) -> Option<(Srid, Mbr)> {
    if srs.is_some_and(|s| !s.is_cartesian()) {
        return None;
    }
    let (srid, geometry) = from_value(store, Reading::Stored)?;
    let mbr = geometry.mbr();
    if mbr.xmin > mbr.xmax {
        let all = Mbr {
            xmin: f64::MIN,
            xmax: f64::MAX,
            ymin: f64::MIN,
            ymax: f64::MAX,
        };
        return Some((srid, all));
    }
    Some((srid, mbr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wkb::to_value;
    use crate::wkt::from_wkt;

    fn mbr(xmin: f64, xmax: f64, ymin: f64, ymax: f64) -> Mbr {
        Mbr { xmin, xmax, ymin, ymax }
    }

    #[test]
    fn relations() {
        let (big, small, aside) = (mbr(0., 10., 0., 10.), mbr(2., 3., 2., 3.), mbr(11., 12., 0., 1.));
        let nothing = Mbr::default();
        assert!(mbr_contain_cmp(None, &big, &small) && !mbr_contain_cmp(None, &small, &big));
        assert!(mbr_within_cmp(None, &small, &big) && !mbr_within_cmp(None, &big, &small));
        assert!(mbr_within_cmp(None, &nothing, &small) && mbr_within_cmp(None, &big, &nothing));
        assert!(mbr_intersect_cmp(None, &big, &mbr(10., 11., 10., 11.)) && mbr_disjoint_cmp(None, &big, &aside));
        let near = mbr(0.1 + 0.2, 1., 0., 1.);
        assert!(mbr_equal_logically(None, &near, &mbr(0.3, 1., 0., 1.)));
        assert!(!mbr_equal_physically(&near, &mbr(0.3, 1., 0., 1.)));
    }

    #[test]
    fn areas() {
        let (a, point) = (mbr(0., 2., 0., 2.), mbr(3., 3., 1., 1.));
        assert_eq!(mbr_join_area(None, &a, &point), 6.);
        assert_eq!(rtree_area_increase(None, &a, &point), (2., 6.));
        assert_eq!(rtree_area_increase(None, &point, &a), (6. - 0.001 * 0.001, 6.));
        assert_eq!(rtree_area_overlapping(None, &a, &mbr(1., 5., 1., 5.)), 1.);
        assert_eq!(rtree_area_overlapping(None, &a, &point), 0.);
        assert_eq!(mbr_join_area(None, &mbr(f64::MIN, f64::MAX, 0., 1.), &a), f64::MAX);
    }

    #[test]
    fn stored() {
        let of = |text: &str| {
            let mut value = Vec::new();
            to_value(7, &from_wkt(text.as_bytes()).unwrap(), &mut value);
            get_mbr_from_store(None, &value).map(|(srid, m)| (srid, read_mbr(&write_mbr(&m))))
        };
        let (srid, m) = of("LINESTRING(3 1, -1 5)").unwrap();
        assert!(srid == 7 && mbr_equal_physically(&m, &mbr(-1., 3., 1., 5.)));
        let (_, m) = of("GEOMETRYCOLLECTION EMPTY").unwrap();
        assert!(mbr_equal_physically(&m, &mbr(f64::MIN, f64::MAX, f64::MIN, f64::MAX)));
        assert!(get_mbr_from_store(None, &[1, 2, 3]).is_none());
    }
}
