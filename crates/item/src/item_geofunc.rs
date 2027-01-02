// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc, sql/item_geofunc.h, sql/options_parser.cc, sql/gis/wkb.cc (parse_geometry).

//! Functions on geometries: making them from text and bytes and back, their parts and coordinates, geohashes.

use crate::*;
use errors::*;
use gis::wkb::{self, Reading};
use gis::{Geometry, GeometryType, Point, SpatialReferenceSystem, Srid};
use handler::{FieldType, ItemResult};
use session::{Reported, Severity, Thd};
use std::f64::consts::{FRAC_PI_2, PI};
use std::sync::{Arc, OnceLock};
use strings::{SqlString, my_charset_bin, my_charset_latin1};

pub(crate) type Srs = Option<Arc<SpatialReferenceSystem>>;

/// `Srs_fetcher::acquire`: a crate above has the dictionary. `None`: there is no system with this number.
pub static ACQUIRE_SRS: OnceLock<fn(&mut Thd, Srid) -> Result<Srs, Reported>> = OnceLock::new();

pub fn acquire_srs(thd: &mut Thd, srid: Srid) -> Result<Srs, Reported> {
    ACQUIRE_SRS.get().map_or(Ok(None), |acquire| acquire(thd, srid))
}

pub(crate) fn invalid_data(thd: &mut Thd, func: &str) -> Reported {
    thd.my_error(ER_GIS_INVALID_DATA, &[func.into()])
}

/// The system of a geometry that has to be there; `None` for 0, the plane without units.
pub(crate) fn defined_srs(thd: &mut Thd, srid: Srid) -> Result<Srs, Reported> {
    match srid {
        0 => Ok(None),
        _ => match acquire_srs(thd, srid)? {
            None => Err(thd.my_error(ER_SRS_NOT_FOUND, &[srid.into()])),
            srs => Ok(srs),
        },
    }
}

pub(crate) fn geographic(srs: &Srs) -> Option<&SpatialReferenceSystem> {
    srs.as_deref().filter(|srs| srs.is_geographic)
}

fn longitude_error(thd: &mut Thd, code: u32, func: &str, value: f64, srs: &SpatialReferenceSystem) -> Reported {
    let (low, high) = (srs.from_radians(-PI), srs.from_radians(PI));
    range_error(thd, code, func, value, low, high)
}

fn latitude_error(thd: &mut Thd, code: u32, func: &str, value: f64, srs: &SpatialReferenceSystem) -> Reported {
    let (low, high) = (srs.from_radians(-FRAC_PI_2), srs.from_radians(FRAC_PI_2));
    range_error(thd, code, func, value, low, high)
}

/// The messages name the function second where a value was given, and first where it stood in a geometry.
pub(crate) fn range_error(thd: &mut Thd, code: u32, func: &str, value: f64, low: f64, high: f64) -> Reported {
    let args = match code {
        ER_LONGITUDE_OUT_OF_RANGE | ER_LATITUDE_OUT_OF_RANGE => [value.into(), func.into(), low.into(), high.into()],
        _ => [func.into(), value.into(), low.into(), high.into()],
    };
    thd.my_error(code, &args)
}

/// `validate_coordinate_range`: of coordinates as the system writes them.
fn check_range(thd: &mut Thd, geometry: &Geometry, srs: &SpatialReferenceSystem, func: &str) -> Result<(), Reported> {
    geometry.try_points(&mut |p| {
        let (x, y) = (srs.to_radians(p.x), srs.to_radians(p.y));
        if x <= -PI || x > PI {
            return Err(longitude_error(thd, ER_LONGITUDE_OUT_OF_RANGE, func, p.x, srs));
        }
        if !(-FRAC_PI_2..=FRAC_PI_2).contains(&y) {
            return Err(latitude_error(thd, ER_LATITUDE_OUT_OF_RANGE, func, p.y, srs));
        }
        Ok(())
    })
}

/// `options_parser::parse_string`: `key=value, key=value`, in lower case.
fn parse_options(thd: &mut Thd, text: &[u8], func: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Reported> {
    let text = text.trim_ascii().to_ascii_lowercase();
    let (Some(first), Some(last)) = (text.first(), text.last()) else {
        return Ok(Vec::new());
    };
    let wrong = |thd: &mut Thd, code: u32, what: &[u8]| Err(thd.my_error(code, &[func.into(), what.into()]));
    for (code, c) in [
        (ER_INVALID_OPTION_START_CHARACTER, first),
        (ER_INVALID_OPTION_END_CHARACTER, last),
    ] {
        if matches!(c, b',' | b'=') {
            return wrong(thd, code, &[*c]);
        }
    }
    let pair_error = |thd: &mut Thd, text: &[u8]| {
        // A text of C ends at its first zero byte.
        let text = text.split(|&c| c == 0).next().unwrap_or_default();
        let args = [text.into(), "=".into(), func.into()];
        Err(thd.my_error(ER_INVALID_OPTION_KEY_VALUE_PAIR, &args))
    };
    let mut options: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut parts = text.split(|&c| c == b',').map(<[u8]>::trim_ascii).peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some_and(|next| next.is_empty()) {
            return wrong(thd, ER_INVALID_OPTION_CHARACTERS, b",,");
        }
        // One at the end is not counted.
        let count = part[..part.len() - 1].iter().filter(|&&c| c == b'=').count();
        let Some(at) = part.iter().position(|&c| c == b'=').filter(|_| count > 0) else {
            return pair_error(thd, part);
        };
        let (key, value) = (part[..at].trim_ascii_end(), part[at + 1..].trim_ascii_start());
        if value.starts_with(b"=") {
            return wrong(thd, ER_INVALID_OPTION_CHARACTERS, b"==");
        }
        if count > 1 {
            return pair_error(thd, &[key, b"=", value].concat());
        }
        if at == 0 {
            return wrong(thd, ER_INVALID_OPTION_START_CHARACTER, b"=");
        }
        if part.ends_with(b"=") {
            return wrong(thd, ER_INVALID_OPTION_END_CHARACTER, b"=");
        }
        if options.iter().any(|(k, _)| k == key) {
            return Err(thd.my_error(ER_DUPLICATE_OPTION_KEY, &[key.into(), func.into()]));
        }
        options.push((key.to_vec(), value.to_vec()));
    }
    // A map has them in the order of the keys.
    options.sort();
    Ok(options)
}

