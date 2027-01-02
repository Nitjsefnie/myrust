// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc, sql/gis/st_units_of_measure.cc.

//! Functions that measure geometries or make simpler ones of them. The algorithms are those of crate `gis`.

use crate::item_geofunc::*;
use crate::item_geofunc_buffer::{ItemFuncBufferStrategy, ItemFuncStBuffer};
use crate::item_geofunc_cast::*;
use crate::item_geofunc_setops::ItemFuncSetOperation;
use crate::*;
use errors::*;
use gis::interrupt::interruptible;
use gis::measure::{self, Metric};
use gis::relate::{Relation, relation};
use gis::set_operation::SetOperation;
use gis::{Geometry, Mbr, Point};
use session::{KilledState, Reported, Thd};
use strings::{SqlString, my_charset_utf8mb4_0900_ai_ci, my_charset_utf8mb4_bin};

/// `units`: the metres in a unit
const UNITS: &[(&str, f64)] = &[
    ("millimetre", 0.001),
    ("centimetre", 0.01),
    ("metre", 1.0),
    ("foot", 0.3048),
    ("US survey foot", 0.30480060960121924),
    ("Clarke's foot", 0.3047972654),
    ("fathom", 1.8288),
    ("nautical mile", 1852.0),
    ("German legal metre", 1.0000135965),
    ("US survey chain", 20.11684023368047),
    ("US survey link", 0.2011684023368047),
    ("US survey mile", 1609.3472186944375),
    ("kilometre", 1000.0),
    ("Clarke's yard", 0.9143917962),
    ("Clarke's chain", 20.1166195164),
    ("Clarke's link", 0.201166195164),
    ("British yard (Sears 1922)", 0.9143984146160287),
    ("British foot (Sears 1922)", 0.3047994715386762),
    ("British chain (Sears 1922)", 20.116765121552632),
    ("British link (Sears 1922)", 0.2011676512155263),
    ("British yard (Benoit 1895 A)", 0.9143992),
    ("British foot (Benoit 1895 A)", 0.3047997333333333),
    ("British chain (Benoit 1895 A)", 20.1167824),
    ("British link (Benoit 1895 A)", 0.201167824),
    ("British yard (Benoit 1895 B)", 0.9143992042898124),
    ("British foot (Benoit 1895 B)", 0.30479973476327077),
    ("British chain (Benoit 1895 B)", 20.116782494375872),
    ("British link (Benoit 1895 B)", 0.2011678249437587),
    ("British foot (1865)", 0.30480083333333335),
    ("Indian foot", 0.30479951024814694),
    ("Indian foot (1937)", 0.30479841),
    ("Indian foot (1962)", 0.3047996),
    ("Indian foot (1975)", 0.3047995),
    ("Indian yard", 0.9143985307444408),
    ("Indian yard (1937)", 0.91439523),
    ("Indian yard (1962)", 0.9143988),
    ("Indian yard (1975)", 0.9143985),
    ("Statute mile", 1609.344),
    ("Gold Coast foot", 0.3047997101815088),
    ("British foot (1936)", 0.3048007491),
    ("yard", 0.9144),
    ("chain", 20.1168),
    ("link", 0.201168),
    ("British yard (Sears 1922 truncated)", 0.914398),
    ("British foot (Sears 1922 truncated)", 0.30479933333333337),
    ("British chain (Sears 1922 truncated)", 20.116756),
    ("British link (Sears 1922 truncated)", 0.20116756),
];

fn out_of_range(thd: &mut Thd, what: &str, func: &str) -> Reported {
    thd.my_error(ER_DATA_OUT_OF_RANGE, &[what.into(), func.into()])
}

/// Runs a computation that may last, and that ends early when the statement is killed.
pub(crate) fn while_wanted<T>(thd: &mut Thd, work: impl FnOnce() -> T) -> Result<T, Reported> {
    let shared = thd.shared.clone();
    let found = interruptible(move || shared.killed() != KilledState::NotKilled, work);
    let killed = |thd: &mut Thd| match thd.check_killed() {
        Err(reported) => reported,
        Ok(()) => thd.my_error(ER_QUERY_INTERRUPTED, &[]),
    };
    found.ok_or_else(|| killed(thd))
}

