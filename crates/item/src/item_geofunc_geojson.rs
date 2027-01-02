// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc (Item_func_geomfromgeojson).

//! `ST_GeomFromGeoJSON`: a geometry from a JSON document.

use crate::item_geofunc::*;
use crate::*;
use errors::*;
use gis::{Geometry, Point, Ring, Srid};
use handler::FieldType;
use json::{JsonDom, JsonObject};
use session::Reported;
use std::f64::consts::{FRAC_PI_2, PI};
use strings::SqlString;

const FUNC: &str = "st_geomfromgeojson";

/// `Item_func_geomfromgeojson`
#[derive(Clone)]
pub struct ItemFuncGeomfromgeojson;

/// Why there is no geometry
enum Nothing {
    Error(Reported),
    /// `rollback`: a feature whose geometry is null
    Null,
}

impl From<Reported> for Nothing {
    fn from(reported: Reported) -> Nothing {
        Nothing::Error(reported)
    }
}

type Parsed<T> = Result<T, Nothing>;

struct Reader<'a, 'b> {
    cx: &'a mut EvalContext<'b>,
    /// More than two coordinates are an error.
    only_two: bool,
    user_srid: Option<Srid>,
    /// `m_srid_found_in_document`
    srid: Option<Srid>,
    toplevel: bool,
    longitudes: (f64, f64),
    latitudes: (f64, f64),
}

/// `my_find_member_ncase`
fn member<'a>(object: &'a JsonObject, name: &str) -> Option<&'a JsonDom> {
    let mut all = object.iter();
    all.find(|(key, _)| key.eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, value)| value)
}

impl Reader<'_, '_> {
    fn unspecified<T>(&mut self) -> Parsed<T> {
        Err(self
            .cx
            .thd
            .my_error(ER_INVALID_GEOJSON_UNSPECIFIED, &[FUNC.into()])
            .into())
    }

    fn wrong_type<T>(&mut self, name: &str, wanted: &str) -> Parsed<T> {
        let args = [FUNC.into(), name.into(), wanted.into()];
        Err(self.cx.thd.my_error(ER_INVALID_GEOJSON_WRONG_TYPE, &args).into())
    }

