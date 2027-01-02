// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc, sql/item_func.cc, sql/sql_show.cc (fieldtype2str).

//! What several items have in common: a type (`aggregate_type`), a precision, a collation to compare in; and strings read in it.

use crate::*;
use handler::{FieldType, ItemResult, field_type_merge};
use session::sql_time::{propagate_datetime_overflow, str_to_datetime, str_to_time};
use session::{Reported, Severity};
use strings::{CharsetInfo, needs_conversion};

/// `item_cmp_type`: the type in which values of two types are compared.
pub fn item_cmp_type(a: ItemResult, b: ItemResult) -> ItemResult {
    use ItemResult::*;
    match (a, b) {
        _ if a == b => a,
        (Row, _) | (_, Row) => Row,
        (Int | Decimal, Int | Decimal) => Decimal,
        _ => Real,
    }
}

/// `fieldtype2str`
fn fieldtype2str(t: FieldType) -> &'static str {
    use FieldType::*;
    match t {
        Bit => "BIT",
        Blob => "BLOB",
        Date => "DATE",
        Datetime => "DATETIME",
        Newdecimal => "DECIMAL",
        Double => "DOUBLE",
        Enum => "ENUM",
        Float => "FLOAT",
        Geometry => "GEOMETRY",
        Int24 => "INT24",
        Json => "JSON",
        Long => "LONG",
        Longlong => "LONGLONG",
        LongBlob => "LONG_BLOB",
        MediumBlob => "MEDIUM_BLOB",
        Newdate => "NEWDATE",
        Null => "NULL",
        Set => "SET",
        Short => "SHORT",
        String => "STRING",
        Time => "TIME",
        Timestamp => "TIMESTAMP",
        Tiny => "TINY",
        TinyBlob => "TINY_BLOB",
        Varchar => "VARCHAR",
        VarString => "VAR_STRING",
        Vector => "VECTOR",
        Year => "YEAR",
        Bool => "BOOLEAN",
        _ => "<unknown>",
    }
}

impl Items {
    /// `real_data_type`: the type of the column an item is, with the difference between ENUM and a string.
    pub fn real_data_type(&self, id: ItemId) -> FieldType {
        let id = self.real_item(id);
        let item = &self[id];
        if let Some(field) = self.field_of(id) {
            return field.real_type();
        }
        if let ItemKind::Sum(s) = &item.kind
            && s.imp.keep_field_type()
        {
            return self.real_data_type(s.args[0]);
        }
        if let ItemKind::Func(f) = &item.kind
            && f.imp.functype() == Functype::Guservar
        {
            return match item.result_type() {
                ItemResult::Int => FieldType::Longlong,
                ItemResult::Real => FieldType::Double,
                ItemResult::Decimal => FieldType::Newdecimal,
                _ => FieldType::Varchar,
            };
        }
        item.base.data_type
    }
}

