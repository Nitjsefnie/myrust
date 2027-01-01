// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_geofunc.cc (Item_func_st_union and the others), sql/item_sum.cc (Item_sum_collect).

//! Union, intersection and differences of geometries, and ST_COLLECT. The algorithms are those of crate `gis`.

use crate::item_geofunc::*;
use crate::item_geofunc_measure::check_plane;
use crate::*;
use errors::*;
use gis::relate::{Relation, relation};
use gis::set_operation::{SetOperation, set_operation};
use gis::{Geometry, Srid};
use session::Reported;
use std::cell::RefCell;
use strings::SqlString;

/// `Item_func_spatial_operation`
#[derive(Clone)]
pub struct ItemFuncSpatialOperation(SetOperation);

impl ItemFuncSpatialOperation {
    pub(crate) fn of(kind: &str) -> Option<ItemFuncSpatialOperation> {
        Some(ItemFuncSpatialOperation(match kind {
            "union" => SetOperation::Union,
            "difference" => SetOperation::Difference,
            "intersection" => SetOperation::Intersection,
            "symdifference" => SetOperation::SymDifference,
            _ => return None,
        }))
    }

    fn name(&self) -> &'static str {
        match self.0 {
            SetOperation::Union => "st_union",
            SetOperation::Difference => "st_difference",
            SetOperation::Intersection => "st_intersection",
            SetOperation::SymDifference => "st_symdifference",
        }
    }
}

impl FuncImpl for ItemFuncSpatialOperation {
    geometry_func!(Self::name, [GEOMETRY]);

    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let func = self.name();
        let mut values = [Buf::new(), Buf::new()];
        for (&arg, value) in args.iter().zip(&mut values) {
            if cx.geometry_bytes(arg, value)?.is_none() {
                return Ok(None);
            }
        }
        let (srid, srs, a) = parse_value(cx.thd, values[0].as_bytes(), func, true)?;
        let (other, _, b) = parse_value(cx.thd, values[1].as_bytes(), func, true)?;
        if srid != other {
            let args = [func.into(), srid.into(), other.into()];
            return Err(cx.thd.my_error(ER_GIS_DIFFERENT_SRIDS, &args));
        }
        check_plane(cx.thd, func, &srs, &[&a, &b])?;
        match set_operation(self.0, &a, &b) {
            Ok(geometry) => write_geometry(srid, &srs, geometry, out),
            Err(_) => return Err(invalid_data(cx.thd, func)),
        }
        Ok(Some(()))
    }
}

/// `Item_sum_collect`
#[derive(Clone, Default)]
pub struct ItemSumCollect {
    /// Of several rows with equal geometries only the first counts.
    distinct: bool,
    /// What the group has, all in one system
    gathered: RefCell<Option<(Srid, Vec<Geometry>)>>,
}

impl ItemSumCollect {
    pub fn new(distinct: bool) -> ItemSumCollect {
        ItemSumCollect {
            distinct,
            gathered: RefCell::default(),
        }
    }
}

/// `narrowest_multigeometry`: parts of one simple type make a geometry that holds only such.
fn narrowest_multigeometry(parts: Vec<Geometry>) -> Geometry {
    let (mut points, mut lines, mut polygons) = (Vec::new(), Vec::new(), Vec::new());
    for part in &parts {
        match part {
            Geometry::Point(p) => points.push(*p),
            Geometry::Linestring(line) => lines.push(line.clone()),
            Geometry::Polygon(rings) => polygons.push(rings.clone()),
            _ => {}
        }
    }
    match parts.len() {
        0 => Geometry::Collection(parts),
        n if n == points.len() => Geometry::Multipoint(points),
        n if n == lines.len() => Geometry::Multilinestring(lines),
        n if n == polygons.len() => Geometry::Multipolygon(polygons),
        _ => Geometry::Collection(parts),
    }
}

impl SumImpl for ItemSumCollect {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn func_name(&self) -> &'static str {
        "st_collect"
    }
    fn functype(&self) -> Sumfunctype {
        Sumfunctype::GeometryAggregate
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        param_types(cx, args, &[GEOMETRY])?;
        me.set_data_type_geometry();
        me.nullable = true;
        Ok(())
    }
    fn clear(&self) {
        *self.gathered.borrow_mut() = None;
    }
    fn add(&self, cx: &mut EvalContext, _me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let Some((srid, _, geometry)) = cx.parse_geometry(sum.args[0], self.func_name(), true)? else {
            return Ok(());
        };
        let mut gathered = self.gathered.borrow_mut();
        let (of_group, parts) = gathered.get_or_insert_with(|| (srid, Vec::new()));
        if *of_group != srid {
            let args = [self.func_name().into(), (*of_group).into(), srid.into()];
            return Err(cx.thd.my_error(ER_GIS_DIFFERENT_SRIDS_AGGREGATION, &args));
        }
        parts.push(geometry);
        Ok(())
    }
    fn value(&self, cx: &mut EvalContext, _me: &ItemBase) -> Result<CachedValue, Reported> {
        let Some((srid, mut parts)) = self.gathered.borrow().clone() else {
            return Ok(CachedValue::Null);
        };
        let srs = defined_srs(cx.thd, srid)?;
        if self.distinct {
            let all: Vec<&Geometry> = parts.iter().collect();
            check_plane(cx.thd, self.func_name(), &srs, &all)?;
            // `filtergeometries`
            let mut kept: Vec<Geometry> = Vec::new();
            for part in parts {
                let is_known = |other: &Geometry| {
                    let are_empty = part.is_empty() && other.is_empty();
                    are_empty || relation(Relation::Equals, other, &part) == Some(true)
                };
                if !kept.iter().any(is_known) {
                    kept.push(part);
                }
            }
            parts = kept;
        }
        let mut value = SqlString::default();
        write_geometry(srid, &srs, narrowest_multigeometry(parts), &mut value);
        Ok(CachedValue::Str(value))
    }
}