/// `Geometry::construct`
pub(crate) fn stored_geometry(thd: &mut Thd, value: &[u8], func: &str) -> Result<(Srid, Geometry), Reported> {
    wkb::from_value(value, Reading::Stored).ok_or_else(|| {
        if value.len() >= 13 && value[4] != 1 {
            let _ = thd.my_error(ER_GIS_DATA_WRONG_ENDIANESS, &[]);
        }
        invalid_data(thd, func)
    })
}

impl EvalContext<'_> {
    /// The bytes of a geometry. `None`: NULL.
    pub(crate) fn geometry_bytes(&mut self, arg: ItemId, buf: &mut SqlString) -> Val<()> {
        let found = self.val_str(arg, buf)?;
        self.thd.check_error()?;
        Ok(found)
    }

    /// `Geometry::construct`: an argument as it is stored.
    fn construct(&mut self, arg: ItemId, func: &str) -> Val<(Srid, Geometry)> {
        let mut buf = Buf::new();
        if self.geometry_bytes(arg, &mut buf)?.is_none() {
            return Ok(None);
        }
        stored_geometry(self.thd, buf.as_bytes(), func).map(Some)
    }

    /// `construct`, `verify_srid_is_defined`
    fn construct_defined(&mut self, arg: ItemId, func: &str) -> Val<(Srid, Geometry)> {
        let found = self.construct(arg, func)?;
        if let Some((srid, _)) = found {
            defined_srs(self.thd, srid)?;
        }
        Ok(found)
    }

    /// `construct`, `verify_cartesian_srs`
    pub(crate) fn construct_cartesian(&mut self, arg: ItemId, func: &str) -> Val<(Srid, Geometry)> {
        let found = self.construct(arg, func)?;
        if let Some((srid, geometry)) = &found
            && geographic(&defined_srs(self.thd, *srid)?).is_some()
        {
            let args = [func.into(), geometry.geometry_type().name().into()];
            return Err(self.thd.my_error(ER_NOT_IMPLEMENTED_FOR_GEOGRAPHIC_SRS, &args));
        }
        Ok(found)
    }

    /// `gis::parse_geometry`: an argument to compute with.
    pub(crate) fn parse_geometry(&mut self, arg: ItemId, func: &str, needs_srs: bool) -> Val<(Srid, Srs, Geometry)> {
        let mut buf = Buf::new();
        if self.geometry_bytes(arg, &mut buf)?.is_none() {
            return Ok(None);
        }
        parse_value(self.thd, buf.as_bytes(), func, needs_srs).map(Some)
    }

    /// `validate_srid_arg`
    pub(crate) fn srid_arg(&mut self, arg: ItemId, func: &str) -> Val<Srid> {
        let Some(srid) = self.val_int(arg)? else {
            return Ok(None);
        };
        self.thd.check_error()?;
        match Srid::try_from(srid) {
            Ok(srid) => Ok(Some(srid)),
            Err(_) => Err(self.thd.my_error(ER_DATA_OUT_OF_RANGE, &["SRID".into(), func.into()])),
        }
    }

    /// Whether x and y change places: as the option `axis-order` says, or the system itself.
    fn reverses_axes(&mut self, arg: Option<ItemId>, srs: &Srs, func: &str) -> Val<bool> {
        let default = geographic(srs).is_some_and(SpatialReferenceSystem::is_lat_long);
        let Some(arg) = arg else {
            return Ok(Some(default));
        };
        let mut buf = Buf::new();
        if self.val_str_ascii(arg, &mut buf)?.is_none() {
            return Ok(None);
        }
        let mut reverses = default;
        for (key, value) in parse_options(self.thd, buf.as_bytes(), func)? {
            if key != b"axis-order" {
                let args = [(&key[..]).into(), func.into()];
                return Err(self.thd.my_error(ER_INVALID_OPTION_KEY, &args));
            }
            reverses = match &value[..] {
                b"lat-long" => true,
                b"long-lat" => false,
                b"srid-defined" => default,
                _ => {
                    let args = [(&value[..]).into(), (&key[..]).into(), func.into()];
                    return Err(self.thd.my_error(ER_INVALID_OPTION_VALUE, &args));
                }
            };
        }
        Ok(Some(reverses && geographic(srs).is_some()))
    }
}

/// `gis::parse_geometry`. `needs_srs`: that the system is unknown is an error.
pub(crate) fn parse_value(
    thd: &mut Thd,
    value: &[u8],
    func: &str,
    needs_srs: bool,
) -> Result<(Srid, Srs, Geometry), Reported> {
    let Some(srid) = value.first_chunk().map(|srid| Srid::from_le_bytes(*srid)) else {
        return Err(invalid_data(thd, func));
    };
    let srs = match needs_srs {
        true => defined_srs(thd, srid)?,
        false if srid == 0 => None,
        false => acquire_srs(thd, srid)?,
    };
    let Some((_, mut geometry)) = wkb::from_value(value, Reading::Checked) else {
        return Err(invalid_data(thd, func));
    };
    if let Some(srs) = geographic(&srs) {
        geometry.change_points(&mut |p| {
            *p = Point::new(srs.to_normalized_longitude(p.x), srs.to_normalized_latitude(p.y));
        });
    }
    geometry.correct();
    if let Some(srs) = geographic(&srs) {
        // `Coordinate_range_visitor`
        geometry.try_points(&mut |p| {
            let longitude = p.x - srs.prime_meridian * srs.angular_unit;
            let longitude = if srs.positive_east() { longitude } else { -longitude };
            if longitude <= -PI || longitude > PI {
                let code = ER_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE;
                return Err(longitude_error(thd, code, func, srs.from_radians(longitude), srs));
            }
            let latitude = if srs.positive_north() { p.y } else { -p.y };
            if !(-FRAC_PI_2..=FRAC_PI_2).contains(&latitude) {
                let code = ER_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE;
                return Err(latitude_error(thd, code, func, srs.from_radians(latitude), srs));
            }
            Ok(())
        })?;
    }
    Ok((srid, srs, geometry))
}

