// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc (Item_param).

//! Parameters of prepared statements. Resolving gives a parameter a type (`propagate_type`); an execution gives it a value of some type
//! (`set`), which `convert_value` turns into the resolved one where it can.

use crate::*;
use handler::FieldType;
use mysys::decimal::{E_DEC_ERROR, E_DEC_OK};
use mysys::my_time::{
    MysqlTimeStatus, TimestampType, check_datetime_range, int_to_datetime, int_to_time, set_zero_time,
};
use mysys::sql_time::*;
use session::sql_time::*;
use session::{Reported, Thd};
use std::cell::{Cell, RefCell};
use strings::{CharsetInfo, StrNum};

impl Item {
    /// `Item_param`: a `?` at this place of the statement.
    pub fn param(pos_in_query: u32) -> Item {
        let mut base = ItemBase {
            nullable: true,
            used_tables: INNER_TABLE_BIT,
            ..Default::default()
        };
        base.item_name.set(b"?");
        Item {
            base,
            kind: ItemKind::Param(ItemParam {
                pos_in_query,
                value: RefCell::new(None),
                unsigned_actual: Cell::new(false),
                collation_source: Cell::new(my_charset_bin),
                collation_actual: Cell::new(my_charset_bin),
                type_pinned: false,
                json_as_scalar: false,
                type_inherited: false,
            }),
        }
    }
}

impl Item {
    /// The value of an execution: a text keeps its character set.
    pub fn bind_param(&mut self, value: &CachedValue, unsigned: bool) {
        let ItemKind::Param(param) = &self.kind else {
            unreachable!("the caller has a parameter");
        };
        if let CachedValue::String(s) = value {
            param.collation_source.set(s.charset());
            param.collation_actual.set(s.charset());
        }
        param.set(value.clone(), unsigned);
    }
}

impl ItemParam {
    /// `data_type_actual`
    pub fn data_type_actual(&self) -> FieldType {
        match &*self.value.borrow() {
            None => FieldType::Invalid,
            Some(v) => match v {
                CachedValue::Null => FieldType::Null,
                CachedValue::Int(_) => FieldType::Longlong,
                CachedValue::Real(_) => FieldType::Double,
                CachedValue::Decimal(_) => FieldType::Newdecimal,
                CachedValue::String(_) => FieldType::Varchar,
                CachedValue::Date(_) => FieldType::Date,
                CachedValue::Time(_) => FieldType::Time,
                CachedValue::Datetime(_) => FieldType::Datetime,
                CachedValue::Json(_) => FieldType::Json,
            },
        }
    }

    /// `reset`: it has no value again.
    pub fn reset(&self) {
        *self.value.borrow_mut() = None;
    }

    /// `set_null`, `set_int` and the others, for all but strings.
    pub fn set(&self, value: CachedValue, unsigned: bool) {
        self.unsigned_actual.set(unsigned);
        *self.value.borrow_mut() = Some(value);
    }

    /// `set_str`: the bytes as they came, in the character set of the client (`collation_source`). `me` is the base of its item.
    pub fn set_str(&self, thd: &Thd, me: &ItemBase, value: &[u8]) {
        let connection = strings::find_by_id(thd.variables.collation_connection.0 as u32);
        let actual = if self.collation_source.get() == my_charset_bin {
            my_charset_bin
        } else if me.collation.collation != my_charset_bin {
            me.collation.collation
        } else {
            connection.expect("the variable holds a collation")
        };
        self.collation_actual.set(actual);
        *self.value.borrow_mut() = Some(CachedValue::String(SqlString::from_bytes(value, my_charset_bin)));
    }

    /// `set_time(Datetime_val *, type)`: a date and time as it came over the binary protocol.
    pub fn set_datetime(
        &self,
        thd: &mut Thd,
        me: &ItemBase,
        dt: &DatetimeVal,
        time_type: TimestampType,
    ) -> Result<(), Reported> {
        let mut dt = MysqlTime { time_type, ..*dt };
        if check_datetime_range(&dt) {
            let shown = ErrConvString::from_time(&dt, me.decimals as u32);
            make_truncated_value_warning(thd, session::Severity::Warning, &shown, time_type, None)?;
            set_zero_time(&mut dt, TimestampType::Error);
        }
        self.set_temporal(dt);
        Ok(())
    }

    fn set_temporal(&self, dt: MysqlTime) {
        self.set(
            match dt.time_type {
                TimestampType::Date => CachedValue::Date(DateVal::from(&dt)),
                TimestampType::Time => CachedValue::Time(TimeVal::from(&dt)),
                _ => CachedValue::Datetime(dt),
            },
            false,
        );
    }