/// `not_implemented_exception`, for the kind of system that the geometries have.
pub(crate) fn not_implemented(thd: &mut Thd, func: &str, srs: &Srs, geometries: &[&Geometry]) -> Reported {
    let names: Vec<&str> = geometries.iter().map(|g| g.geometry_type().name()).collect();
    let code = match geographic(srs) {
        Some(_) => ER_NOT_IMPLEMENTED_FOR_GEOGRAPHIC_SRS,
        None => ER_NOT_IMPLEMENTED_FOR_CARTESIAN_SRS,
    };
    thd.my_error(code, &[func.into(), (&names.join(", ")).into()])
}

/// What MySQL has and this server not yet: computations on the globe.
fn not_yet(thd: &mut Thd, func: &str) -> Reported {
    let text = format!("{func} in a geographic reference system");
    thd.my_error(ER_NOT_SUPPORTED_YET, &[(&text).into()])
}

/// Refuses what is computed in the plane only, but for points, which lie alike on the globe.
pub(crate) fn check_plane(thd: &mut Thd, func: &str, srs: &Srs, geometries: &[&Geometry]) -> Result<(), Reported> {
    let are_points = |g: &&Geometry| matches!(g, Geometry::Point(_) | Geometry::Multipoint(_));
    match geographic(srs).is_none() || geometries.iter().all(are_points) {
        true => Ok(()),
        false => Err(not_yet(thd, func)),
    }
}

/// The result of a metre-like number in the unit of an argument (`ConvertUnit`), if there is one.
fn in_unit(cx: &mut EvalContext, unit: Option<&ItemId>, srs: &Srs, func: &str, length: f64) -> Val<f64> {
    let Some(&unit) = unit else {
        return Ok(Some(length));
    };
    let mut buf = Buf::new();
    if cx.val_str(unit, &mut buf)?.is_none() {
        return Ok(None);
    }
    let mut name = SqlString::default();
    name.copy_converted(buf.as_bytes(), buf.charset(), my_charset_utf8mb4_bin);
    let Some(srs) = srs else {
        let args = [func.into(), name.as_bytes().into()];
        return Err(cx.thd.my_error(ER_GEOMETRY_IN_UNKNOWN_LENGTH_UNIT, &args));
    };
    let is_same = |unit: &str| my_charset_utf8mb4_0900_ai_ci.strnncoll(unit.as_bytes(), name.as_bytes(), false) == 0;
    let Some((_, factor)) = UNITS.iter().find(|(unit, _)| is_same(unit)) else {
        return Err(cx.thd.my_error(ER_UNIT_NOT_FOUND, &[name.as_bytes().into()]));
    };
    let linear_unit = srs.projection.as_ref().map_or(1.0, |p| p.linear_unit);
    let length = length * (linear_unit / factor);
    if length.is_infinite() {
        return Err(out_of_range(cx.thd, "result", func));
    }
    Ok(Some(length))
}

impl EvalContext<'_> {
    /// Two geometries of one reference system, with NULL looked for before either is read.
    pub(crate) fn two_geometries(&mut self, args: &[ItemId], func: &str) -> Val<(Srs, Geometry, Geometry)> {
        let (mut first, mut second) = (Buf::new(), Buf::new());
        if self.geometry_bytes(args[0], &mut first)?.is_none() || self.geometry_bytes(args[1], &mut second)?.is_none() {
            return Ok(None);
        }
        let (srid1, srs, a) = parse_value(self.thd, first.as_bytes(), func, true)?;
        let (srid2, _, b) = parse_value(self.thd, second.as_bytes(), func, true)?;
        if srid1 != srid2 {
            let args = [func.into(), srid1.into(), srid2.into()];
            return Err(self.thd.my_error(ER_GIS_DIFFERENT_SRIDS, &args));
        }
        Ok(Some((srs, a, b)))
    }
}

/// `Item_func_st_area`, `Item_func_st_length`
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncStMeasure {
    Area,
    Length,
}

impl FuncImpl for ItemFuncStMeasure {
    number_func!(
        |f: &Self| match f {
            Self::Area => "st_area",
            Self::Length => "st_length",
        },
        Real,
        [GEOMETRY, TEXT],
        me => {}
    );
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let func = self.func_name();
        let Some((_, srs, geometry)) = cx.parse_geometry(args[0], func, true)? else {
            return Ok(None);
        };
        if let Self::Length = self {
            let Some(length) = geometry.length(Metric::of(srs.as_deref())) else {
                return Ok(None);
            };
            if !length.is_finite() {
                return Err(out_of_range(cx.thd, "Length", func));
            }
            return in_unit(cx, args.get(1), &srs, func, length);
        }
        let Some(area) = geometry.area() else {
            let found = geometry.geometry_type().name();
            let args = ["POLYGON/MULTIPOLYGON".into(), found.into(), func.into()];
            return Err(cx.thd.my_error(ER_UNEXPECTED_GEOMETRY_TYPE, &args));
        };
        if geographic(&srs).is_some() {
            return Err(not_yet(cx.thd, func));
        }
        match area.is_finite() {
            true => Ok(Some(area)),
            false => Err(out_of_range(cx.thd, "Result", func)),
        }
    }
}