pub(crate) fn put_value(srid: Srid, geometry: &Geometry, out: &mut SqlString) {
    out.copy_from(b"", my_charset_bin);
    wkb::to_value(srid, geometry, out.as_mut_vec());
}

/// `write_geometry`: with the coordinates as the system writes them.
pub(crate) fn write_geometry(srid: Srid, srs: &Srs, mut geometry: Geometry, out: &mut SqlString) {
    if let Some(srs) = geographic(srs) {
        geometry.change_points(&mut |p| {
            *p = Point::new(srs.from_normalized_longitude(p.x), srs.from_normalized_latitude(p.y));
        });
    }
    put_value(srid, &geometry, out);
}

/// The type of what stands where a parameter is.
pub(crate) const GEOMETRY: FieldType = FieldType::Geometry;
pub(crate) const INTEGER: FieldType = FieldType::Longlong;
pub(crate) const REAL: FieldType = FieldType::Double;
pub(crate) const TEXT: FieldType = FieldType::Varchar;

pub(crate) fn param_types(cx: &mut ResolveContext, args: &[ItemId], types: &[FieldType]) -> Result<(), Reported> {
    for (i, arg) in args.iter().enumerate() {
        let to = types[i.min(types.len() - 1)];
        cx.param_type_is_default(std::slice::from_ref(arg), to)?;
    }
    Ok(())
}

/// `Item_geometry_func::resolve_type`
pub(crate) fn set_geometry_type(me: &mut ItemBase) {
    me.data_type = FieldType::Geometry;
    me.collation.collation = my_charset_bin;
    me.max_length = u32::MAX;
    me.decimals = 0;
    me.nullable = true;
}

/// A function whose value is a geometry (`Item_geometry_func`), with the types of its parameters, the last one for the rest.
macro_rules! geometry_func {
    ($name:expr, $types:expr) => {
        fn func_name(&self) -> &'static str {
            $name(self)
        }
        fn base(&self) -> Base {
            Base::Str
        }
        $crate::func_boilerplate!();
        fn resolve_type(
            &mut self,
            cx: &mut ResolveContext,
            me: &mut ItemBase,
            args: &mut [ItemId],
        ) -> Result<(), Reported> {
            param_types(cx, args, &$types)?;
            $crate::item_geofunc::set_geometry_type(me);
            Ok(())
        }
    };
}

/// A function that gives a number.
macro_rules! number_func {
    ($name:expr, $base:ident, $types:expr, $me:ident => $init:block) => {
        fn func_name(&self) -> &'static str {
            $name(self)
        }
        fn base(&self) -> Base {
            Base::$base
        }
        $crate::func_boilerplate!();
        fn resolve_type(
            &mut self,
            cx: &mut ResolveContext,
            $me: &mut ItemBase,
            args: &mut [ItemId],
        ) -> Result<(), Reported> {
            param_types(cx, args, &$types)?;
            $init
            $me.nullable = true;
            Ok(())
        }
    };
}

pub(crate) use {geometry_func, number_func};

/// `Item_func_geometry_from_text`, `Item_func_geometry_from_wkb`
#[derive(Clone)]
pub struct ItemFuncGeometryFrom {
    pub name: &'static str,
    pub allowed: Option<GeometryType>,
    pub from_text: bool,
}

impl FuncImpl for ItemFuncGeometryFrom {
    geometry_func!(|f: &Self| f.name, [TEXT, INTEGER, TEXT]);

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.name;
        let mut buf = Buf::new();
        if self.from_text && cx.val_str_ascii(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let srid = match args.get(1) {
            None => 0,
            Some(&arg) => match cx.srid_arg(arg, func)? {
                None => return Ok(None),
                Some(srid) => srid,
            },
        };
        let srs = defined_srs(cx.thd, srid)?;
        let Some(reverses) = cx.reverses_axes(args.get(2).copied(), &srs, func)? else {
            return Ok(None);
        };
        if !self.from_text && cx.val_str(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let found = match self.from_text {
            true => gis::wkt::from_wkt(buf.as_bytes()),
            false => wkb::from_wkb(buf.as_bytes(), Reading::Given),
        };
        let Some(mut geometry) = found else {
            return Err(invalid_data(cx.thd, func));
        };
        let t = geometry.geometry_type();
        let fits = match self.allowed {
            None => true,
            Some(GeometryType::Geometrycollection) => t.is_collection(),
            Some(allowed) => t == allowed,
        };
        if !fits {
            let from = if self.from_text { "WKT" } else { "WKB" };
            let args = [from.into(), t.name().into(), func.into()];
            return Err(cx.thd.my_error(ER_UNEXPECTED_GEOMETRY_TYPE, &args));
        }
        if reverses {
            geometry.swap_axes();
        }
        if let Some(srs) = geographic(&srs) {
            check_range(cx.thd, &geometry, srs, func)?;
        }
        put_value(srid, &geometry, out);
        Ok(Some(()))
    }
}

/// `Item_func_as_wkt`, `Item_func_as_wkb`
#[derive(Clone)]
pub struct ItemFuncGeometryAs {
    pub text: bool,
}

impl FuncImpl for ItemFuncGeometryAs {
    fn func_name(&self) -> &'static str {
        if self.text { "st_astext" } else { "st_aswkb" }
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
        param_types(cx, args, &[GEOMETRY, TEXT])?;
        if self.text {
            me.collation = DTCollation::new(cx.default_charset(), Derivation::Coercible);
            me.collation.repertoire = MY_REPERTOIRE_ASCII;
            // `MAX_BLOB_WIDTH`
            me.set_data_type_string_32(1 << 24);
        } else {
            me.collation = DTCollation::new(my_charset_bin, Derivation::Coercible);
            me.set_data_type_blob(FieldType::LongBlob, u32::MAX);
        }
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let Some((srid, mut geometry)) = cx.construct(args[0], func)? else {
            return Ok(None);
        };
        let srs = match srid {
            0 => None,
            _ => acquire_srs(cx.thd, srid)?,
        };
        if srid != 0 && srs.is_none() {
            cx.thd
                .push_warning(Severity::Warning, ER_WARN_SRS_NOT_FOUND_AXIS_ORDER, &[srid.into()]);
        }
        let Some(reverses) = cx.reverses_axes(args.get(1).copied(), &srs, func)? else {
            return Ok(None);
        };
        if reverses {
            geometry.swap_axes();
        }
        if !self.text {
            out.copy_from(b"", my_charset_bin);
            wkb::to_wkb(&geometry, out.as_mut_vec());
            return Ok(Some(()));
        }
        if !gis::wkt::has_wkt(&geometry) {
            return Ok(None);
        }
        let mut text = Vec::new();
        gis::wkt::to_wkt(&geometry, &mut text);
        out.copy_converted(&text, my_charset_latin1, me.collation.collation);
        Ok(Some(()))
    }
}

