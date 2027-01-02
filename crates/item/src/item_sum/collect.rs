// Copyright (c) 2021, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_sum.cc, sql/item_sum.h (Item_sum_collect), sql/gis/gc_utils.cc (narrowest_multigeometry).

//! `ST_COLLECT`: the geometries of a group as one.

use super::field::store_value;
use super::{SumField, SumImpl};
use crate::item_geofunc::{Srs, defined_srs, invalid_data, parse_value, write_geometry};
use crate::item_geofunc_measure::check_plane;
use crate::*;
use errors::ER_GIS_DIFFERENT_SRIDS_AGGREGATION;
use gis::relate::{Relation, relation};
use gis::{Geometry, Srid};
use handler::{FieldType, ItemResult};
use session::Reported;
use std::cell::{Cell, RefCell};
use strings::{SqlString, my_charset_bin};

#[derive(Clone)]
pub struct ItemSumCollect {
    distinct: bool,
    srid: Cell<Srid>,
    /// `m_geometrycollection`
    collected: RefCell<Vec<Geometry>>,
}

impl ItemSumCollect {
    pub fn new(distinct: bool) -> ItemSumCollect {
        ItemSumCollect {
            distinct,
            srid: Cell::new(0),
            collected: RefCell::default(),
        }
    }

    /// `filtergeometries`: the first of those that are equal.
    fn filtered(&self, cx: &mut EvalContext, srs: &Srs, all: Vec<Geometry>) -> Result<Vec<Geometry>, Reported> {
        let mut kept: Vec<Geometry> = Vec::new();
        'next: for geometry in all {
            for other in &kept {
                let is_equal = if geometry.is_empty() || other.is_empty() {
                    geometry.is_empty() && other.is_empty()
                } else {
                    check_plane(cx.thd, "ST_Collect", srs, &[other, &geometry])?;
                    let equals = relation(Relation::Equals, other, &geometry);
                    equals.map_err(|_| invalid_data(cx.thd, "ST_Collect"))? == Some(true)
                };
                if is_equal {
                    continue 'next;
                }
            }
            kept.push(geometry);
        }
        Ok(kept)
    }

    fn collection(&self, cx: &mut EvalContext, distinct: bool) -> Result<CachedValue, Reported> {
        let mut all = self.collected.borrow().clone();
        if all.is_empty() {
            return Ok(CachedValue::Null);
        }
        let srid = self.srid.get();
        let srs = defined_srs(cx.thd, srid)?;
        if distinct {
            all = self.filtered(cx, &srs, all)?;
        }
        let mut value = SqlString::new(my_charset_bin);
        write_geometry(srid, &srs, Geometry::narrowest(all), &mut value);
        Ok(CachedValue::String(value))
    }
}

impl SumImpl for ItemSumCollect {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.set_data_type_geometry();
        me.nullable = true;
        Ok(())
    }
    fn clear(&self) {
        self.collected.borrow_mut().clear();
    }
    fn add(&self, cx: &mut EvalContext, _: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        // `ExtractGeometry`
        let arg = sum.args[0];
        if cx.items[arg].result_type() != ItemResult::String {
            return Err(invalid_data(cx.thd, self.func_name()));
        }
        let mut buf = Buf::new();
        if cx.geometry_bytes(arg, &mut buf)?.is_none() {
            return Ok(());
        }
        let (srid, _, geometry) = parse_value(cx.thd, buf.as_bytes(), self.func_name(), true)?;
        let mut collected = self.collected.borrow_mut();
        if collected.is_empty() {
            self.srid.set(srid);
        } else if self.srid.get() != srid {
            let args = [self.func_name().into(), self.srid.get().into(), srid.into()];
            return Err(cx.thd.my_error(ER_GIS_DIFFERENT_SRIDS_AGGREGATION, &args));
        }
        collected.push(geometry);
        Ok(())
    }
    fn value(&self, cx: &mut EvalContext, _: &ItemBase) -> Result<CachedValue, Reported> {
        self.collection(cx, self.distinct)
    }
    fn val_decimal(&self, _: &mut EvalContext, _: &ItemBase) -> Val<MyDecimal> {
        Ok(Some(MyDecimal::default()))
    }
    fn val_date(&self, _: &mut EvalContext, _: &ItemBase, _: u32) -> Val<DateVal> {
        Ok(None)
    }
    fn val_datetime(&self, _: &mut EvalContext, _: &ItemBase, _: u32) -> Val<DatetimeVal> {
        Ok(None)
    }
    fn val_time(&self, _: &mut EvalContext, _: &ItemBase) -> Val<TimeVal> {
        Ok(None)
    }
}

impl SumField for ItemSumCollect {
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let value = self.collection(cx, false)?;
        store_value(cx, me, column, &value)
    }
    fn load(&self, cx: &mut EvalContext, _: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        self.clear();
        let mut buf = Buf::new();
        if cx.geometry_bytes(column, &mut buf)?.is_some() {
            let (srid, _, geometry) = parse_value(cx.thd, buf.as_bytes(), self.func_name(), true)?;
            self.srid.set(srid);
            *self.collected.borrow_mut() = geometry.into_parts();
        }
        Ok(())
    }
}
