// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (send_to_protocol, make_send_field).

//! What a client gets of a column of a table: its description and its values.

use crate::{Protocol, ProtocolType, SendField};
use handler::{Field, FieldKind, FieldType, Record};
use mysys::MysqlTime;
use session::{Reported, Thd};

/// `Field::make_send_field`. A column of a table has other names than its own where the statement gives it some, and in the inner
/// table of an outer join no `NOT_NULL_FLAG`: that is the caller's.
pub fn make_send_field(field: &Field) -> SendField<'_> {
    SendField {
        db_name: field.db_name.as_bytes(),
        table_name: field.table_name.as_bytes(),
        org_table_name: field.table_name.as_bytes(),
        col_name: field.field_name.as_bytes(),
        org_col_name: field.field_name.as_bytes(),
        length: field.field_length,
        flags: field.flags,
        decimals: match field.kind {
            FieldKind::Vector => field.dec.into(),
            _ if field.is_str() => 0,
            _ => field.dec.into(),
        },
        field_type: match field.kind {
            FieldKind::TypedArray { .. } => FieldType::Json,
            _ => field.field_type(),
        },
    }
}

impl Protocol {
    /// `store_field`, `Field::send_to_protocol`: the value of a column as the next one of the row. A row of NULLs of an outer join is
    /// the caller's (`store_null`).
    pub fn store_field(&mut self, thd: &mut Thd, field: &Field, row: &Record) -> Result<(), Reported> {
        if field.is_null(row) {
            self.store_null();
            return Ok(());
        }
        if self.protocol_type() == ProtocolType::Callback && self.callbacks.as_ref().is_some_and(|c| c.is_text()) {
            return self.store_field_text(thd, field, row);
        }
        let zerofill = if field.is_zerofill() { field.field_length } else { 0 };
        let dec = field.dec.into();
        match field.kind {
            FieldKind::Tiny => self.store_tiny(field.val_int(thd, row)?, zerofill),
            FieldKind::Short => self.store_short(field.val_int(thd, row)?, zerofill),
            FieldKind::Year => self.store_short(field.val_int(thd, row)?, field.field_length),
            FieldKind::Medium | FieldKind::Long => self.store_long(field.val_int(thd, row)?, zerofill),
            FieldKind::Longlong => self.store_longlong(field.val_int(thd, row)?, field.is_unsigned(), zerofill),
            FieldKind::Float { .. } => self.store_float(field.val_real(thd, row)? as f32, dec, zerofill),
            FieldKind::Double { .. } => self.store_double(field.val_real(thd, row)?, dec, zerofill),
            FieldKind::NewDecimal { precision, .. } => {
                let precision = if zerofill > 0 { precision.into() } else { 0 };
                self.store_decimal(&field.val_decimal(thd, row)?, precision, dec);
            }
            FieldKind::Datetime | FieldKind::Timestamp => {
                let value = field.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
                self.store_datetime(&value, dec);
            }
            FieldKind::Date => {
                let value = field.val_date(thd, row, 0)?.unwrap_or_default();
                self.store_date(&value.into());
            }
            FieldKind::Time => self.store_time(&field.val_time(thd, row)?.unwrap_or_default().into(), dec),
            _ => return self.store_field_text(thd, field, row),
        }
        Ok(())
    }

    fn store_field_text(&mut self, thd: &mut Thd, field: &Field, row: &Record) -> Result<(), Reported> {
        let mut buf = std::mem::take(&mut self.field_text);
        let sent = field.val_str(thd, row, &mut buf);
        let sent = sent.map(|value| self.store_string(value, field.charset));
        self.field_text = buf;
        sent
    }
}
