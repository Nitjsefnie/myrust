// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_pfs_func.h, sql/item_pfs_func.cc.

//! The functions that the performance schema and the sys schema stand on.

use crate::*;
use handler::{FieldType, ItemResult};
use session::Reported;

/// `Item_func_pfs_format_bytes`, `Item_func_pfs_format_pico_time`: a number with the unit that suits its size.
#[derive(Clone)]
pub struct ItemFuncPfsFormat {
    pub is_time: bool,
}

const BYTES: [(f64, &str); 6] = [
    ((1u64 << 60) as f64, "EiB"),
    ((1u64 << 50) as f64, "PiB"),
    ((1u64 << 40) as f64, "TiB"),
    ((1u64 << 30) as f64, "GiB"),
    ((1u64 << 20) as f64, "MiB"),
    (1024.0, "KiB"),
];
const PICO_TIME: [(f64, &str); 7] = [
    (86400e12, "d"),
    (3600e12, "h"),
    (60e12, "min"),
    (1e12, "s"),
    (1e9, "ms"),
    (1e6, "us"),
    (1e3, "ns"),
];

/// `%4.2e` of C, whose exponent has a sign and two digits at least.
fn scientific(v: f64) -> String {
    let text = format!("{v:.2e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{digits}e{sign}{:02}", exponent.abs())
}

impl FuncImpl for ItemFuncPfsFormat {
    fn func_name(&self) -> &'static str {
        if self.is_time {
            "format_pico_time"
        } else {
            "format_bytes"
        }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)?;
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        if self.is_time {
            me.nullable = true;
        }
        me.collation = DTCollation::new(strings::my_charset_utf8mb3_general_ci, me.collation.derivation);
        me.set_data_type_string_32(11);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(v) = cx.val_real(args[0])? else {
            return Ok(None);
        };
        let units = if self.is_time { &PICO_TIME[..] } else { &BYTES };
        let text = match units.iter().find(|u| v.abs() >= u.0) {
            Some((divisor, unit)) => {
                let value = v / divisor;
                if value.abs() >= 100_000.0 {
                    format!("{} {unit}", scientific(value))
                } else {
                    format!("{:4} {unit}", format!("{value:.2}"))
                }
            }
            None if self.is_time => format!("{:3} ps", v as i32),
            None => format!("{:4} bytes", v as i32),
        };
        out.copy_from(text.as_bytes(), strings::my_charset_utf8mb3_general_ci);
        Ok(Some(()))
    }
    func_boilerplate!();
}

/// `Item_func_pfs_thread_id`, `Item_func_pfs_current_thread_id`: the number that a session has in `performance_schema.threads`.
#[derive(Clone)]
pub struct ItemFuncPfsThreadId {
    pub current: bool,
}

impl FuncImpl for ItemFuncPfsThreadId {
    fn func_name(&self) -> &'static str {
        if self.current {
            "ps_current_thread_id"
        } else {
            "ps_thread_id"
        }
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Longlong)?;
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        me.unsigned_flag = true;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if !session::GLOBAL.performance_schema.get() {
            let text = format!("'{}': The Performance Schema is not enabled.", self.func_name());
            let condition =
                session::SqlCondition::new(errors::ER_WRONG_PERFSCHEMA_USAGE, session::Severity::Error, text.into());
            cx.thd.raise(condition);
            cx.thd.check_error()?;
            return Ok(None);
        }
        let wanted = match args.first() {
            None => i64::from(cx.thd.shared.thread_id),
            Some(&arg) => match cx.val_int(arg)? {
                Some(v) if v >= 0 && cx.items[arg].result_type() == ItemResult::Int => v,
                _ => return Ok(None),
            },
        };
        let services = cx.services;
        Ok(services.pfs_thread_id(wanted))
    }
    func_boilerplate!();
}
