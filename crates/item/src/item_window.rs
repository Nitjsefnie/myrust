// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_sum.cc, sql/item_sum.h (Item_non_framing_wf, Item_first_last_value, Item_nth_value, Item_lead_lag and
// their subclasses).

//! Functions that only exist over a window: their types and their text. Who runs the window computes them and lets each hold its value.

use crate::*;
use handler::FieldType;
use session::Reported;

/// The class of a window function, with what its constructor takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowFunctionKind {
    RowNumber,
    Rank,
    DenseRank,
    CumeDist,
    PercentRank,
    Ntile,
    LeadLag { is_lead: bool },
    FirstLastValue { is_first: bool },
    NthValue { from_last: bool },
}

/// `enum_null_treatment`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullTreatment {
    None,
    Respect,
    Ignore,
}

#[derive(Clone, Copy)]
pub struct ItemWindowFunction {
    pub kind: WindowFunctionKind,
    pub null_treatment: NullTreatment,
}

impl SumImpl for ItemWindowFunction {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(*self)
    }
    fn func_name(&self) -> &'static str {
        use WindowFunctionKind::*;
        match self.kind {
            RowNumber => "row_number",
            Rank => "rank",
            DenseRank => "dense_rank",
            CumeDist => "cume_dist",
            PercentRank => "percent_rank",
            Ntile => "ntile",
            LeadLag { is_lead: true } => "lead",
            LeadLag { is_lead: false } => "lag",
            FirstLastValue { is_first: true } => "first_value",
            FirstLastValue { is_first: false } => "last_value",
            NthValue { .. } => "nth_value",
        }
    }
    fn functype(&self) -> Sumfunctype {
        use WindowFunctionKind::*;
        match self.kind {
            RowNumber => Sumfunctype::RowNumber,
            Rank => Sumfunctype::Rank,
            DenseRank => Sumfunctype::DenseRank,
            CumeDist => Sumfunctype::CumeDist,
            PercentRank => Sumfunctype::PercentRank,
            Ntile => Sumfunctype::Ntile,
            LeadLag { .. } => Sumfunctype::LeadLag,
            FirstLastValue { .. } => Sumfunctype::FirstLastValue,
            NthValue { .. } => Sumfunctype::NthValue,
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        use WindowFunctionKind::*;
        for &arg in args.iter() {
            cx.check_cols(arg, 1)?;
        }
        match self.kind {
            RowNumber | Rank | DenseRank => {
                me.set_data_type_longlong();
                (me.unsigned_flag, me.nullable) = (true, false);
            }
            Ntile => {
                cx.propagate_default_type(args[0], FieldType::Longlong)?;
                me.set_data_type_longlong();
                (me.unsigned_flag, me.nullable) = (true, true);
            }
            CumeDist | PercentRank => {
                me.set_data_type_double();
                me.nullable = false;
            }
            FirstLastValue { .. } => {
                cx.propagate_default_type(args[0], FieldType::Varchar)?;
                me.set_data_type_from_item(cx.base(args[0]));
                me.nullable = true;
            }
            NthValue { .. } => {
                cx.propagate_default_type(args[0], FieldType::Varchar)?;
                cx.propagate_default_type(args[1], FieldType::Longlong)?;
                me.set_data_type_from_item(cx.base(args[0]));
                me.nullable = true;
            }
            LeadLag { .. } => {
                let mut values = vec![args[0]];
                values.extend(args.get(2));
                cx.param_type_uses_non_param(&values, FieldType::Varchar)?;
                let name = self.func_name();
                cx.aggregate_type(me, name, &mut values)?;
                args[0] = values[0];
                if let Some(default) = args.get_mut(2) {
                    *default = values[1];
                }
                me.nullable = values.len() < 2 || values.iter().any(|&v| cx.base(v).nullable);
                if args.len() > 1 {
                    cx.propagate_default_type(args[1], FieldType::Longlong)?;
                }
            }
        }
        Ok(())
    }
    fn clear(&self) {}
    fn add(&self, _: &mut EvalContext, _: &ItemBase, _: &ItemSum) -> Result<(), Reported> {
        unreachable!("a window function takes no rows")
    }
    fn value(&self, _: &mut EvalContext, _: &ItemBase) -> Result<CachedValue, Reported> {
        // Before the first row it has none.
        Ok(CachedValue::Null)
    }
    fn print(&self, p: &mut Printer, sum: &ItemSum) {
        p.text(self.func_name());
        p.text("(");
        // `Item_lead_lag` leaves no argument out; others have only what was written.
        p.args(&sum.args);
        p.text(")");
        if self.kind == (WindowFunctionKind::NthValue { from_last: true }) {
            p.text(" FROM LAST");
        }
        p.text(match self.null_treatment {
            NullTreatment::None => "",
            NullTreatment::Respect => " RESPECT NULLS",
            NullTreatment::Ignore => " IGNORE NULLS",
        });
        p.text(" OVER ");
        if let (Some(services), Some(window)) = (p.services, sum.window) {
            services.print_window(p, window);
        }
    }
    fn eq_specific(&self, other: &dyn SumImpl) -> bool {
        other.func_name() == self.func_name()
    }
}
