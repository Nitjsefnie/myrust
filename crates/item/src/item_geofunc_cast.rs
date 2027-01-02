// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc (Item_typecast_geometry, Item_func_as_geojson, Item_func_isvalid and the like).

//! Casts between the types of geometries, geometries as JSON, and whether they are as they should be.

use crate::item_geofunc::*;
use crate::item_geofunc_measure::{check_plane, not_implemented};
use crate::*;
use errors::*;
use gis::cast::CastError;
use gis::wkb::{self, Reading};
use gis::{Geometry, GeometryType, Mbr, Point, Ring};
use handler::FieldType;
use json::{JsonDom, JsonObject, JsonWrapper};
use session::{Reported, Thd};
use strings::SqlString;

/// `Item_typecast_geometry`
#[derive(Clone)]
pub struct ItemTypecastGeometry(pub GeometryType);

impl FuncImpl for ItemTypecastGeometry {
    geometry_func!(
        |f: &Self| match f.0 {
            GeometryType::Point => "cast_as_point",
            GeometryType::Linestring => "cast_as_linestring",
            GeometryType::Polygon => "cast_as_polygon",
            GeometryType::Multipoint => "cast_as_multipoint",
            GeometryType::Multilinestring => "cast_as_multilinestring",
            GeometryType::Multipolygon => "cast_as_multipolygon",
            GeometryType::Geometrycollection => "cast_as_geometrycollection",
        },
        [GEOMETRY]
    );
    fn geometry_type(&self) -> handler::GeometryType {
        use handler::GeometryType::*;
        match self.0 {
            GeometryType::Point => Point,
            GeometryType::Linestring => Linestring,
            GeometryType::Polygon => Polygon,
            GeometryType::Multipoint => Multipoint,
            GeometryType::Multilinestring => Multilinestring,
            GeometryType::Multipolygon => Multipolygon,
            GeometryType::Geometrycollection => Geometrycollection,
        }
    }
    fn print(&self, p: &mut Printer, _: &ItemBase, args: &[ItemId]) {
        p.text("cast(");
        p.item(args[0]);
        p.text(" as ");
        p.text(self.func_name().trim_start_matches("cast_as_"));
        p.text(")");
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some((srid, srs, geometry)) = cx.parse_geometry(args[0], self.func_name(), true)? else {
            return Ok(None);
        };
        let to = match self.0 {
            GeometryType::Geometrycollection => "GEOMETRYCOLLECTION",
            to => to.name(),
        };
        match geometry.cast(self.0) {
            Ok(geometry) => {
                write_geometry(srid, &srs, geometry, out);
                Ok(Some(()))
            }
            Err(error) => {
                let (code, from) = match error {
                    CastError::Invalid(from) => (ER_INVALID_CAST_TO_GEOMETRY, from),
                    CastError::Direction(from) => (ER_INVALID_CAST_POLYGON_RING_DIRECTION, from),
                };
                Err(cx.thd.my_error(code, &[from.name().into(), to.into()]))
            }
        }
    }
}

/// `ST_IsValid`, `ST_IsSimple`
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncIsvalid {
    Valid,
    Simple,
}

impl FuncImpl for ItemFuncIsvalid {
    number_func!(
        |f: &Self| match f {
            Self::Valid => "st_isvalid",
            Self::Simple => "st_issimple",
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
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let func = self.func_name();
        let Some((_, srs, geometry)) = cx.parse_geometry(args[0], func, true)? else {
            return Ok(None);
        };
        check_plane(cx.thd, func, &srs, &[&geometry])?;
        let is_good = match self {
            Self::Valid => geometry.is_valid(),
            Self::Simple => geometry
                .is_simple()
                .map_err(|_| not_implemented(cx.thd, func, &srs, &[&geometry]))?,
        };
        Ok(Some(is_good.into()))
    }
}

/// `Item_func_validate`: the geometry if it is valid, else NULL.
#[derive(Clone)]
pub struct ItemFuncValidate;

impl FuncImpl for ItemFuncValidate {
    geometry_func!(|_: &Self| "st_validate", [GEOMETRY]);
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        if cx.geometry_bytes(args[0], out)?.is_none() {
            return Ok(None);
        }
        let (_, srs, geometry) = parse_value(cx.thd, out.as_bytes(), func, true)?;
        check_plane(cx.thd, func, &srs, &[&geometry])?;
        Ok(geometry.is_valid().then_some(()))
    }
}

/// `Item_func_as_geojson`
#[derive(Clone)]
pub struct ItemFuncAsGeojson;

/// What is to be written of a geometry
struct Style {
    max_decimal_digits: i64,
    bounding_box: bool,
    crs: Option<String>,
}

fn text(s: &str) -> JsonDom {
    JsonDom::String(s.as_bytes().into())
}

impl Style {
    fn coordinates(&self, p: &Point, mbr: &mut Mbr) -> JsonDom {
        let round = |v| item_func::my_double_round(v, self.max_decimal_digits, true, false);
        let p = Point::new(round(p.x), round(p.y));
        mbr.add(p);
        JsonDom::Array(vec![JsonDom::Double(p.x), JsonDom::Double(p.y)])
    }

    fn points(&self, points: &[Point], mbr: &mut Mbr) -> JsonDom {
        JsonDom::Array(points.iter().map(|p| self.coordinates(p, mbr)).collect())
    }

    fn lines(&self, lines: &[Ring], mbr: &mut Mbr) -> JsonDom {
        JsonDom::Array(lines.iter().map(|l| self.points(l, mbr)).collect())
    }