    fn needed<'j>(&mut self, object: &'j JsonObject, name: &str) -> Parsed<&'j JsonDom> {
        match member(object, name) {
            Some(value) => Ok(value),
            None => {
                let args = [FUNC.into(), name.into()];
                Err(self.cx.thd.my_error(ER_INVALID_GEOJSON_MISSING_MEMBER, &args).into())
            }
        }
    }

    fn text<'j>(&mut self, object: &'j JsonObject, name: &str) -> Parsed<&'j [u8]> {
        match self.needed(object, name)? {
            JsonDom::String(s) => Ok(s),
            _ => self.wrong_type(name, "string"),
        }
    }

    fn array<'j>(&mut self, object: &'j JsonObject, name: &str) -> Parsed<&'j [JsonDom]> {
        match self.needed(object, name)? {
            JsonDom::Array(array) => Ok(array),
            _ => self.wrong_type(name, "array"),
        }
    }

    /// `parse_crs_object`
    fn crs(&mut self, crs: &JsonObject) -> Parsed<()> {
        if self.user_srid.is_some() {
            return Ok(());
        }
        let kind = self.text(crs, "type")?;
        let JsonDom::Object(properties) = self.needed(crs, "properties")? else {
            return self.wrong_type("properties", "object");
        };
        if !kind.eq_ignore_ascii_case(b"name") {
            return self.unspecified();
        }
        let name = self.text(properties, "name")?;
        let srid = if name.eq_ignore_ascii_case(b"urn:ogc:def:crs:OGC:1.3:CRS84") {
            4326
        } else {
            let prefixes = [
                ("EPSG:", false),
                ("urn:ogc:def:crs:EPSG::", false),
                ("MySQL:", true),
                ("urn:ogc:def:crs:MySQL::", true),
            ];
            let found = prefixes.into_iter().find_map(|(prefix, is_mysql)| {
                let (head, number) = name.split_at_checked(prefix.len())?;
                head.eq_ignore_ascii_case(prefix.as_bytes())
                    .then_some((number, is_mysql))
            });
            let number = found.and_then(|(number, is_mysql)| {
                let number = std::str::from_utf8(number.trim_ascii_start()).ok()?;
                let number: Srid = if number.is_empty() { 0 } else { number.parse().ok()? };
                ((number == 0) == is_mysql).then_some(number)
            });
            match number {
                Some(number) => number,
                None => return self.unspecified(),
            }
        };
        if self.srid.is_some_and(|known| known > 0 && known != srid) {
            return self.unspecified();
        }
        self.srid = Some(srid);
        Ok(())
    }

    fn set_ranges(&mut self) -> Parsed<()> {
        let all = (f64::NEG_INFINITY, f64::INFINITY);
        (self.longitudes, self.latitudes) = match self.user_srid.or(self.srid) {
            None => ((-180.0, 180.0), (-90.0, 90.0)),
            Some(srid) => match geographic(&defined_srs(self.cx.thd, srid)?) {
                None => (all, all),
                Some(srs) => (
                    (srs.from_radians(-PI), srs.from_radians(PI)),
                    (srs.from_radians(-FRAC_PI_2), srs.from_radians(FRAC_PI_2)),
                ),
            },
        };
        Ok(())
    }

    /// `get_positions`
    fn position(&mut self, coordinates: &JsonDom) -> Parsed<Point> {
        let JsonDom::Array(coordinates) = coordinates else {
            return self.unspecified();
        };
        if coordinates.len() < 2 {
            return self.unspecified();
        }
        if self.only_two && coordinates.len() > 2 {
            let args = [FUNC.into(), coordinates.len().into(), 2.into()];
            return Err(self.cx.thd.my_error(ER_DIMENSION_UNSUPPORTED, &args).into());
        }
        let mut xy = [0.0; 2];
        for (i, coordinate) in coordinates.iter().enumerate() {
            let value = match coordinate {
                JsonDom::Int(v) => *v as f64,
                JsonDom::Uint(v) => *v as f64,
                JsonDom::Double(v) => *v,
                JsonDom::Decimal(v) => mysys::my_decimal::my_decimal2double(v),
                _ => return self.wrong_type("array coordinate", "number"),
            };
            let (code, (low, high), is_good) = match i {
                0 => {
                    let (low, high) = self.longitudes;
                    (ER_LONGITUDE_OUT_OF_RANGE, (low, high), low < value && value <= high)
                }
                1 => {
                    let (low, high) = self.latitudes;
                    (ER_LATITUDE_OUT_OF_RANGE, (low, high), (low..=high).contains(&value))
                }
                _ => continue,
            };
            if !is_good {
                return Err(range_error(self.cx.thd, code, FUNC, value, low, high).into());
            }
            xy[i] = value;
        }
        Ok(Point::new(xy[0], xy[1]))
    }

    /// At least so many of what `one` reads
    fn list<T>(&mut self, array: &JsonDom, least: usize, one: fn(&mut Self, &JsonDom) -> Parsed<T>) -> Parsed<Vec<T>> {
        let JsonDom::Array(array) = array else {
            return self.unspecified();
        };
        if array.len() < least {
            return self.unspecified();
        }
        array.iter().map(|item| one(self, item)).collect()
    }

    fn line(&mut self, line: &JsonDom) -> Parsed<Ring> {
        self.list(line, 2, Self::position)
    }

    fn ring(&mut self, ring: &JsonDom) -> Parsed<Ring> {
        let ring = self.list(ring, 4, Self::position)?;
        if ring.first() != ring.last() {
            return self.unspecified();
        }
        Ok(ring)
    }

    fn polygon(&mut self, rings: &JsonDom) -> Parsed<Vec<Ring>> {
        self.list(rings, 1, Self::ring)
    }

    fn collection(&mut self, parts: &[JsonDom], of_features: bool) -> Parsed<Geometry> {
        let mut geometries = Vec::with_capacity(parts.len());
        for part in parts {
            let JsonDom::Object(part) = part else {
                return self.wrong_type("geometries", "object array");
            };
            match self.object(part, of_features) {
                Ok(geometry) => geometries.push(geometry),
                Err(Nothing::Null) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Geometry::Collection(geometries))
    }

    /// `parse_object`. `in_features`: it is an element of a collection of features.
    fn object(&mut self, object: &JsonObject, in_features: bool) -> Parsed<Geometry> {
        let kind = self.text(object, "type")?;
        match member(object, "crs") {
            None | Some(JsonDom::Null) => {}
            Some(JsonDom::Object(crs)) => {
                self.crs(crs)?;
                if !self.toplevel && self.srid != Some(self.user_srid.unwrap_or(4326)) {
                    let code = ER_INVALID_GEOJSON_CRS_NOT_TOP_LEVEL;
                    return Err(self.cx.thd.my_error(code, &[FUNC.into()]).into());
                }
            }
            Some(_) => return self.wrong_type("crs", "object"),
        }
        self.toplevel = false;
        self.set_ranges()?;
        match kind {
            b"Feature" => {
                let geometry = match self.needed(object, "geometry")? {
                    JsonDom::Object(geometry) => Some(geometry),
                    JsonDom::Null => None,
                    _ => return self.wrong_type("geometry", "object"),
                };
                match self.needed(object, "properties")? {
                    JsonDom::Object(_) | JsonDom::Null => {}
                    _ => return self.wrong_type("properties", "object"),
                }
                match geometry {
                    Some(geometry) => self.object(geometry, false),
                    None => Err(Nothing::Null),
                }
            }
            b"FeatureCollection" => {
                if in_features {
                    return self.unspecified();
                }
                let features = self.array(object, "features")?;
                self.collection(features, true)
            }
            b"GeometryCollection" => {
                let parts = self.array(object, "geometries")?;
                self.collection(parts, false)
            }
            b"Point" | b"LineString" | b"Polygon" | b"MultiPoint" | b"MultiLineString" | b"MultiPolygon" => {
                self.array(object, "coordinates")?;
                let coordinates = self.needed(object, "coordinates")?;
                Ok(match kind {
                    b"Point" => Geometry::Point(self.position(coordinates)?),
                    b"LineString" => Geometry::Linestring(self.line(coordinates)?),
                    b"Polygon" => Geometry::Polygon(self.polygon(coordinates)?),
                    b"MultiPoint" => Geometry::Multipoint(self.list(coordinates, 1, Self::position)?),
                    b"MultiLineString" => Geometry::Multilinestring(self.list(coordinates, 1, Self::line)?),
                    _ => Geometry::Multipolygon(self.list(coordinates, 1, Self::polygon)?),
                })
            }
            _ => self.unspecified(),
        }
    }
}