/// `Item_func_geometry_type`
#[derive(Clone)]
pub struct ItemFuncGeometryType;

impl FuncImpl for ItemFuncGeometryType {
    fn func_name(&self) -> &'static str {
        "st_geometrytype"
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
        param_types(cx, args, &[GEOMETRY])?;
        me.collation = DTCollation::new(cx.default_charset(), Derivation::Coercible);
        me.set_data_type_string(15);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some((_, geometry)) = cx.construct_defined(args[0], self.func_name())? else {
            return Ok(None);
        };
        let name = geometry.geometry_type().name();
        out.copy_converted(name.as_bytes(), my_charset_latin1, me.collation.collation);
        Ok(Some(()))
    }
}

/// `Item_func_spatial_decomp`, `Item_func_envelope`, `Item_func_swap_xy`: a geometry made of one.
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncSpatialDecomp {
    Startpoint,
    Endpoint,
    Exteriorring,
    Envelope,
    Swapxy,
}

impl FuncImpl for ItemFuncSpatialDecomp {
    geometry_func!(
        |f: &Self| match f {
            Self::Startpoint => "st_startpoint",
            Self::Endpoint => "st_endpoint",
            Self::Exteriorring => "st_exteriorring",
            Self::Envelope => "st_envelope",
            Self::Swapxy => "st_swapxy",
        },
        [GEOMETRY]
    );

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let found = match self {
            Self::Envelope => cx.construct_cartesian(args[0], func)?,
            _ => cx.construct_defined(args[0], func)?,
        };
        let Some((srid, mut geometry)) = found else {
            return Ok(None);
        };
        let end = |p: Option<&Point>| p.copied().map(Geometry::Point);
        let part = match self {
            Self::Startpoint => geometry.line().and_then(|line| end(line.first())),
            Self::Endpoint => geometry.line().and_then(|line| end(line.last())),
            Self::Exteriorring => geometry.ring(0),
            Self::Envelope => match geometry.envelope() {
                None => return Err(invalid_data(cx.thd, func)),
                envelope => envelope,
            },
            Self::Swapxy => {
                geometry.swap_axes();
                Some(geometry)
            }
        };
        Ok(part.map(|part| put_value(srid, &part, out)))
    }
}

/// `Item_func_spatial_decomp_n`
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncSpatialDecompN {
    Pointn,
    Geometryn,
    Interiorringn,
}

impl FuncImpl for ItemFuncSpatialDecompN {
    geometry_func!(
        |f: &Self| match f {
            Self::Pointn => "st_pointn",
            Self::Geometryn => "st_geometryn",
            Self::Interiorringn => "st_interiorringn",
        },
        [GEOMETRY, INTEGER]
    );

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut buf = Buf::new();
        if cx.geometry_bytes(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let Some(n) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        let (srid, geometry) = stored_geometry(cx.thd, buf.as_bytes(), self.func_name())?;
        defined_srs(cx.thd, srid)?;
        let part = match self {
            _ if n < 1 => None,
            Self::Pointn => geometry
                .line()
                .and_then(|line| line.get(n as usize - 1).copied().map(Geometry::Point)),
            // The number is one of 32 bits.
            Self::Geometryn => geometry.geometry_n(i64::from(n as u32)),
            Self::Interiorringn => geometry.ring(n),
        };
        Ok(part.map(|part| put_value(srid, &part, out)))
    }
}

/// `Item_func_dimension`, `Item_func_numgeometries`, `Item_func_isclosed` and the like: a number that a geometry has.
#[derive(Clone, Copy, Debug)]
pub enum ItemFuncGeometryNumber {
    Dimension,
    Numgeometries,
    Numinteriorring,
    Numpoints,
    Isempty,
    Isclosed,
}

impl FuncImpl for ItemFuncGeometryNumber {
    number_func!(
        |f: &Self| match f {
            Self::Dimension => "st_dimension",
            Self::Numgeometries => "st_numgeometries",
            Self::Numinteriorring => "st_numinteriorrings",
            Self::Numpoints => "st_numpoints",
            Self::Isempty => "st_isempty",
            Self::Isclosed => "st_isclosed",
        },
        Int,
        [GEOMETRY],
        me => {
            me.max_length = me.max_length.min(10);
        }
    );
    fn init(&mut self, me: &mut ItemBase) {
        if self.is_bool_func() {
            me.set_data_type_bool();
        }
    }
    fn is_bool_func(&self) -> bool {
        matches!(self, Self::Isempty | Self::Isclosed)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let func = self.func_name();
        let found = match self {
            Self::Isclosed => cx.construct_cartesian(args[0], func)?,
            _ => cx.construct_defined(args[0], func)?,
        };
        let Some((_, geometry)) = found else {
            return Ok(None);
        };
        Ok(match self {
            Self::Dimension => geometry.dimension().map(i64::from),
            Self::Numgeometries => geometry.num_geometries().map(|n| n as i64),
            Self::Numinteriorring => match &geometry {
                Geometry::Polygon(rings) => Some(rings.len() as i64 - 1),
                _ => None,
            },
            Self::Numpoints => geometry.line().map(|line| line.len() as i64),
            Self::Isempty => Some(geometry.is_empty().into()),
            Self::Isclosed => geometry.is_closed().map(i64::from),
        })
    }
}