impl ResolveContext<'_> {
    /// `aggregate_type`: gives `me` the type that holds the values of all these items.
    pub fn aggregate_type(&mut self, me: &mut ItemBase, name: &str, args: &mut [ItemId]) -> Result<(), Reported> {
        let typed = |cx: &Self, a: ItemId| cx.base(a).data_type != FieldType::Null;
        let Some(first) = args.iter().position(|&a| typed(self, a)) else {
            me.set_data_type_null();
            return Ok(());
        };
        let mut new_type = self.items.real_data_type(args[first]);
        let mut length = self.base(args[first]).max_length;
        let mut unsigned = self.base(args[first]).unsigned_flag;
        let mut mixed_signs = false;
        for &arg in &args[first + 1..] {
            if !typed(self, arg) {
                continue;
            }
            let right = self.items.real_data_type(arg);
            let merged = field_type_merge(new_type, right);
            if merged == FieldType::Invalid {
                let types = [fieldtype2str(new_type).into(), fieldtype2str(right).into()];
                return Err(self.thd.my_error(errors::ER_INCOMPATIBLE_TYPE_AGG, &types));
            }
            new_type = merged;
            mixed_signs |= unsigned != self.base(arg).unsigned_flag;
            length = length.max(self.base(arg).max_length);
        }
        if mixed_signs && new_type.is_integer() {
            // A signed type takes the values of the unsigned one only if it is the next larger.
            unsigned = false;
            let too_small =
                |b: &ItemBase| b.unsigned_flag && (b.data_type == new_type || b.data_type == FieldType::Bit);
            if args.iter().any(|&a| too_small(self.base(a))) {
                new_type = match new_type {
                    FieldType::Tiny => FieldType::Short,
                    FieldType::Short => FieldType::Int24,
                    FieldType::Int24 => FieldType::Long,
                    FieldType::Long => FieldType::Longlong,
                    _ => FieldType::Newdecimal,
                };
            }
        }
        let fsp = |cx: &Self| {
            let decimals = args.iter().filter(|&&a| typed(cx, a)).map(|&a| cx.base(a).decimals);
            decimals.max().unwrap_or(0)
        };
        match new_type.real_type_to_type() {
            FieldType::Null => me.set_data_type_null(),
            FieldType::Bool => me.set_data_type_bool(),
            t if t.is_integer() => me.set_data_type_int(t, unsigned, length),
            FieldType::Newdecimal => self.aggregate_decimal_properties(me, args),
            t @ (FieldType::Float | FieldType::Double) => self.aggregate_float_properties(me, t, args),
            FieldType::Date => me.set_data_type_date(),
            FieldType::Time => me.set_data_type_time(fsp(self)),
            FieldType::Datetime => me.set_data_type_datetime(fsp(self)),
            FieldType::Timestamp => me.set_data_type_timestamp(fsp(self)),
            FieldType::Year => me.set_data_type_year(),
            FieldType::Bit => {
                let bits = args.iter().map(|&a| self.base(a).max_length).max().unwrap_or(0);
                me.set_data_type_bit(bits);
            }
            FieldType::Geometry => me.set_data_type_geometry(),
            FieldType::Json => me.set_data_type_json(),
            t => return self.aggregate_string_properties(me, t, name, args),
        }
        Ok(())
    }

    /// `time_precision`: how many digits of a second the item has as a time; a constant string is read for it.
    pub fn time_precision(&mut self, id: ItemId) -> Result<u8, Reported> {
        self.temporal_precision(id, true)
    }

    /// `datetime_precision`
    pub fn datetime_precision(&mut self, id: ItemId) -> Result<u8, Reported> {
        self.temporal_precision(id, false)
    }

    fn temporal_precision(&mut self, id: ItemId, time: bool) -> Result<u8, Reported> {
        let item = &self.items[id];
        let decimals = item.base.decimals.min(DATETIME_MAX_DECIMALS);
        let string = item.result_type() == ItemResult::String && !item.base.is_temporal();
        if !string || !self.may_evaluate_const(id) {
            return Ok(decimals);
        }
        let mut text = SqlString::default();
        if self.eval_const(&[id], |cx| cx.val_str(id, &mut text))?.is_none() {
            return Ok(decimals);
        }
        let mut t = MysqlTime::ZERO_DATETIME;
        let mut status = Default::default();
        let truncate = mysys::my_time::TIME_FRAC_TRUNCATE;
        let failed = if time {
            str_to_time(text.as_bytes(), text.charset(), &mut t, truncate, &mut status)
        } else {
            let failed = str_to_datetime(text.as_bytes(), text.charset(), &mut t, truncate, &mut status);
            propagate_datetime_overflow(self.thd, &mut status.warnings);
            failed
        };
        Ok(if failed {
            decimals
        } else {
            status.fractional_digits.min(DATETIME_MAX_DECIMALS as u32) as u8
        })
    }

    /// `agg_item_charsets_for_comparison`
    pub fn agg_for_comparison(&mut self, name: &str, args: &mut [ItemId]) -> Result<DTCollation, Reported> {
        self.agg_item_charsets(name, args, MY_COLL_FOR_COMPARISON)
    }

    /// `agg_item_charsets_for_string_result`
    pub fn agg_for_string_result(&mut self, name: &str, args: &mut [ItemId]) -> Result<DTCollation, Reported> {
        self.agg_item_charsets(name, args, MY_COLL_FOR_STRING_RESULT)
    }

    /// `simplify_string_args`: constants are converted into the collation, or it is an error that they cannot be.
    pub fn simplify_string_args(&mut self, coll: &DTCollation, args: &mut [ItemId]) -> Result<(), Reported> {
        if self.view_context_analysis {
            return Ok(());
        }
        for arg in args {
            let from = self.base(*arg).collation.collation;
            if !self.base(*arg).const_item() || !needs_conversion(1, from, Some(coll.collation)).0 {
                continue;
            }
            let mut value = SqlString::default();
            let new = if self.eval_const(&[*arg], |cx| cx.val_str(*arg, &mut value))?.is_none() {
                Item::null()
            } else {
                let mut converted = SqlString::default();
                let errors = converted.copy_converted(value.as_bytes(), value.charset(), coll.collation);
                if errors != 0 || value.charset() == my_charset_bin && !is_valid_string(&converted, coll.collation) {
                    return Err(self.report_conversion_error(&value, coll.collation));
                }
                Item::string(converted.into_vec(), coll.collation, coll.derivation)
            };
            *arg = self.items.add(new);
        }
        Ok(())
    }

    /// `reject_geometry_args`, then `reject_vector_args`.
    pub fn reject_geometry_vector(&mut self, name: &'static str, args: &[ItemId]) -> Result<(), Reported> {
        self.reject_args(name, args, FieldType::Geometry)?;
        self.reject_args(name, args, FieldType::Vector)
    }

    /// `unsupported_json_comparison`
    pub fn unsupported_json_comparison(&mut self, args: &[ItemId], message: &'static str) {
        if args.iter().any(|&a| self.base(a).data_type == FieldType::Json) {
            self.thd
                .push_warning(Severity::Warning, errors::ER_NOT_SUPPORTED_YET, &[message.into()]);
        }
    }

    pub fn result_type(&self, id: ItemId) -> ItemResult {
        self.items[id].result_type()
    }
}