    fn geometry(&self, geometry: &Geometry, mbr: &mut Mbr, is_root: bool) -> JsonDom {
        let mut object = JsonObject::default();
        let (name, value) = match geometry {
            Geometry::Point(p) => ("Point", self.coordinates(p, mbr)),
            Geometry::Linestring(points) => ("LineString", self.points(points, mbr)),
            Geometry::Polygon(rings) => ("Polygon", self.lines(rings, mbr)),
            Geometry::Multipoint(points) => ("MultiPoint", self.points(points, mbr)),
            Geometry::Multilinestring(lines) => ("MultiLineString", self.lines(lines, mbr)),
            Geometry::Multipolygon(polygons) => {
                let polygons = polygons.iter().map(|p| self.lines(p, mbr)).collect();
                ("MultiPolygon", JsonDom::Array(polygons))
            }
            Geometry::Collection(parts) => {
                let parts = parts.iter().map(|part| {
                    let mut of_part = Mbr::default();
                    let json = self.geometry(part, &mut of_part, false);
                    mbr.join(&of_part);
                    json
                });
                ("GeometryCollection", JsonDom::Array(parts.collect()))
            }
        };
        object.add(*b"type", text(name));
        let is_collection = matches!(geometry, Geometry::Collection(_));
        object.add(
            if is_collection {
                &b"geometries"[..]
            } else {
                b"coordinates"
            },
            value,
        );
        if let Some(crs) = self.crs.as_ref().filter(|_| is_root) {
            let mut properties = JsonObject::default();
            properties.add(*b"name", text(crs));
            let mut named = JsonObject::default();
            named.add(*b"type", text("name"));
            named.add(*b"properties", JsonDom::Object(properties));
            object.add(*b"crs", JsonDom::Object(named));
        }
        let has_parts = !matches!(geometry, Geometry::Collection(parts) if parts.is_empty());
        if self.bounding_box && has_parts {
            let corners = [mbr.xmin, mbr.ymin, mbr.xmax, mbr.ymax];
            object.add(
                *b"bbox",
                JsonDom::Array(corners.into_iter().map(JsonDom::Double).collect()),
            );
        }
        JsonDom::Object(object)
    }
}

impl ItemFuncAsGeojson {
    /// An argument between 0 and `most`
    fn number(&self, cx: &mut EvalContext, arg: ItemId, what: &str, most: i64) -> Val<i64> {
        let Some(value) = cx.val_int(arg)? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        if (0..=most).contains(&value) {
            return Ok(Some(value));
        }
        let shown = match cx.items[arg].base.unsigned_flag {
            true => (value as u64).to_string(),
            false => value.to_string(),
        };
        let args = [what.into(), (&shown).into(), self.func_name().into()];
        Err(cx.thd.my_error(ER_WRONG_VALUE_FOR_TYPE, &args))
    }
}

impl FuncImpl for ItemFuncAsGeojson {
    fn func_name(&self) -> &'static str {
        "st_asgeojson"
    }
    fn base(&self) -> Base {
        Base::Json
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        let wrong = |cx: &mut ResolveContext, what: &str| {
            let args = [what.into(), "st_asgeojson".into()];
            Err(cx.thd.my_error(ER_INCORRECT_TYPE, &args))
        };
        cx.param_type_is_default(&args[..1], GEOMETRY)?;
        if !is_geometry_type(cx, args[0]) {
            return wrong(cx, "geometry");
        }
        for (i, what) in [(1, "max decimal digits"), (2, "options")] {
            let Some(&arg) = args.get(i) else { break };
            cx.param_type_is_default(&[arg], FieldType::Longlong)?;
            if !is_valid_integer(cx, arg) {
                return wrong(cx, what);
            }
        }
        Ok(())
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _: &ItemBase,
        args: &[ItemId],
        _: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        let (mut digits, mut options) = (i32::MAX.into(), 0);
        if let Some(&arg) = args.get(1) {
            let Some(value) = self.number(cx, arg, "max decimal digits", i32::MAX.into())? else {
                return Ok(None);
            };
            digits = value;
        }
        if let Some(&arg) = args.get(2) {
            let Some(value) = self.number(cx, arg, "options", 7)? else {
                return Ok(None);
            };
            options = value;
        }
        let mut buf = Buf::new();
        if cx.geometry_bytes(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        geometry_to_json(cx.thd, buf.as_bytes(), self.func_name(), digits, options).map(Some)
    }
}

/// `geometry_to_json`. `options`: 1 adds the rectangle around it, 2 the short and 4 the long name of its reference system.
pub(crate) fn geometry_to_json(
    thd: &mut Thd,
    value: &[u8],
    func: &str,
    max_decimal_digits: i64,
    options: i64,
) -> Result<JsonWrapper<'static>, Reported> {
    let Some((srid, geometry)) = wkb::from_value(value, Reading::Stored) else {
        return Err(invalid_data(thd, func));
    };
    if nesting(&geometry) > json::JSON_DOCUMENT_MAX_DEPTH {
        return Err(thd.my_error(ER_JSON_DOCUMENT_TOO_DEEP, &[]));
    }
    let authority = if srid == 0 { "MySQL" } else { "EPSG" };
    let crs = match options {
        o if o & 4 != 0 => Some(format!("urn:ogc:def:crs:{authority}::{srid}")),
        o if o & 2 != 0 => Some(format!("{authority}:{srid}")),
        _ => None,
    };
    let style = Style {
        max_decimal_digits,
        bounding_box: options & 1 != 0,
        crs,
    };
    Ok(style.geometry(&geometry, &mut Mbr::default(), true).into())
}

/// How many geometries stand in one another.
fn nesting(geometry: &Geometry) -> usize {
    match geometry {
        Geometry::Collection(parts) => 1 + parts.iter().map(nesting).max().unwrap_or(0),
        _ => 1,
    }
}