/// Which coordinate of a point: `ST_X`, `ST_Y`, `ST_Latitude`, `ST_Longitude`.
#[derive(Clone, Copy, Debug)]
pub enum Coordinate {
    X,
    Y,
    Latitude,
    Longitude,
}

impl Coordinate {
    fn func_name(self) -> &'static str {
        match self {
            Coordinate::X => "st_x",
            Coordinate::Y => "st_y",
            Coordinate::Latitude => "st_latitude",
            Coordinate::Longitude => "st_longitude",
        }
    }

    /// `coordinate_number() == 0`: the first one as points are stored.
    fn is_first(self, srs: &Srs) -> bool {
        let is_lat_long = srs.as_ref().is_some_and(|srs| srs.is_lat_long());
        match self {
            Coordinate::X => !is_lat_long,
            Coordinate::Y => is_lat_long,
            Coordinate::Latitude => false,
            Coordinate::Longitude => true,
        }
    }

    fn check(self, thd: &mut Thd, srid: Srid, srs: &Srs, geometry: &Geometry) -> Result<Point, Reported> {
        let func = self.func_name();
        let Geometry::Point(p) = geometry else {
            let args = ["POINT".into(), geometry.geometry_type().name().into(), func.into()];
            return Err(thd.my_error(ER_UNEXPECTED_GEOMETRY_TYPE, &args));
        };
        let wants_geographic = matches!(self, Coordinate::Latitude | Coordinate::Longitude);
        if wants_geographic && geographic(srs).is_none() {
            return Err(thd.my_error(ER_SRS_NOT_GEOGRAPHIC, &[func.into(), srid.into()]));
        }
        Ok(*p)
    }
}

/// `Item_func_coordinate_observer`
#[derive(Clone)]
pub struct ItemFuncCoordinateObserver(pub Coordinate);

impl FuncImpl for ItemFuncCoordinateObserver {
    number_func!(|f: &Self| f.0.func_name(), Real, [GEOMETRY], me => {});

    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let Some((srid, srs, geometry)) = cx.parse_geometry(args[0], self.func_name(), true)? else {
            return Ok(None);
        };
        let p = self.0.check(cx.thd, srid, &srs, &geometry)?;
        Ok(Some(match (geographic(&srs), self.0.is_first(&srs)) {
            (Some(srs), true) => srs.from_normalized_longitude(p.x),
            (Some(srs), false) => srs.from_normalized_latitude(p.y),
            (None, true) => p.x,
            (None, false) => p.y,
        }))
    }
}

/// `Item_func_coordinate_mutator`
#[derive(Clone)]
pub struct ItemFuncCoordinateMutator(pub Coordinate);

impl FuncImpl for ItemFuncCoordinateMutator {
    geometry_func!(|f: &Self| f.0.func_name(), [GEOMETRY, REAL]);

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut buf = Buf::new();
        if cx.geometry_bytes(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let Some(value) = cx.val_real(args[1])? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        let (srid, srs, geometry) = parse_value(cx.thd, buf.as_bytes(), func, true)?;
        let mut p = self.0.check(cx.thd, srid, &srs, &geometry)?;
        match (geographic(&srs), self.0.is_first(&srs)) {
            (Some(srs), true) => {
                let radians = srs.to_radians(value);
                if radians <= -PI || radians > PI {
                    return Err(longitude_error(cx.thd, ER_LONGITUDE_OUT_OF_RANGE, func, value, srs));
                }
                p.x = srs.to_normalized_longitude(value);
            }
            (Some(srs), false) => {
                if !(-FRAC_PI_2..=FRAC_PI_2).contains(&srs.to_radians(value)) {
                    return Err(latitude_error(cx.thd, ER_LATITUDE_OUT_OF_RANGE, func, value, srs));
                }
                p.y = srs.to_normalized_latitude(value);
            }
            (None, true) => p.x = value,
            (None, false) => p.y = value,
        }
        write_geometry(srid, &srs, Geometry::Point(p), out);
        Ok(Some(()))
    }
}

/// `Item_func_st_srid_observer`
#[derive(Clone)]
pub struct ItemFuncSridObserver;

impl FuncImpl for ItemFuncSridObserver {
    number_func!(|_: &Self| "st_srid", Int, [GEOMETRY], me => {
        me.max_length = 10;
    });

    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some((srid, srs, _)) = cx.parse_geometry(args[0], self.func_name(), false)? else {
            return Ok(None);
        };
        if srid != 0 && srs.is_none() {
            cx.thd
                .push_warning(Severity::Warning, ER_WARN_SRS_NOT_FOUND, &[srid.into()]);
        }
        Ok(Some(srid.into()))
    }
}

/// `Item_func_st_srid_mutator`
#[derive(Clone)]
pub struct ItemFuncSridMutator;

impl FuncImpl for ItemFuncSridMutator {
    geometry_func!(|_: &Self| "st_srid", [GEOMETRY, INTEGER]);

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        if cx.geometry_bytes(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some(srid) = cx.srid_arg(args[1], func)? else {
            return Ok(None);
        };
        defined_srs(cx.thd, srid)?;
        let Some(place) = out.as_mut_vec().first_chunk_mut() else {
            return Err(invalid_data(cx.thd, func));
        };
        *place = srid.to_le_bytes();
        parse_value(cx.thd, out.as_bytes(), func, true)?;
        Ok(Some(()))
    }
}

/// `Item_func_point`
#[derive(Clone)]
pub struct ItemFuncPoint;