/// `Item_func_distance`, `Item_func_st_hausdorff_distance`, `Item_func_st_frechet_distance`
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncDistance {
    Distance,
    Hausdorff,
    Frechet,
}

impl FuncImpl for ItemFuncDistance {
    number_func!(
        |f: &Self| match f {
            Self::Distance => "st_distance",
            Self::Hausdorff => "st_hausdorffdistance",
            Self::Frechet => "st_frechetdistance",
        },
        Real,
        [GEOMETRY, GEOMETRY, TEXT],
        me => {}
    );
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let func = self.func_name();
        let Some((srs, a, b)) = cx.two_geometries(args, func)? else {
            return Ok(None);
        };
        if a.is_empty() || b.is_empty() {
            return Ok(None);
        }
        let metric = Metric::of(srs.as_deref());
        let found = match self {
            Self::Distance => match measure::distance(&a, &b, metric) {
                None => return Err(not_yet(cx.thd, func)),
                found => found,
            },
            Self::Hausdorff => measure::hausdorff_distance(&a, &b, metric),
            Self::Frechet => match (&a, &b) {
                (Geometry::Linestring(a), Geometry::Linestring(b)) => Some(measure::frechet_distance(a, b, metric)),
                _ => None,
            },
        };
        let Some(distance) = found else {
            return Err(not_implemented(cx.thd, func, &srs, &[&a, &b]));
        };
        if !distance.is_finite() {
            return Err(match self {
                Self::Distance => invalid_data(cx.thd, func),
                Self::Hausdorff => out_of_range(cx.thd, "Hausdorff_distance", func),
                Self::Frechet => out_of_range(cx.thd, "FrechetDistance", func),
            });
        }
        in_unit(cx, args.get(2), &srs, func, distance)
    }
}

/// `Item_func_st_distance_sphere`
#[derive(Clone)]
pub struct ItemFuncStDistanceSphere;

impl FuncImpl for ItemFuncStDistanceSphere {
    number_func!(|_: &Self| "st_distance_sphere", Real, [GEOMETRY, GEOMETRY, REAL], me => {});
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let func = self.func_name();
        let Some((srs, a, b)) = cx.two_geometries(args, func)? else {
            return Ok(None);
        };
        let mut radius = 6370986.0;
        if let Some(srs) = &srs {
            let (major, minor) = (srs.semi_major_axis, srs.semi_minor_axis());
            radius = if major == minor {
                major
            } else {
                (2.0 * major + minor) / 3.0
            };
        }
        if let Some(&given) = args.get(2) {
            let Some(given) = cx.val_real(given)? else {
                return Ok(None);
            };
            if given <= 0.0 {
                return Err(cx.thd.my_error(ER_NONPOSITIVE_RADIUS, &[func.into()]));
            }
            radius = given;
        }
        if srs.as_ref().is_some_and(|srs| !srs.is_geographic) {
            let names = [a.geometry_type().name(), b.geometry_type().name()].join(", ");
            let args = [func.into(), (&names).into()];
            return Err(cx.thd.my_error(ER_NOT_IMPLEMENTED_FOR_PROJECTED_SRS, &args));
        }
        let points = |g: &Geometry| match g {
            Geometry::Point(p) => Some(vec![*p]),
            Geometry::Multipoint(points) => Some(points.clone()),
            _ => None,
        };
        let (Some(mut first), Some(mut second)) = (points(&a), points(&b)) else {
            return Err(not_implemented(cx.thd, func, &srs, &[&a, &b]));
        };
        if srs.is_none() {
            // `reinterpret_as_degrees`
            for p in first.iter_mut().chain(&mut second) {
                if p.x <= -180.0 || p.x > 180.0 {
                    return Err(range_error(cx.thd, ER_LONGITUDE_OUT_OF_RANGE, func, p.x, -180.0, 180.0));
                }
                if !(-90.0..=90.0).contains(&p.y) {
                    return Err(range_error(cx.thd, ER_LATITUDE_OUT_OF_RANGE, func, p.y, -90.0, 90.0));
                }
                let radians = |v: f64| v * std::f64::consts::PI / 180.0;
                *p = Point::new(radians(p.x), radians(p.y));
            }
        }
        let distance = measure::distance_sphere(&first, &second, radius);
        match distance.is_infinite() {
            true => Err(cx
                .thd
                .my_error(ER_STD_OVERFLOW_ERROR, &["INFINITY".into(), func.into()])),
            false => Ok(Some(distance)),
        }
    }
}

