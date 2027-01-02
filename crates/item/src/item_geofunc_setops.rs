// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc (Item_func_st_union, Item_func_st_intersection, Item_func_st_difference,
// Item_func_st_symdifference).

//! Union, intersection and differences of geometries. The algorithms are those of crate `gis`.

use crate::item_geofunc::*;
use crate::item_geofunc_measure::{check_plane, while_wanted};
use crate::*;
use gis::set_operation::{SetOperation, set_operation};
use session::Reported;
use strings::SqlString;

#[derive(Clone)]
pub struct ItemFuncSetOperation(pub SetOperation);

impl ItemFuncSetOperation {
    fn name(&self) -> &'static str {
        match self.0 {
            SetOperation::Union => "st_union",
            SetOperation::Difference => "st_difference",
            SetOperation::Intersection => "st_intersection",
            SetOperation::SymDifference => "st_symdifference",
        }
    }
}

impl FuncImpl for ItemFuncSetOperation {
    geometry_func!(Self::name, [GEOMETRY]);

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.name();
        let Some((srs, a, b)) = cx.two_geometries(args, func)? else {
            return Ok(None);
        };
        check_plane(cx.thd, func, &srs, &[&a, &b])?;
        let Ok(geometry) = while_wanted(cx.thd, || set_operation(self.0, &a, &b))? else {
            return Err(invalid_data(cx.thd, func));
        };
        write_geometry(srs.as_ref().map_or(0, |srs| srs.id), &srs, geometry, out);
        Ok(Some(()))
    }
}