impl FuncImpl for ItemFuncPoint {
    geometry_func!(|_: &Self| "point", [REAL]);
    fn geometry_type(&self) -> handler::GeometryType {
        handler::GeometryType::Point
    }

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if args.iter().any(|&a| cx.items[a].base.data_type == GEOMETRY) {
            return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &["point".into()]));
        }
        let mut xy = [0.0; 2];
        for (to, &arg) in xy.iter_mut().zip(args) {
            let Some(value) = cx.val_real(arg)? else {
                return Ok(None);
            };
            cx.thd.check_error()?;
            *to = value;
        }
        put_value(0, &Geometry::Point(Point::new(xy[0], xy[1])), out);
        Ok(Some(()))
    }
}

/// `Item_func_spatial_collection`: a geometry of several of one type.
#[derive(Clone)]
pub struct ItemFuncSpatialCollection(pub GeometryType);

impl FuncImpl for ItemFuncSpatialCollection {
    fn func_name(&self) -> &'static str {
        match self.0 {
            GeometryType::Multipoint => "multipoint",
            GeometryType::Multilinestring => "multilinestring",
            GeometryType::Multipolygon => "multipolygon",
            GeometryType::Linestring => "linestring",
            GeometryType::Polygon => "polygon",
            _ => "geomcollection",
        }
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
        param_types(cx, args, &[GEOMETRY])?;
        set_geometry_type(me);
        for &arg in args.iter() {
            if cx.base(arg).data_type != GEOMETRY {
                let text = cx.items.to_text(cx.thd, arg, QT_NO_DATA_EXPANSION);
                let args = ["non geometric".into(), (&text[..]).into()];
                return Err(cx.thd.my_error(ER_ILLEGAL_VALUE_FOR_TYPE, &args));
            }
        }
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut parts = Vec::with_capacity(args.len());
        for &arg in args {
            let mut buf = Buf::new();
            if cx.val_str(arg, &mut buf)?.is_none() {
                return Ok(None);
            }
            // What is no geometry is found when the parts are together.
            let Some((_, part)) = wkb::from_value(buf.as_bytes(), Reading::Stored) else {
                return Err(invalid_data(cx.thd, func));
            };
            parts.push(part);
        }
        let of = match self.0 {
            GeometryType::Linestring => Some(GeometryType::Point),
            GeometryType::Polygon => Some(GeometryType::Linestring),
            t => t.part(),
        };
        if parts.iter().any(|p| of.is_some_and(|of| p.geometry_type() != of)) {
            return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &[func.into()]));
        }
        let point = |g: Geometry| match g {
            Geometry::Point(p) => p,
            _ => unreachable!("every part is a point"),
        };
        let line = |g: Geometry| match g {
            Geometry::Linestring(line) => line,
            _ => unreachable!("every part is a line"),
        };
        let parts = parts.into_iter();
        let geometry = match self.0 {
            GeometryType::Linestring => Geometry::Linestring(parts.map(point).collect()),
            GeometryType::Multipoint => Geometry::Multipoint(parts.map(point).collect()),
            GeometryType::Polygon => Geometry::Polygon(parts.map(line).collect()),
            GeometryType::Multilinestring => Geometry::Multilinestring(parts.map(line).collect()),
            GeometryType::Multipolygon => Geometry::Multipolygon(
                parts
                    .map(|g| match g {
                        Geometry::Polygon(rings) => rings,
                        _ => unreachable!("every part is a polygon"),
                    })
                    .collect(),
            ),
            _ => Geometry::Collection(parts.collect()),
        };
        let is_good = match &geometry {
            Geometry::Linestring(points) => points.len() >= 2,
            Geometry::Polygon(rings) => rings.iter().all(|r| r.len() >= 4 && r.first() == r.last()),
            _ => true,
        };
        if !is_good {
            return Err(invalid_data(cx.thd, func));
        }
        put_value(0, &geometry, out);
        let max_allowed_packet = cx.thd.variables.max_allowed_packet;
        if out.len() as u64 > max_allowed_packet {
            let args = [func.into(), max_allowed_packet.into()];
            cx.thd
                .push_warning(Severity::Warning, ER_WARN_ALLOWED_PACKET_OVERFLOWED, &args);
            return Ok(None);
        }
        Ok(Some(()))
    }
}

/// `is_item_null`, or a literal NULL; what MySQL takes for one in binary functions is left out.
fn is_item_null(cx: &ResolveContext, arg: ItemId) -> bool {
    cx.base(arg).data_type == FieldType::Null
}

/// `is_item_geometry_type`
pub(crate) fn is_geometry_type(cx: &ResolveContext, arg: ItemId) -> bool {
    is_item_null(cx, arg) || cx.base(arg).data_type == GEOMETRY || is_binary(cx, arg)
}

pub(crate) fn is_binary(cx: &ResolveContext, arg: ItemId) -> bool {
    std::ptr::eq(cx.base(arg).collation.collation, my_charset_bin)
}

fn incorrect_type(cx: &mut ResolveContext, what: &str, func: &str) -> Reported {
    cx.thd.my_error(ER_INCORRECT_TYPE, &[what.into(), func.into()])
}

pub(crate) fn is_text(t: FieldType) -> bool {
    matches!(
        t,
        FieldType::Varchar
            | FieldType::VarString
            | FieldType::String
            | FieldType::Blob
            | FieldType::TinyBlob
            | FieldType::MediumBlob
            | FieldType::LongBlob
    )
}

fn is_integer(t: FieldType) -> bool {
    use FieldType::*;
    matches!(t, Tiny | Short | Int24 | Long | Longlong)
}

/// `check_argument_valid_integer` and its kin: a number, or a text that is none of bytes.
pub(crate) fn is_valid_integer(cx: &ResolveContext, arg: ItemId) -> bool {
    let t = cx.base(arg).data_type;
    t == FieldType::Null || is_integer(t) || is_text(t) && !is_binary(cx, arg)
}

const GEOHASH_DIGITS: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// `Item_func_geohash`
#[derive(Clone)]
pub struct ItemFuncGeohash;