impl FuncImpl for ItemFuncGeomfromgeojson {
    fn func_name(&self) -> &'static str {
        FUNC
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        set_geometry_type(me);
        for (i, what) in [(2, "SRID"), (1, "options")] {
            let Some(&arg) = args.get(i) else { continue };
            cx.param_type_is_default(&[arg], FieldType::Longlong)?;
            if !is_valid_integer(cx, arg) {
                return Err(cx.thd.my_error(ER_INCORRECT_TYPE, &[what.into(), FUNC.into()]));
            }
        }
        cx.param_type_is_default(&args[..1], FieldType::Json)?;
        let t = cx.base(args[0]).data_type;
        let is_text = t != FieldType::String && is_text(t) && !is_binary(cx, args[0]);
        match is_text || matches!(t, FieldType::Json | FieldType::Null) {
            true => Ok(()),
            false => Err(cx.thd.my_error(ER_INCORRECT_TYPE, &["geojson".into(), FUNC.into()])),
        }
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut option = 1;
        if let Some(&arg) = args.get(1) {
            let Some(value) = cx.val_int(arg)? else {
                return Ok(None);
            };
            if !(1..=4).contains(&value) {
                let shown = match cx.items[arg].base.unsigned_flag {
                    true => (value as u64).to_string(),
                    false => value.to_string(),
                };
                let args = ["option".into(), (&shown).into(), FUNC.into()];
                return Err(cx.thd.my_error(ER_WRONG_VALUE_FOR_TYPE, &args));
            }
            option = value;
        }
        let mut user_srid = None;
        if let Some(&arg) = args.get(2) {
            let Some(srid) = cx.srid_arg(arg, FUNC)? else {
                return Ok(None);
            };
            defined_srs(cx.thd, srid)?;
            user_srid = Some(srid);
        }
        let mut buf = Buf::new();
        let Some(document) = cx.get_json_wrapper(args, 0, FUNC, &mut buf)? else {
            return Ok(None);
        };
        let object = match document.into_dom() {
            Some(JsonDom::Null) => return Ok(None),
            Some(JsonDom::Object(object)) => object,
            _ => return Err(cx.thd.my_error(ER_INVALID_GEOJSON_UNSPECIFIED, &[FUNC.into()])),
        };
        let mut reader = Reader {
            cx,
            only_two: option == 1,
            user_srid,
            srid: None,
            toplevel: true,
            longitudes: (0.0, 0.0),
            latitudes: (0.0, 0.0),
        };
        match reader.object(&object, false) {
            Ok(geometry) => {
                put_value(user_srid.or(reader.srid).unwrap_or(4326), &geometry, out);
                Ok(Some(()))
            }
            Err(Nothing::Null) => Ok(None),
            Err(Nothing::Error(reported)) => Err(reported),
        }
    }
}
