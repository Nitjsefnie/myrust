// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field_conv.cc, sql/item.cc (save_in_field, stored_field_cmp_to_item), sql/item_timefunc.cc.

//! Items and columns stored in columns. MySQL writes into a field while it reads the item. Here reading comes first and gives a [`ToStore`], since
//! both may lie in the same row.

use crate::arg_comparator::get_date_from_str;
use crate::eval::column;
use crate::*;
use handler::TypeConversionStatus as Status;
use handler::{Field, FieldType, ItemResult, Record};
use mysys::my_time::*;
use session::sql_time::*;
use session::{CheckFields, Reported, Severity, Thd};
use std::cell::Cell;
use strings::CharsetInfo;

/// The record a value is stored in.
pub enum Place<'r> {
    /// `record[n]` of a table of the statement.
    Table(TableId, usize),
    /// One that no item reads: the buffer of a key.
    Row(&'r mut Record),
}

/// `no_conversions` of `save_in_field`, and what `TABLE` says about the AUTO_INCREMENT column.
#[derive(Clone, Copy, Default)]
pub struct Saving<'a> {
    /// A NULL that does not fit is an error without a message, instead of the default value of the type.
    pub no_conversions: bool,
    /// The field is `TABLE::next_number_field`: this cell is `autoinc_field_has_explicit_non_null_value`, which a NULL turns off.
    pub next_number: Option<&'a Cell<bool>>,
}