    /// `convert_value`: turns the value into the type that resolving gave the parameter, if that loses nothing. If it cannot, the value stays
    /// and the statement has to be prepared anew.
    pub fn convert_value(&self, thd: &mut Thd, me: &ItemBase) -> Result<(), Reported> {
        let wants_date = matches!(me.data_type, FieldType::Date | FieldType::Datetime);
        let wants_time = me.data_type == FieldType::Time;
        let truncate = thd.is_fsp_truncate_mode();
        let value = self.value.borrow().clone();
        let mut dt = MysqlTime::ZERO_DATETIME;
        let mut warnings = 0;
        match value {
            Some(CachedValue::Int(v)) if wants_date => {
                if int_to_datetime(v, &mut dt, 0, &mut warnings) != -1 && warnings == 0 {
                    self.set_temporal(dt);
                }
            }
            Some(CachedValue::Int(v)) if wants_time => {
                if !int_to_time(v, &mut dt, &mut warnings) && warnings == 0 {
                    self.set_temporal(dt);
                }
            }
            Some(CachedValue::Decimal(v)) if wants_date => {
                if let Some(dt) = decimal_to_datetime(&v, 0) {
                    self.set_temporal(dt);
                }
            }
            Some(CachedValue::Decimal(v)) if wants_time => {
                if let Some(t) = decimal_to_time(&v, truncate) {
                    self.set(CachedValue::Time(t), false);
                }
            }
            Some(CachedValue::Real(v)) if wants_date => {
                if let Some(dt) = double_to_datetime(v, 0) {
                    self.set_temporal(dt);
                }
            }
            Some(CachedValue::Real(v)) if wants_time => {
                if let Some((t, false)) = double_to_time(v, truncate) {
                    self.set(CachedValue::Time(t), false);
                }
            }
            Some(CachedValue::String(s)) => return self.convert_string(thd, me, s),
            _ => {}
        }
        Ok(())
    }

    fn convert_string(&self, thd: &mut Thd, me: &ItemBase, mut s: SqlString) -> Result<(), Reported> {
        let (source, actual) = (self.collation_source.get(), self.collation_actual.get());
        match me.data_type {
            FieldType::Date | FieldType::Datetime | FieldType::Time => {
                s.set_charset(source);
                let mut status = MysqlTimeStatus::default();
                let mut dt = MysqlTime::ZERO_DATETIME;
                let failed = if me.data_type == FieldType::Time {
                    str_to_time(s.as_bytes(), s.charset(), &mut dt, 0, &mut status)
                } else {
                    str_to_datetime(s.as_bytes(), s.charset(), &mut dt, 0, &mut status)
                };
                if !failed && status.warnings == 0 {
                    if dt.time_type == TimestampType::DatetimeTz {
                        convert_time_zone_displacement(thd, &mut dt)?;
                    }
                    self.set_temporal(dt);
                    return Ok(());
                }
            }
            _ if me.result_type() != handler::ItemResult::String => {
                if let Some((value, unsigned)) = number_of(me, source, s.as_bytes()) {
                    self.set(value, unsigned);
                    return Ok(());
                }
            }
            _ if strings::needs_conversion(0, source, Some(actual)).0 => {
                let mut converted = SqlString::default();
                if converted.copy_converted(s.as_bytes(), source, actual) != 0 {
                    let names = [source.m_coll_name.into(), actual.m_coll_name.into(), "parameter".into()];
                    return Err(thd.my_error(errors::ER_IMPOSSIBLE_STRING_CONVERSION, &names));
                }
                s = converted;
            }
            _ => s.set_charset(actual),
        }
        *self.value.borrow_mut() = Some(CachedValue::String(s));
        Ok(())
    }
}

/// A string for a parameter that is a number: an integer if it is one and fits, else a decimal, else a double.
fn number_of(me: &ItemBase, cs: &'static CharsetInfo, s: &[u8]) -> Option<(CachedValue, bool)> {
    let only_spaces = |rest: &[u8]| cs.scan(rest, strings::Sequence::Spaces) == rest.len();
    let integer = me.result_type() == handler::ItemResult::Int && me.data_type != FieldType::Bit;
    if integer {
        let mysys::my_strtoll10::Strtoll10 { value, end, error } = cs.strtoll10(s);
        let fits = if me.unsigned_flag {
            error == 0
        } else {
            error <= 0 && value >= 0
        };
        if fits && only_spaces(&s[end..]) {
            return Some((CachedValue::Int(value), me.unsigned_flag));
        }
    }
    if integer || me.data_type == FieldType::Newdecimal {
        let mut d = MyDecimal::default();
        if strings::str2my_decimal(&mut (), E_DEC_ERROR, s, cs, &mut d) == E_DEC_OK {
            return Some((CachedValue::Decimal(d), false));
        }
    }
    let StrNum { value, end, error } = cs.strntod(s);
    (error == 0 && end > 0 && only_spaces(&s[end..])).then_some((CachedValue::Real(value), false))
}