impl FuncImpl for ItemFuncGeohash {
    fn func_name(&self) -> &'static str {
        "st_geohash"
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
        let func = self.func_name();
        if let &mut [point, _] = args {
            param_types(cx, args, &[GEOMETRY, INTEGER])?;
            if !is_geometry_type(cx, point) {
                return Err(incorrect_type(cx, "point", func));
            }
        } else {
            param_types(cx, args, &[INTEGER])?;
            for (i, what) in ["longitude", "latitude"].into_iter().enumerate() {
                let t = cx.base(args[i]).data_type;
                let is_number = cx.result_type(args[i]) != ItemResult::String && !cx.base(args[i]).is_temporal();
                let is_good = is_item_null(cx, args[i]) || is_number || is_text(t) && !is_binary(cx, args[i]);
                if !is_good {
                    return Err(incorrect_type(cx, what, func));
                }
            }
        }
        let length = args[args.len() - 1];
        if !is_valid_integer(cx, length) {
            return Err(incorrect_type(cx, "geohash max length", func));
        }
        me.collation = DTCollation::new(cx.default_charset(), Derivation::Coercible);
        me.set_data_type_string(100);
        Ok(())
    }
    fn nullable_in_strict_mode(&self) -> bool {
        false
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let (p, length);
        if let &[point, max_length] = args {
            let mut buf = Buf::new();
            if cx.geometry_bytes(point, &mut buf)?.is_none() {
                return Ok(None);
            }
            length = cx.val_int(max_length)?;
            if length.is_none() {
                return Ok(None);
            }
            let (srid, geometry) = stored_geometry(cx.thd, buf.as_bytes(), func)?;
            let Geometry::Point(point) = geometry else {
                return Err(cx.thd.my_error(ER_INCORRECT_TYPE, &["point".into(), func.into()]));
            };
            if defined_srs(cx.thd, srid)?.is_some_and(|srs| srs.id != 4326) {
                return Err(cx.thd.my_error(ER_ONLY_IMPLEMENTED_FOR_SRID_0_AND_4326, &[func.into()]));
            }
            p = point;
        } else {
            let Some(x) = cx.val_real(args[0])? else {
                return Ok(None);
            };
            let Some(y) = cx.val_real(args[1])? else {
                return Ok(None);
            };
            length = cx.val_int(args[2])?;
            if length.is_none() {
                return Ok(None);
            }
            p = Point::new(x, y);
        }
        let length = length.unwrap_or(0);
        let wrong = match () {
            () if !(-180.0..=180.0).contains(&p.x) => Some("longitude"),
            () if !(-90.0..=90.0).contains(&p.y) => Some("latitude"),
            () if !(1..=100).contains(&length) => Some("max geohash length"),
            () => None,
        };
        if let Some(what) = wrong {
            return Err(cx.thd.my_error(ER_DATA_OUT_OF_RANGE, &[what.into(), func.into()]));
        }
        let hash = encode_geohash(p, length as usize);
        out.copy_converted(&hash, my_charset_latin1, me.collation.collation);
        Ok(Some(()))
    }
}

fn encode_geohash(p: Point, length: usize) -> Vec<u8> {
    let mut range = [(-180.0, 180.0), (-90.0, 90.0)];
    let target = [p.x, p.y];
    let mut hash = Vec::with_capacity(length);
    let mut bit = 0;
    while hash.len() < length {
        let mut digit = 0;
        for _ in 0..5 {
            let (low, high) = &mut range[bit % 2];
            let middle = (*high + *low) / 2.0;
            let is_above = target[bit % 2] >= middle;
            *(if is_above { low } else { high }) = middle;
            digit = digit << 1 | usize::from(is_above);
            bit += 1;
        }
        hash.push(GEOHASH_DIGITS[digit]);
        if range.iter().zip(target).all(|((low, high), t)| t == (low + high) / 2.0) {
            break;
        }
    }
    hash
}

/// `decode_geohash`. `None`: a character that is none of a geohash.
fn decode_geohash(hash: &[u8]) -> Option<Point> {
    let (mut value, mut accuracy) = ([0.0, 0.0], [180.0, 90.0]);
    let mut bit = 0;
    for c in hash {
        if accuracy.contains(&0.0) {
            break;
        }
        let digit = GEOHASH_DIGITS.iter().position(|d| *d == c.to_ascii_lowercase())?;
        for i in (0..5).rev() {
            let axis = bit % 2;
            accuracy[axis] /= 2.0;
            value[axis] += if digit >> i & 1 == 1 {
                accuracy[axis]
            } else {
                -accuracy[axis]
            };
            bit += 1;
        }
    }
    let round = |i: usize| {
        let (low, high) = (value[i] - accuracy[i], value[i] + accuracy[i]);
        round_latlongitude(value[i], accuracy[i] * 2.0, low, high)
    };
    Some(Point::new(round(0), round(1)))
}

fn round_latlongitude(value: f64, mut error_range: f64, low: f64, high: f64) -> f64 {
    // `DBL_DIG`
    const DIGITS: u32 = 15;
    if error_range == 0.0 {
        return value;
    }
    let mut decimals = 0;
    while error_range <= 0.1 && decimals <= DIGITS {
        decimals += 1;
        error_range *= 10.0;
    }
    loop {
        let rounded = item_func::my_double_round(value, decimals.into(), false, false);
        decimals += 1;
        if low <= rounded && rounded <= high {
            return rounded + 0.0;
        }
        if decimals > DIGITS {
            return value + 0.0;
        }
    }
}

fn wrong_geohash(thd: &mut Thd, hash: &[u8], func: &str) -> Reported {
    thd.my_error(ER_WRONG_VALUE_FOR_TYPE, &["geohash".into(), hash.into(), func.into()])
}

/// The point of a geohash in an argument.
fn geohash_arg(cx: &mut EvalContext, arg: ItemId, func: &str) -> Val<Point> {
    let mut buf = Buf::new();
    if cx.val_str_ascii(arg, &mut buf)?.is_none() {
        return Ok(None);
    }
    match decode_geohash(buf.as_bytes()).filter(|_| !buf.is_empty()) {
        None => Err(wrong_geohash(cx.thd, buf.as_bytes(), func)),
        point => Ok(point),
    }
}