/// What an item leaves in a field. Bytes and text stand in the buffer that was given beside it.
#[derive(Debug)]
pub enum ToStore {
    /// It lies there already.
    Same,
    /// NULL, by `set_field_to_null_with_conversions`.
    Null,
    /// NULL, by `set_field_to_null`.
    PlainNull,
    /// The bytes of a field that lies in its record as the other does.
    Image,
    /// The value of an ENUM that is none (0).
    EnumZero,
    Int(i64, bool),
    Real(f64),
    Decimal(MyDecimal),
    Str(&'static CharsetInfo),
    Time(TimeVal, u8),
    Date(DateVal),
    Datetime(DatetimeVal, u8),
    /// The moment the statement began.
    Now,
    /// `DEFAULT`
    Default,
    /// Bytes in hexadecimal, for a number.
    HexNumber,
}

/// `set_field_to_null`
pub fn set_field_to_null(thd: &mut Thd, field: &Field, row: &mut Record) -> Status {
    if field.is_nullable() || field.is_tmp_nullable(row) {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    let _ = field.reset(row);
    match thd.check_for_truncated_fields {
        CheckFields::Warn => {
            field.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
            Status::Ok
        }
        CheckFields::Ignore => Status::Ok,
        CheckFields::ErrorForNull => bad_null(thd, field, errors::ER_BAD_NULL_ERROR),
    }
}

fn bad_null(thd: &mut Thd, field: &Field, code: u32) -> Status {
    let _ = thd.my_error(code, &[(&field.field_name).into()]);
    Status::ErrNullConstraintViolation
}

/// `set_field_to_null_with_conversions`
pub fn set_field_to_null_with_conversions(thd: &mut Thd, field: &Field, row: &mut Record, how: Saving) -> Status {
    if field.is_nullable() {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    if how.no_conversions {
        return Status::ErrNullConstraintViolation;
    }
    if field.field_type() == FieldType::Timestamp && !thd.variables.explicit_defaults_for_timestamp {
        if field.is_gcol() {
            return bad_null(thd, field, errors::ER_BAD_NULL_ERROR);
        }
        field.store_now(thd, row);
        return Status::Ok;
    }
    let _ = field.reset(row);
    if let Some(explicit) = how.next_number {
        explicit.set(false);
        return Status::Ok;
    }
    if field.is_tmp_nullable(row) {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    if field.field_type() == FieldType::Geometry {
        return bad_null(thd, field, errors::ER_BAD_NULL_ERROR_NOT_IGNORED);
    }
    if thd.check_for_truncated_fields == CheckFields::ErrorForNull {
        return bad_null(thd, field, errors::ER_BAD_NULL_ERROR);
    }
    if thd.check_for_truncated_fields == CheckFields::Warn {
        field.set_warning(thd, Severity::Warning, errors::ER_BAD_NULL_ERROR, 1);
    }
    if field.field_type() == FieldType::Blob {
        return field.store_str(thd, row, b"", field.charset);
    }
    Status::Ok
}

/// `fields_are_memcpyable`: the bytes of one are the value of the other.
pub fn fields_are_memcpyable(thd: &Thd, to: &Field, from: &Field) -> bool {
    use FieldType::*;
    let real_type = to.real_type();
    if real_type != from.real_type() || to.is_array() || from.is_array() || to.is_blob() {
        return false;
    }
    if matches!(real_type, Varchar | Enum | Set | Bit)
        || to.charset != from.charset
        || to.pack_length() != from.pack_length()
        || to.is_unsigned() != from.is_unsigned()
    {
        return false;
    }
    if real_type == Newdecimal && (to.field_length != from.field_length || to.dec != from.dec) {
        return false;
    }
    let to_type = to.field_type();
    if to_type.is_temporal_with_time() && to.dec != from.dec {
        return false;
    }
    let modes = session::MODE_NO_ZERO_IN_DATE | session::MODE_NO_ZERO_DATE | session::MODE_INVALID_DATES;
    if thd.variables.sql_mode & modes != 0 {
        if matches!(to_type, Date | Datetime) {
            return false;
        }
        if thd.variables.explicit_defaults_for_timestamp && to_type == Timestamp {
            return false;
        }
    }
    true
}

/// `field_conv`, without storing: the value of a field that is not NULL, as another takes it.
fn read_field(thd: &mut Thd, to: &Field, from: &Field, row: &Record, buf: &mut SqlString) -> Result<ToStore, Reported> {
    use FieldType::*;
    let ok = Ok::<ToStore, Reported>;
    if fields_are_memcpyable(thd, to, from) {
        let at = from.offset as usize;
        buf.copy_from(&row.buf[at..at + from.pack_length() as usize], my_charset_bin);
        return ok(ToStore::Image);
    }
    let (from_type, to_type) = (from.field_type(), to.field_type());
    let (from_real, to_real) = (from.real_type(), to.real_type());
    if (to_real, from_real) == (Varchar, Varchar)
        && to.charset == from.charset
        && to.length_bytes() == from.length_bytes()
    {
        // `copy_field_varstring`: what is cut are characters without a look at what they are.
        let data = from.string_data(row);
        let room = to.row_pack_length() as usize;
        let mut length = data.len();
        if from.row_pack_length() > to.row_pack_length() {
            length = if from.charset.mbmaxlen != 1 {
                from.charset
                    .well_formed_len(data, room / from.charset.mbmaxlen as usize)
                    .0
            } else {
                length.min(room)
            };
            if length < data.len() && thd.check_for_truncated_fields != CheckFields::Ignore {
                to.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
            }
        }
        buf.copy_from(&data[..length], from.charset);
        return ok(ToStore::Str(from.charset));
    }
    let temporal = |t: FieldType| t.is_temporal() && t != Year;
    let number = matches!(
        to.result_type(),
        ItemResult::Int | ItemResult::Real | ItemResult::Decimal
    );
    if to_type == Blob {
        from.val_str_into(thd, row, buf)?;
        return ok(ToStore::Str(from.charset));
    }
    if (from_real, to_real) == (Enum, Enum) && from.val_int(thd, row)? == 0 {
        return ok(ToStore::EnumZero);
    }
    if temporal(from_type) && to.result_type() == ItemResult::Int {
        return ok(match from_type {
            Time => {
                let time = from.val_time(thd, row)?.unwrap_or_default();
                let nr = if thd.is_fsp_truncate_mode() {
                    time.to_int_truncated()
                } else {
                    time.to_int_rounded()
                };
                ToStore::Int(nr, false)
            }
            Date => ToStore::Date(from.val_date(thd, row, 0)?.unwrap_or_default()),
            _ => {
                let dt = from.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
                let mut warnings = 0;
                let nr = if thd.is_fsp_truncate_mode() {
                    TIME_to_ulonglong_datetime(&dt)
                } else {
                    TIME_to_ulonglong_datetime_round(&dt, &mut warnings)
                };
                propagate_datetime_overflow(thd, &mut warnings);
                ToStore::Int(nr as i64, false)
            }
        });
    }
    if temporal(from_type) && number {
        return ok(ToStore::Decimal(from.val_decimal(thd, row)?));
    }
    if temporal(from_type) && temporal(to_type) {
        return ok(match from_type {
            Time => ToStore::Time(from.val_time(thd, row)?.unwrap_or_default(), from.dec),
            Date => ToStore::Date(from.val_date(thd, row, 0)?.unwrap_or_default()),
            _ => {
                let dt = from.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
                ToStore::Datetime(dt, 0)
            }
        });
    }
    let numbered = matches!(from_real, Enum | Set);
    if from.result_type() == ItemResult::String && (to.result_type() == ItemResult::String || !numbered) {
        from.val_str_into(thd, row, buf)?;
        return ok(ToStore::Str(from.charset));
    }
    ok(match from.result_type() {
        ItemResult::Real => ToStore::Real(from.val_real(thd, row)?),
        ItemResult::Decimal => ToStore::Decimal(from.val_decimal(thd, row)?),
        _ => ToStore::Int(from.val_int(thd, row)?, from.flags & handler::UNSIGNED_FLAG != 0),
    })
}

impl ToStore {
    /// Stores it: the second half of every `save_in_field_inner`.
    pub fn store(self, thd: &mut Thd, to: &Field, row: &mut Record, buf: &SqlString, how: Saving) -> Status {
        match self {
            ToStore::Same => return Status::Ok,
            ToStore::Null => return set_field_to_null_with_conversions(thd, to, row, how),
            ToStore::PlainNull => return set_field_to_null(thd, to, row),
            ToStore::Default => unreachable!("only a table has default values"),
            _ => to.set_notnull(row),
        }
        match self {
            ToStore::Int(nr, unsigned) => to.store_int(thd, row, nr, unsigned),
            ToStore::Real(nr) => to.store_real(thd, row, nr),
            ToStore::Decimal(value) => to.store_decimal(thd, row, &value),
            ToStore::Str(cs) => to.store_str(thd, row, buf.as_bytes(), cs),
            ToStore::Time(time, dec) => to.store_time(thd, row, time, dec),
            ToStore::Date(date) => to.store_date(thd, row, date),
            ToStore::Datetime(dt, dec) => to.store_datetime(thd, row, &dt, dec),
            ToStore::Now => {
                to.store_now(thd, row);
                Status::Ok
            }
            ToStore::Image => {
                let at = to.offset as usize;
                row.buf[at..at + buf.len()].copy_from_slice(buf.as_bytes());
                Status::Ok
            }
            ToStore::EnumZero => {
                to.store_type(row, 0);
                Status::Ok
            }
            ToStore::HexNumber => store_hex_number(thd, to, row, buf.as_bytes()),
            _ => unreachable!("done above"),
        }
    }
}

/// `Item_default_value::save_in_field_inner` of a bare `DEFAULT`. A default that is an expression is the caller's: it owns the items of the table.
fn store_default(thd: &mut Thd, to: &Field, row: &mut Record, default_values: &Record) -> Status {
    let has = |flag| to.flags & flag != 0;
    if has(handler::NO_DEFAULT_VALUE_FLAG) && to.default_val_expr.is_none() && to.real_type() != FieldType::Enum {
        if to.reset(row) != Status::Ok {
            let _ = thd.my_error(errors::ER_CANT_CREATE_GEOMETRY_OBJECT, &[]);
            return Status::ErrBadValue;
        }
        let args = [(&to.field_name).into()];
        thd.push_warning(Severity::Warning, errors::ER_NO_DEFAULT_FOR_FIELD, &args);
        return Status::ErrBadValue;
    }
    to.set_default(thd, row, default_values);
    to.validate_stored_val(thd, row)
}

/// `Item_hex_string::save_in_field_inner` for a number.
fn store_hex_number(thd: &mut Thd, to: &Field, row: &mut Record, bytes: &[u8]) -> Status {
    let unsigned = to.is_unsigned();
    if bytes.is_empty() {
        let _ = to.reset(row);
        return Status::WarnOutOfRange;
    }
    let nr = bytes.iter().fold(0, |v, &b| v << 8 | b as u64);
    let fits = bytes.len() <= 8 && (unsigned || nr <= i64::MAX as u64);
    if fits {
        return to.store_int(thd, row, nr as i64, true);
    }
    let largest = if unsigned { u64::MAX } else { i64::MAX as u64 };
    let status = to.store_int(thd, row, largest as i64, true);
    if status == Status::Ok {
        to.set_warning(thd, Severity::Warning, errors::ER_WARN_DATA_OUT_OF_RANGE, 1);
        return Status::WarnOutOfRange;
    }
    status
}

/// `field_conv` of a field that may be NULL, as `Copy_field` and `Item_field::save_in_field_inner` do it, between two rows.
pub fn field_conv(
    thd: &mut Thd,
    to: &Field,
    to_row: &mut Record,
    from: &Field,
    from_row: &Record,
    how: Saving,
) -> Status {
    let mut buf = Buf::new();
    let value = if from.is_null(from_row) {
        Ok(ToStore::Null)
    } else {
        read_field(thd, to, from, from_row, &mut buf)
    };
    match value {
        Ok(value) => value.store(thd, to, to_row, &buf, how),
        Err(_) => Status::ErrBadValue,
    }
}

impl EvalContext<'_> {
    /// `Item::save_in_field`: stores the value of the item in a field. The warning or error stands in the diagnostics area by then.
    pub fn save_in_field(&mut self, id: ItemId, to: &Field, place: Place, how: Saving) -> Status {
        let mut buf = Buf::new();
        let target = match place {
            Place::Table(table, record) => Some((table, record)),
            Place::Row(_) => None,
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
            let row = match place {
                Place::Table(table, record) => &mut self.tables[table].record[record],
                Place::Row(row) => row,
            };
            value.store(self.thd, to, row, &buf, how)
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
            ItemKind::Field(_)
            | ItemKind::DefaultValue(Some(_))
            | ItemKind::InsertValue(_)
            | ItemKind::TriggerField { .. } => {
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
            ItemKind::DefaultValue(None) => Ok(ToStore::Default),
            ItemKind::Null => Ok(ToStore::Null),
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
            ItemKind::Func(f) => match f.imp.to_store(self, me, &f.args)? {
                Some(value) => Ok(value),
                None => self.read_generic(id, buf),
            },
            _ => self.read_generic(id, buf),
        }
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
            CachedValue::Date(d) => ToStore::Date(*d),
            CachedValue::Time(t) => ToStore::Time(*t, item.decimals),
            CachedValue::Datetime(dt) => ToStore::Datetime(*dt, item.decimals),
        }
    }
}
