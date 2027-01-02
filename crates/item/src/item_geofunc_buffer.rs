// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc_buffer.cc, sql/item_geofunc.cc (Item_func_st_buffer).

//! The area within a distance of a geometry, and how its corners are made. The algorithm is that of crate `gis`.

use crate::item_geofunc::*;
use crate::item_geofunc_measure::{not_implemented, while_wanted};
use crate::*;
use errors::*;
use gis::buffer::{BufferError, End, Join, PointShape, Strategies, buffer};
use session::{Reported, Thd};
use strings::{SqlString, my_charset_bin};

/// `GIS_ZERO`
const GIS_ZERO: f64 = 0.00000000001;

/// The most that `max_points_in_geometry` can be
const MOST_POINTS: f64 = 1024.0 * 1024.0;

/// `buffer_strategy_names`, by number
const STRATEGIES: [&str; 7] = [
    "invalid_strategy",
    "end_round",
    "end_flat",
    "join_round",
    "join_miter",
    "point_circle",
    "point_square",
];

fn wrong_arguments(thd: &mut Thd, func: &str) -> Reported {
    thd.my_error(ER_WRONG_ARGUMENTS, &[func.into()])
}

/// `Item_func_buffer_strategy`
#[derive(Clone)]
pub struct ItemFuncBufferStrategy;

impl FuncImpl for ItemFuncBufferStrategy {
    fn func_name(&self) -> &'static str {
        "st_buffer_strategy"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        param_types(cx, args, &[TEXT, REAL])?;
        me.collation.collation = my_charset_bin;
        me.set_data_type_string(16);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut buf = Buf::new();
        if cx.val_str_ascii(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        // A C string: it ends with its first zero byte.
        let name = buf.as_bytes().split(|&b| b == 0).next().unwrap_or_default();
        let number = STRATEGIES.iter().position(|s| s.as_bytes().eq_ignore_ascii_case(name));
        let has_value = !matches!(number, Some(2 | 6));
        let (Some(number), true) = (number, args.len() == 1 + has_value as usize) else {
            return Err(wrong_arguments(cx.thd, func));
        };
        let mut value = 0.0;
        if has_value {
            let Some(given) = cx.val_real(args[1])? else {
                return Ok(None);
            };
            if given <= 0.0 {
                return Err(wrong_arguments(cx.thd, func));
            }
            let most = cx.thd.variables.max_points_in_geometry;
            if STRATEGIES[number] != "join_miter" && given > most as f64 {
                let args = ["points_per_circle".into(), most.into(), func.into()];
                return Err(cx.thd.my_error(ER_GIS_MAX_POINTS_IN_GEOMETRY_OVERFLOWED, &args));
            }
            value = given;
        }
        out.copy_from(&(number as u32).to_le_bytes(), my_charset_bin);
        out.as_mut_vec().extend_from_slice(&value.to_le_bytes());
        Ok(Some(()))
    }
}

/// `Item_func_st_buffer::parse_strategy`. `None`: it is none, its kind was there before, or it asks for a number of points that
/// `ST_Buffer_Strategy` refuses with every setting.
fn parse_strategy(value: &[u8], strategies: &mut Strategies) -> Option<()> {
    let number = u32::from_le_bytes(value.get(..4)?.try_into().ok()?);
    let value = f64::from_le_bytes(value.get(4..12)?.try_into().ok()?);
    let count = || (value > -1.0 && value <= MOST_POINTS).then_some(value as usize);
    fn set<T>(place: &mut Option<T>, value: T) -> Option<()> {
        place.replace(value).is_none().then_some(())
    }
    match number {
        1 => set(&mut strategies.end, End::Round(count()?)),
        2 => set(&mut strategies.end, End::Flat),
        3 => set(&mut strategies.join, Join::Round(count()?)),
        4 => set(&mut strategies.join, Join::Miter(value)),
        5 => set(&mut strategies.point, PointShape::Circle(count()?)),
        6 => set(&mut strategies.point, PointShape::Square),
        _ => None,
    }
}

/// `Item_func_st_buffer`
#[derive(Clone)]
pub struct ItemFuncStBuffer;

impl FuncImpl for ItemFuncStBuffer {
    geometry_func!(|_: &Self| "st_buffer", [GEOMETRY, REAL, TEXT]);
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.func_name();
        let mut bytes = Buf::new();
        if cx.geometry_bytes(args[0], &mut bytes)?.is_none() {
            return Ok(None);
        }
        let Some(distance) = cx.val_real(args[1])? else {
            return Ok(None);
        };
        cx.thd.check_error()?;
        let mut given = Vec::new();
        for &arg in &args[2..] {
            let mut buf = Buf::new();
            if cx.geometry_bytes(arg, &mut buf)?.is_none() {
                return Ok(None);
            }
            given.push(buf.as_bytes().to_vec());
        }
        if !distance.is_finite() {
            return Err(wrong_arguments(cx.thd, func));
        }
        if distance.abs() <= GIS_ZERO {
            out.copy_from(bytes.as_bytes(), my_charset_bin);
            return Ok(Some(()));
        }
        let (srid, srs, geometry) = parse_value(cx.thd, bytes.as_bytes(), func, true)?;
        let mut strategies = Strategies {
            distance,
            ..Strategies::default()
        };
        if given
            .iter()
            .any(|value| parse_strategy(value, &mut strategies).is_none())
        {
            return Err(wrong_arguments(cx.thd, func));
        }
        match while_wanted(cx.thd, || buffer(&geometry, srs.as_deref(), &strategies))? {
            Ok(found) => {
                write_geometry(srid, &srs, found, out);
                Ok(Some(()))
            }
            Err(error) => Err(match error {
                BufferError::Argument => wrong_arguments(cx.thd, func),
                BufferError::Result => cx.thd.my_error(ER_GIS_UNKNOWN_ERROR, &[func.into()]),
                BufferError::Geometry => invalid_data(cx.thd, func),
                BufferError::NotImplemented => not_implemented(cx.thd, func, &srs, &[&geometry]),
            }),
        }
    }
}