/// `String::is_valid_string`, in this character set.
fn is_valid_string(s: &SqlString, cs: &CharsetInfo) -> bool {
    cs.validate_string(s.as_bytes()).is_none()
}

impl EvalContext<'_> {
    /// `eval_string_arg`: the item as a string in the character set `to`; one that has characters it cannot hold is an error.
    pub fn eval_string_arg(&mut self, to: &'static CharsetInfo, id: ItemId, out: &mut SqlString) -> Val<()> {
        let from = self.items[id].base.collation.collation;
        if needs_conversion(0, from, Some(to)).0 {
            let mut value = SqlString::default();
            if self.val_str(id, &mut value)?.is_none() {
                return Ok(None);
            }
            if out.copy_converted(value.as_bytes(), value.charset(), to) != 0 {
                return Err(self.report_conversion_error(&value, to));
            }
            return Ok(Some(()));
        }
        if self.val_str(id, out)?.is_none() {
            return Ok(None);
        }
        if to != my_charset_bin && from == my_charset_bin && !is_valid_string(out, to) {
            return Err(self.report_conversion_error(out, to));
        }
        out.set_charset(to);
        Ok(Some(()))
    }

    /// `report_conversion_error`
    pub fn report_conversion_error(&mut self, value: &SqlString, to: &'static CharsetInfo) -> Reported {
        report_conversion_error(self.thd, value, to)
    }

    /// `check_well_formed_result`: a string that is not one in its character set raises a warning; cut there when `truncate`, or NULL in strict mode.
    pub fn check_well_formed_result(&mut self, s: &mut SqlString, send_error: bool, truncate: bool) -> Val<()> {
        let cs = s.charset();
        let Some((valid, length_error)) = cs.validate_string(s.as_bytes()) else {
            return Ok(Some(()));
        };
        let rest = &s.as_bytes()[valid..];
        let hex: String = rest.iter().take(3).map(|b| format!("{b:02X}")).collect();
        let args = [cs.csname.into(), hex.as_str().into()];
        if send_error && length_error {
            return Err(self.thd.my_error(errors::ER_INVALID_CHARACTER_STRING, &args));
        }
        self.thd
            .push_warning(Severity::Warning, errors::ER_INVALID_CHARACTER_STRING, &args);
        self.thd.check_error()?;
        if truncate && length_error {
            if self.is_strict_mode() {
                return Ok(None);
            }
            s.truncate(valid);
        }
        Ok(Some(()))
    }
}

/// What `THD::convert_string` warns of: characters that became `?`.
pub fn warn_conversion(thd: &mut session::Thd, value: &[u8], from: &CharsetInfo, to: &CharsetInfo) {
    let shown = strings::convert_to_printable(32, value, from, 6);
    let args = [(&shown).into(), from.csname.into(), to.csname.into()];
    let text = session::message(errors::ER_CANNOT_CONVERT_STRING, thd.message_language, &args);
    thd.push_warning_text(Severity::Warning, errors::ER_INVALID_CHARACTER_STRING, text);
}

/// `report_conversion_error`
pub fn report_conversion_error(thd: &mut session::Thd, value: &SqlString, to: &'static CharsetInfo) -> Reported {
    let from = value.charset();
    let printable = strings::convert_to_printable(32, value.as_bytes(), from, 6);
    let args = [(&printable).into(), from.csname.into(), to.csname.into()];
    thd.my_error(errors::ER_CANNOT_CONVERT_STRING, &args)
}