/// `Item_func_centroid`, `Item_func_convex_hull`
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncOfPlane {
    Centroid,
    ConvexHull,
}

impl FuncImpl for ItemFuncOfPlane {
    geometry_func!(
        |f: &Self| match f {
            Self::Centroid => "st_centroid",
            Self::ConvexHull => "st_convexhull",
        },
        [GEOMETRY]
    );
    fn geometry_type(&self) -> handler::GeometryType {
        match self {
            Self::Centroid => handler::GeometryType::Point,
            Self::ConvexHull => handler::GeometryType::Geometry,
        }
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let Some((srid, mut geometry)) = cx.construct_cartesian(args[0], func)? else {
            return Ok(None);
        };
        geometry.correct();
        let found = match self {
            Self::Centroid => geometry.centroid().map(Geometry::Point),
            Self::ConvexHull => geometry.convex_hull(),
        };
        if found.as_ref().is_some_and(|g| !g.is_finite()) {
            return Err(invalid_data(cx.thd, func));
        }
        Ok(found.map(|g| put_value(srid, &g, out)))
    }
}

/// `Item_func_st_simplify`
#[derive(Clone)]
pub struct ItemFuncStSimplify;

impl FuncImpl for ItemFuncStSimplify {
    geometry_func!(|_: &Self| "st_simplify", [GEOMETRY, REAL]);
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut buf = Buf::new();
        if cx.geometry_bytes(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let Some(max_distance) = cx.val_real(args[1])? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        let (srid, srs, geometry) = parse_value(cx.thd, buf.as_bytes(), func, true)?;
        if max_distance <= 0.0 || max_distance.is_nan() {
            return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &[func.into()]));
        }
        if geographic(&srs).is_some() {
            let types = format!("{}, ...", geometry.geometry_type().name());
            let args = [func.into(), (&types).into()];
            return Err(cx.thd.my_error(ER_NOT_IMPLEMENTED_FOR_GEOGRAPHIC_SRS, &args));
        }
        let simple = while_wanted(cx.thd, || geometry.simplify(max_distance))?.filter(|g| !g.is_empty());
        Ok(simple.map(|g| write_geometry(srid, &srs, g, out)))
    }
}

/// `Item_func_lineinterpolate` and its subclasses
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncLineinterpolate {
    Point,
    Points,
    AtDistance,
}

impl FuncImpl for ItemFuncLineinterpolate {
    geometry_func!(
        |f: &Self| match f {
            Self::Point => "st_lineinterpolatepoint",
            Self::Points => "st_lineinterpolatepoints",
            Self::AtDistance => "st_pointatdistance",
        },
        [GEOMETRY, REAL]
    );
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut buf = Buf::new();
        if cx.geometry_bytes(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let Some(distance) = cx.val_real(args[1])? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        let (srid, srs, geometry) = parse_value(cx.thd, buf.as_bytes(), func, true)?;
        let Geometry::Linestring(line) = &geometry else {
            let args = ["LINESTRING".into(), geometry.geometry_type().name().into(), func.into()];
            return Err(cx.thd.my_error(ER_UNEXPECTED_GEOMETRY_TYPE, &args));
        };
        if geographic(&srs).is_some() {
            return Err(not_yet(cx.thd, func));
        }
        let length = geometry.length(Metric::Cartesian).unwrap_or(0.0);
        let distance = if let Self::AtDistance = self {
            distance
        } else {
            distance * length
        };
        if distance < 0.0 || distance > length {
            return Err(out_of_range(cx.thd, "Distance", func));
        }
        let several = matches!(self, Self::Points);
        let points = measure::line_interpolate(line, distance, several);
        let found = if several {
            Geometry::Multipoint(points)
        } else {
            Geometry::Point(points[0])
        };
        write_geometry(srid, &srs, found, out);
        Ok(Some(()))
    }
}