/// `check_geohash_argument_valid_type`
fn check_geohash_arg(cx: &mut ResolveContext, arg: ItemId, func: &str) -> Result<(), Reported> {
    if is_item_null(cx, arg) || is_text(cx.base(arg).data_type) && !is_binary(cx, arg) {
        return Ok(());
    }
    Err(incorrect_type(cx, "geohash", func))
}

/// `Item_func_latfromgeohash`, `Item_func_longfromgeohash`
#[derive(Clone)]
pub struct ItemFuncLatlongfromgeohash {
    pub longitude: bool,
}

impl FuncImpl for ItemFuncLatlongfromgeohash {
    fn func_name(&self) -> &'static str {
        if self.longitude {
            "ST_LONGFROMGEOHASH"
        } else {
            "ST_LATFROMGEOHASH"
        }
    }
    fn base(&self) -> Base {
        Base::Real
    }
    crate::func_boilerplate!();
    fn resolve_type(&mut self, cx: &mut ResolveContext, _: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        param_types(cx, args, &[TEXT])?;
        check_geohash_arg(cx, args[0], self.func_name())
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let point = geohash_arg(cx, args[0], self.func_name())?;
        Ok(point.map(|p| if self.longitude { p.x } else { p.y }))
    }
}

/// `Item_func_pointfromgeohash`
#[derive(Clone)]
pub struct ItemFuncPointfromgeohash;

impl FuncImpl for ItemFuncPointfromgeohash {
    fn func_name(&self) -> &'static str {
        "st_pointfromgeohash"
    }
    fn geometry_type(&self) -> handler::GeometryType {
        handler::GeometryType::Point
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
        param_types(cx, args, &[TEXT, INTEGER])?;
        set_geometry_type(me);
        me.nullable = args.iter().any(|&arg| cx.base(arg).nullable);
        check_geohash_arg(cx, args[0], self.func_name())?;
        if !is_valid_integer(cx, args[1]) {
            return Err(incorrect_type(cx, "SRID", self.func_name()));
        }
        Ok(())
    }
    fn nullable_in_strict_mode(&self) -> bool {
        false
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut buf = Buf::new();
        if cx.val_str_ascii(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let Some(srid) = cx.srid_arg(args[1], func)? else {
            return Ok(None);
        };
        defined_srs(cx.thd, srid)?;
        let Some(point) = decode_geohash(buf.as_bytes()).filter(|_| !buf.is_empty()) else {
            return Err(wrong_geohash(cx.thd, buf.as_bytes(), func));
        };
        put_value(srid, &Geometry::Point(point), out);
        Ok(Some(()))
    }
}

/// The `…_instantiator` classes of sql/item_create.cc: the function of a name, with so many arguments.
pub fn make(name: &'static str, args: usize) -> Option<Box<dyn FuncImpl>> {
    use ItemFuncGeometryNumber::*;
    use ItemFuncSpatialDecomp::*;
    use ItemFuncSpatialDecompN::*;
    if name.starts_with("mbr") {
        return crate::item_geofunc_measure::make(name);
    }
    let kind = name.strip_prefix("st_")?;
    let from = kind.strip_suffix("fromtext").or(kind.strip_suffix("fromtxt"));
    if let Some(what) = from.or(kind.strip_suffix("fromwkb")) {
        let allowed = match what {
            "geom" | "geometry" => None,
            "point" => Some(GeometryType::Point),
            "line" | "linestring" => Some(GeometryType::Linestring),
            "poly" | "polygon" => Some(GeometryType::Polygon),
            "mpoint" | "multipoint" => Some(GeometryType::Multipoint),
            "mline" | "multilinestring" => Some(GeometryType::Multilinestring),
            "mpoly" | "multipolygon" => Some(GeometryType::Multipolygon),
            _ => Some(GeometryType::Geometrycollection),
        };
        return Some(Box::new(ItemFuncGeometryFrom {
            name,
            allowed,
            from_text: from.is_some(),
        }));
    }
    let coordinate = match kind {
        "x" => Some(Coordinate::X),
        "y" => Some(Coordinate::Y),
        "latitude" => Some(Coordinate::Latitude),
        "longitude" => Some(Coordinate::Longitude),
        _ => None,
    };
    Some(match (kind, coordinate) {
        (_, Some(coordinate)) if args == 1 => Box::new(ItemFuncCoordinateObserver(coordinate)),
        (_, Some(coordinate)) => Box::new(ItemFuncCoordinateMutator(coordinate)),
        ("srid", _) if args == 1 => Box::new(ItemFuncSridObserver),
        ("srid", _) => Box::new(ItemFuncSridMutator),
        ("astext" | "aswkt", _) => Box::new(ItemFuncGeometryAs { text: true }),
        ("asbinary" | "aswkb", _) => Box::new(ItemFuncGeometryAs { text: false }),
        ("geometrytype", _) => Box::new(ItemFuncGeometryType),
        ("startpoint", _) => Box::new(Startpoint),
        ("endpoint", _) => Box::new(Endpoint),
        ("exteriorring", _) => Box::new(Exteriorring),
        ("envelope", _) => Box::new(Envelope),
        ("swapxy", _) => Box::new(Swapxy),
        ("pointn", _) => Box::new(Pointn),
        ("geometryn", _) => Box::new(Geometryn),
        ("interiorringn", _) => Box::new(Interiorringn),
        ("dimension", _) => Box::new(Dimension),
        ("numgeometries", _) => Box::new(Numgeometries),
        ("numinteriorring" | "numinteriorrings", _) => Box::new(Numinteriorring),
        ("numpoints", _) => Box::new(Numpoints),
        ("isempty", _) => Box::new(Isempty),
        ("isclosed", _) => Box::new(Isclosed),
        ("geohash", _) => Box::new(ItemFuncGeohash),
        ("latfromgeohash", _) => Box::new(ItemFuncLatlongfromgeohash { longitude: false }),
        ("longfromgeohash", _) => Box::new(ItemFuncLatlongfromgeohash { longitude: true }),
        ("pointfromgeohash", _) => Box::new(ItemFuncPointfromgeohash),
        _ => return crate::item_geofunc_measure::make(kind),
    })
}
