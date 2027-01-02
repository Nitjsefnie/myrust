// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc (save_in_field, stored_field_cmp_to_item), sql/item_timefunc.cc.

//! Items stored in columns: an item gives a [`ToStore`], and `handler` stores it.

use crate::arg_comparator::get_date_from_str;
use crate::eval::column;
use crate::*;
use handler::TypeConversionStatus as Status;
use handler::{Field, FieldType, ItemResult, Record, json_error};
pub use handler::{
    Saving, ToStore, field_conv, fields_are_memcpyable, set_field_to_null, set_field_to_null_with_conversions,
};
use handler::{read_field, store_default};
use mysys::my_time::*;
use session::{CheckFields, Reported};
use std::cell::RefCell;

/// The record a value is stored in.
pub enum Place<'r> {
    /// `record[n]` of a table of the statement.
    Table(TableId, usize),
    /// One that no item reads: the buffer of a key.
    Row(&'r mut Record),
    /// That of a variable of a stored program, which the value may read, too.
    Cell(&'r RefCell<Record>),
}

impl EvalContext<'_> {
    /// `Item::save_in_field`: stores the value of the item in a field. The warning or error stands in the diagnostics area by then.
    pub fn save_in_field(&mut self, id: ItemId, to: &Field, place: Place, how: Saving) -> Status {
        let mut buf = Buf::new();
        let target = match place {
            Place::Table(table, record) => Some((table, record)),
            Place::Row(_) | Place::Cell(_) => None,
        };
        let value = match self.read_to_save(id, to, target, &mut buf) {
            Ok(value) => value,
            // An error that IGNORE has made a warning leaves NULL.
            Err(_) if !self.is_error() => ToStore::Null,
            Err(_) => return Status::ErrBadValue,
        };
        let status = if matches!(value, ToStore::Default) {
            let (table, record) = target.expect("only a table has default values");
            let share = self.tables[table].share.clone();
            store_default(
                self.thd,
                to,
                &mut self.tables[table].record[record],
                &share.default_values,
            )
        } else {
            match place {
                Place::Table(table, record) => {
                    value.store(self.thd, to, &mut self.tables[table].record[record], &buf, how)
                }
                Place::Row(row) => value.store(self.thd, to, row, &buf, how),
                Place::Cell(row) => value.store(self.thd, to, &mut row.borrow_mut(), &buf, how),
            }
        };
        let status = if status == Status::Ok && self.is_error() {
            Status::ErrBadValue
        } else {
            status
        };
        self.after_saving(id, to, &buf, status)
    }

    /// `save_in_field_no_warnings`
    pub fn save_in_field_no_warnings(&mut self, id: ItemId, to: &Field, place: Place, no_conversions: bool) -> Status {
        let (mode, check) = (self.thd.variables.sql_mode, self.thd.check_for_truncated_fields);
        self.thd.variables.sql_mode &= !(session::MODE_NO_ZERO_IN_DATE
            | session::MODE_NO_ZERO_DATE
            | session::MODE_STRICT_ALL_TABLES
            | session::MODE_STRICT_TRANS_TABLES);
        self.thd.check_for_truncated_fields = CheckFields::Ignore;
        let how = Saving {
            no_conversions,
            next_number: None,
        };
        let status = self.save_in_field(id, to, place, how);
        self.thd.variables.sql_mode = mode;
        self.thd.check_for_truncated_fields = check;
        status
    }

    /// `Item_cache_str::save_in_field_inner`: a key of BINARY that a shorter VARBINARY was put in would find rows it is not equal to.
    fn after_saving(&self, id: ItemId, to: &Field, buf: &SqlString, status: Status) -> Status {
        if let ItemKind::Cache(c) = &self.items[id].kind
            && to.field_type() == FieldType::String
            && let ItemKind::Field(_) = self.items[c.example].kind
            && self.items[c.example].base.data_type == FieldType::Varchar
            && self.items[c.example].base.collation.collation == my_charset_bin
            && !matches!(&*c.value.borrow(), Some(CachedValue::Null))
            && buf.len() < to.field_length as usize
        {
            return Status::WarnOutOfRange;
        }
        status
    }

    /// What of the item goes into the field, to be stored by the caller.
    pub(crate) fn value_to_save(&mut self, id: ItemId, to: &Field, buf: &mut SqlString) -> Result<ToStore, Reported> {
        self.read_to_save(id, to, None, buf)
    }

    /// The first half of `save_in_field_inner`. `target`: which record of which table the field stands in.
    fn read_to_save(
        &mut self,
        id: ItemId,
        to: &Field,
        target: Option<(TableId, usize)>,
        buf: &mut SqlString,
    ) -> Result<ToStore, Reported> {
        let items = self.items;
        let Item { base: me, kind } = &items[id];
        match kind {
            ItemKind::Field(_) | ItemKind::DefaultValue(Some(_)) | ItemKind::InsertValue(_) => {
                let Some((from, row)) = column(self.tables, self.services, items, kind) else {
                    return Ok(ToStore::Null);
                };
                if let (ItemKind::Field(f), Some((table, 0))) = (kind, target)
                    && f.table == Some(table)
                    && f.field_index == to.field_index
                {
                    return Ok(ToStore::Same);
                }
                read_field(self.thd, to, from, row, buf)
            }
            ItemKind::SpLocal { .. } | ItemKind::TriggerField { .. } => {
                let frame = SpFrame::of(self.thd).expect("a stored program runs");
                let (from, row) = frame.column(kind);
                match from.is_null(&row) {
                    true => Ok(ToStore::Null),
                    false => read_field(self.thd, to, from, &row, buf),
                }
            }
            ItemKind::DefaultValue(None) => Ok(ToStore::Default),
            ItemKind::Null => Ok(ToStore::Null),
            _ if me.data_type == FieldType::Json => self.read_json(id, to, buf),
            ItemKind::HexBin(s) => {
                buf.copy_from(s.as_bytes(), s.charset());
                Ok(if to.result_type() == ItemResult::String {
                    ToStore::Str(me.collation.collation)
                } else {
                    ToStore::HexNumber
                })
            }
            ItemKind::Literal(l) => {
                if let Some(origin) = l.converted_from {
                    return self.read_to_save(origin, to, target, buf);
                }
                Ok(match &l.value {
                    CachedValue::Null => ToStore::PlainNull,
                    v => v.to_store(me, false, buf),
                })
            }
            ItemKind::Param(p) => {
                let value = p.value.borrow();
                Ok(match value.as_ref() {
                    None | Some(CachedValue::Null) => ToStore::Null,
                    Some(CachedValue::Int(v)) => ToStore::Int(*v, p.unsigned_actual.get()),
                    Some(CachedValue::String(s)) => {
                        buf.copy_from(s.as_bytes(), s.charset());
                        ToStore::Str(s.charset())
                    }
                    Some(CachedValue::Time(t)) => ToStore::Time(*t, t.actual_decimals() as u8),
                    Some(CachedValue::Datetime(v)) => ToStore::Datetime(*v, 0),
                    Some(v) => v.to_store(me, false, buf),
                })
            }
            ItemKind::Ref(r) => {
                if self.is_null_row(r) {
                    return Ok(ToStore::Null);
                }
                self.read_to_save(items.ref_item(r), to, target, buf)
            }
            ItemKind::ValuesColumn(r) | ItemKind::NameConst { value: r, .. } => self.read_to_save(*r, to, target, buf),
            ItemKind::Func(f) => match f.imp.to_store(self, me, &f.args, to, buf)? {
                Some(value) => Ok(value),
                None => self.read_generic(id, buf),
            },
            _ => self.read_generic(id, buf),
        }
    }

    /// `Item::save_in_field_inner` of an item of type JSON: as the column's type can be made of it.
    fn read_json(&mut self, id: ItemId, to: &Field, buf: &mut SqlString) -> Result<ToStore, Reported> {
        let me = &self.items[id].base;
        let value = match to.field_type() {
            FieldType::Json => {
                let mut document = Buf::new();
                let Some(value) = self.val_json(id, &mut document)? else {
                    return Ok(ToStore::PlainNull);
                };
                let written = value.get().to_binary(buf.clear());
                buf.set_charset(my_charset_bin);
                written.map_err(|e| json_error(self.thd, e))?;
                Some(ToStore::Json)
            }
            FieldType::Time => self.val_time(id)?.map(|v| ToStore::Time(v, me.decimals)),
            FieldType::Date | FieldType::Newdate => self.val_date(id, 0)?.map(ToStore::Date),
            FieldType::Datetime | FieldType::Timestamp => self.val_datetime(id, 0)?.map(|v| ToStore::Datetime(v, 6)),
            FieldType::Newdecimal => self.val_decimal(id)?.map(ToStore::Decimal),
            FieldType::Float | FieldType::Double => self.val_real(id)?.map(ToStore::Real),
            t if t.is_integer() => self.val_int(id)?.map(|v| ToStore::Int(v, me.unsigned_flag)),
            _ => {
                let cs = me.collation.collation;
                self.val_str(id, buf)?.map(|()| ToStore::Str(cs))
            }
        };
        self.thd.check_error()?;
        Ok(value.unwrap_or(ToStore::Null))
    }

    /// `Item::save_in_field_inner`: in the type the item is computed in, dates and times as text.
    fn read_generic(&mut self, id: ItemId, buf: &mut SqlString) -> Result<ToStore, Reported> {
        let item = &self.items[id];
        let value = match item.result_type() {
            ItemResult::String => {
                let cs = item.base.collation.collation;
                let some = self.val_str(id, buf)?;
                // Only text is not stored after a warning that has become an error; a number adds its own.
                self.thd.check_error()?;
                some.map(|()| ToStore::Str(cs))
            }
            ItemResult::Real => self.val_real(id)?.map(ToStore::Real),
            ItemResult::Decimal => self.val_decimal(id)?.map(ToStore::Decimal),
            _ => {
                let unsigned = item.base.unsigned_flag;
                self.val_int(id)?.map(|v| ToStore::Int(v, unsigned))
            }
        };
        Ok(value.unwrap_or(ToStore::Null))
    }

    /// `stored_field_cmp_to_item`: how the value in the field compares with the item it was stored from.
    pub fn stored_field_cmp_to_item(
        &mut self,
        field: &Field,
        row: &Record,
        id: ItemId,
    ) -> Result<std::cmp::Ordering, Reported> {
        use std::cmp::Ordering::Equal;
        let items = self.items;
        let item = &items[id];
        let field_type = field.field_type();
        if field_type == FieldType::Time && item.base.data_type == FieldType::Time {
            let a = field.val_time(self.thd, row)?;
            let b = self.val_time(id)?;
            return Ok(a
                .zip(b)
                .map_or(Equal, |(a, b)| a.for_comparison().cmp(&b.for_comparison())));
        }
        if field_type.is_temporal_with_date() && item.base.is_temporal() {
            let a = field.val_date_temporal(self.thd, row, false);
            let b = self.val_date_temporal(id)?.unwrap_or(0);
            return Ok(a.cmp(&b));
        }
        match item_cmp_type(field.result_type(), item.result_type()) {
            ItemResult::String => {
                let mut value = Buf::new();
                if self.val_str(id, &mut value)?.is_none() {
                    return Ok(Equal);
                }
                if field_type.is_temporal_with_date() {
                    let a = field
                        .val_datetime(self.thd, row, 0)?
                        .unwrap_or(MysqlTime::ZERO_DATETIME);
                    let name = Some(field.field_name.as_bytes());
                    let b = get_date_from_str(self.thd, &value, field_type, name)?;
                    return Ok(TIME_to_longlong_datetime_packed(&a).cmp(&b.unwrap_or(0)));
                }
                let mut stored = Buf::new();
                field.val_str_into(self.thd, row, &mut stored)?;
                Ok(strings::sortcmp(&stored, &value, field.charset).cmp(&0))
            }
            ItemResult::Int | ItemResult::Row => Ok(Equal),
            ItemResult::Decimal => {
                let Some(b) = self.val_decimal(id)? else {
                    return Ok(Equal);
                };
                let a = field.val_decimal(self.thd, row)?;
                Ok(mysys::my_decimal::my_decimal_cmp(&a, &b))
            }
            ItemResult::Real => {
                let Some(b) = self.val_real(id)? else {
                    return Ok(Equal);
                };
                Ok(field.val_real(self.thd, row)?.partial_cmp(&b).unwrap_or(Equal))
            }
        }
    }
}

impl CachedValue {
    /// The value as it is stored, `item`'s type telling sign and decimals.
    pub(crate) fn to_store(&self, item: &ItemBase, unsigned: bool, buf: &mut SqlString) -> ToStore {
        match self {
            CachedValue::Null => ToStore::Null,
            CachedValue::Int(v) => ToStore::Int(*v, unsigned || item.unsigned_flag),
            CachedValue::Real(v) => ToStore::Real(*v),
            CachedValue::Decimal(v) => ToStore::Decimal(*v),
            CachedValue::String(s) => {
                buf.copy_from(s.as_bytes(), s.charset());
                ToStore::Str(item.collation.collation)
            }
            CachedValue::Json(_) => unreachable!("read_generic takes JSON"),
            CachedValue::Date(d) => ToStore::Date(*d),
            CachedValue::Time(t) => ToStore::Time(*t, item.decimals),
            CachedValue::Datetime(dt) => ToStore::Datetime(*dt, item.decimals),
        }
    }
}