/// `Item_func_make_envelope`
#[derive(Clone)]
pub struct ItemFuncMakeEnvelope;

impl FuncImpl for ItemFuncMakeEnvelope {
    geometry_func!(|_: &Self| "st_makeenvelope", [GEOMETRY]);
    fn geometry_type(&self) -> handler::GeometryType {
        handler::GeometryType::Polygon
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let (mut first, mut second) = (Buf::new(), Buf::new());
        if cx.geometry_bytes(args[0], &mut first)?.is_none() || cx.geometry_bytes(args[1], &mut second)?.is_none() {
            return Ok(None);
        }
        let (srid, a) = stored_geometry(cx.thd, first.as_bytes(), func)?;
        let (other, b) = stored_geometry(cx.thd, second.as_bytes(), func)?;
        if srid != other {
            let args = [func.into(), srid.into(), other.into()];
            return Err(cx.thd.my_error(ER_GIS_DIFFERENT_SRIDS, &args));
        }
        let srs = defined_srs(cx.thd, srid)?;
        if geographic(&srs).is_some() {
            return Err(not_implemented(cx.thd, func, &srs, &[&a, &b]));
        }
        let (Geometry::Point(p), Geometry::Point(q)) = (a, b) else {
            return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &[func.into()]));
        };
        if !p.is_finite() || !q.is_finite() {
            return Err(invalid_data(cx.thd, func));
        }
        let mut mbr = Mbr::default();
        mbr.add(p);
        mbr.add(q);
        // MySQL writes system 0 whatever the points have.
        Ok(mbr.to_geometry().map(|g| put_value(0, &g, out)))
    }
}

/// `Item_func_spatial_relation`: the relations of the rectangles around two geometries, and those of the geometries themselves.
/// Not yet: on the globe those of anything but points.
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncSpatialRelation {
    MbrContains,
    MbrCoveredby,
    MbrCovers,
    MbrDisjoint,
    MbrEquals,
    MbrIntersects,
    MbrOverlaps,
    MbrTouches,
    MbrWithin,
    Intersects,
    Disjoint,
    Contains,
    Within,
    Equals,
    Touches,
    Crosses,
    Overlaps,
}

impl FuncImpl for ItemFuncSpatialRelation {
    number_func!(
        |f: &Self| match f {
            Self::MbrContains => "mbrcontains",
            Self::MbrCoveredby => "mbrcoveredby",
            Self::MbrCovers => "mbrcovers",
            Self::MbrDisjoint => "mbrdisjoint",
            Self::MbrEquals => "mbrequals",
            Self::MbrIntersects => "mbrintersects",
            Self::MbrOverlaps => "mbroverlaps",
            Self::MbrTouches => "mbrtouches",
            Self::MbrWithin => "mbrwithin",
            Self::Intersects => "st_intersects",
            Self::Disjoint => "st_disjoint",
            Self::Contains => "st_contains",
            Self::Within => "st_within",
            Self::Equals => "st_equals",
            Self::Touches => "st_touches",
            Self::Crosses => "st_crosses",
            Self::Overlaps => "st_overlaps",
        },
        Int,
        [GEOMETRY],
        me => {}
    );
    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_bool();
    }
    fn is_bool_func(&self) -> bool {
        true
    }
    fn functype(&self) -> Functype {
        match self {
            Self::MbrContains | Self::Contains => Functype::SpContains,
            Self::MbrCoveredby => Functype::SpCoveredby,
            Self::MbrCovers => Functype::SpCovers,
            Self::MbrDisjoint | Self::Disjoint => Functype::SpDisjoint,
            Self::MbrEquals | Self::Equals => Functype::SpEquals,
            Self::MbrIntersects | Self::Intersects => Functype::SpIntersects,
            Self::MbrOverlaps | Self::Overlaps => Functype::SpOverlaps,
            Self::MbrTouches | Self::Touches => Functype::SpTouches,
            Self::MbrWithin | Self::Within => Functype::SpWithin,
            Self::Crosses => Functype::SpCrosses,
        }
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let func = self.func_name();
        let Some((srs, a, b)) = cx.two_geometries(args, func)? else {
            return Ok(None);
        };
        if a.is_empty() || b.is_empty() {
            let is_equal = matches!(self, Self::Equals | Self::MbrEquals);
            return Ok(is_equal.then_some((a.is_empty() && b.is_empty()).into()));
        }
        check_plane(cx.thd, func, &srs, &[&a, &b])?;
        let found = match self {
            Self::Contains => Some(relation(Relation::Within, &b, &a)),
            Self::Within => Some(relation(Relation::Within, &a, &b)),
            Self::Equals => Some(relation(Relation::Equals, &a, &b)),
            Self::Touches => Some(relation(Relation::Touches, &a, &b)),
            Self::Crosses => Some(relation(Relation::Crosses, &a, &b)),
            Self::Overlaps => Some(relation(Relation::Overlaps, &a, &b)),
            _ => None,
        };
        if let Some(found) = found {
            let found = found.map_err(|_| invalid_data(cx.thd, func))?;
            return Ok(found.map(i64::from));
        }
        let (first, second) = (a.mbr(), b.mbr());
        let holds = match self {
            Self::MbrContains => second.is_within(&first),
            Self::MbrWithin => first.is_within(&second),
            Self::MbrCovers => second.is_covered_by(&first),
            Self::MbrCoveredby => first.is_covered_by(&second),
            Self::MbrEquals => first.is_covered_by(&second) && second.is_covered_by(&first),
            Self::MbrIntersects => first.intersects(&second),
            Self::MbrDisjoint => !first.intersects(&second),
            Self::MbrOverlaps => first.overlaps(&second),
            Self::MbrTouches => first.touches(&second),
            Self::Intersects => measure::intersects(&a, &b),
            _ => !measure::intersects(&a, &b),
        };
        Ok(Some(holds.into()))
    }
}

/// The function of a name without its prefix `st_`
pub fn make(kind: &str) -> Option<Box<dyn FuncImpl>> {
    use ItemFuncSpatialRelation::*;
    Some(match kind {
        "mbrcontains" => Box::new(MbrContains),
        "mbrcoveredby" => Box::new(MbrCoveredby),
        "mbrcovers" => Box::new(MbrCovers),
        "mbrdisjoint" => Box::new(MbrDisjoint),
        "mbrequals" => Box::new(MbrEquals),
        "mbrintersects" => Box::new(MbrIntersects),
        "mbroverlaps" => Box::new(MbrOverlaps),
        "mbrtouches" => Box::new(MbrTouches),
        "mbrwithin" => Box::new(MbrWithin),
        "intersects" => Box::new(Intersects),
        "disjoint" => Box::new(Disjoint),
        "contains" => Box::new(Contains),
        "within" => Box::new(Within),
        "equals" => Box::new(Equals),
        "touches" => Box::new(Touches),
        "crosses" => Box::new(Crosses),
        "overlaps" => Box::new(Overlaps),
        "union" => Box::new(ItemFuncSetOperation(SetOperation::Union)),
        "intersection" => Box::new(ItemFuncSetOperation(SetOperation::Intersection)),
        "difference" => Box::new(ItemFuncSetOperation(SetOperation::Difference)),
        "symdifference" => Box::new(ItemFuncSetOperation(SetOperation::SymDifference)),
        "buffer" => Box::new(ItemFuncStBuffer),
        "buffer_strategy" => Box::new(ItemFuncBufferStrategy),
        "isvalid" => Box::new(ItemFuncIsvalid::Valid),
        "issimple" => Box::new(ItemFuncIsvalid::Simple),
        "validate" => Box::new(ItemFuncValidate),
        "asgeojson" => Box::new(ItemFuncAsGeojson),
        "geomfromgeojson" => Box::new(crate::item_geofunc_geojson::ItemFuncGeomfromgeojson),
        "area" => Box::new(ItemFuncStMeasure::Area),
        "length" => Box::new(ItemFuncStMeasure::Length),
        "distance" => Box::new(ItemFuncDistance::Distance),
        "hausdorffdistance" => Box::new(ItemFuncDistance::Hausdorff),
        "frechetdistance" => Box::new(ItemFuncDistance::Frechet),
        "distance_sphere" => Box::new(ItemFuncStDistanceSphere),
        "centroid" => Box::new(ItemFuncOfPlane::Centroid),
        "convexhull" => Box::new(ItemFuncOfPlane::ConvexHull),
        "simplify" => Box::new(ItemFuncStSimplify),
        "lineinterpolatepoint" => Box::new(ItemFuncLineinterpolate::Point),
        "lineinterpolatepoints" => Box::new(ItemFuncLineinterpolate::Points),
        "pointatdistance" => Box::new(ItemFuncLineinterpolate::AtDistance),
        "makeenvelope" => Box::new(ItemFuncMakeEnvelope),
        _ => return None,
    })
}
