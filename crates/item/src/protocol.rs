// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc (make_field, send), sql/sql_class.cc (THD::send_result_metadata, send_result_set_row).

//! What a client gets of an item: the description of the column, and the value.

use crate::eval::column;
use crate::*;
use ::protocol::{Protocol, SendField};
use handler::{BINARY_FLAG, Field, FieldKind, FieldType, ItemResult, NOT_NULL_FLAG, Record, UNSIGNED_FLAG};
use session::{Reported, Thd};
use strings::{CharsetInfo, MY_CS_BINSORT};

impl Item {
    /// `charset_for_protocol`
    pub fn charset_for_protocol(&self) -> &'static CharsetInfo {
        if self.result_type() == ItemResult::String && !self.base.is_temporal() {
            self.base.collation.collation
        } else {
            my_charset_bin
        }
    }
}

/// `Field::send_to_protocol`
pub fn send_field(thd: &mut Thd, protocol: &mut Protocol, field: &Field, row: &Record) -> Result<(), Reported> {
    use FieldType::*;
    let zerofill = if field.is_zerofill() { field.field_length } else { 0 };
    let dec = field.dec as u32;
    match field.field_type() {
        Tiny => protocol.store_tiny(field.val_int(thd, row)?, zerofill),
        Short => protocol.store_short(field.val_int(thd, row)?, zerofill),
        Year => protocol.store_short(field.val_int(thd, row)?, field.field_length),
        Int24 | Long => protocol.store_long(field.val_int(thd, row)?, zerofill),
        Longlong => protocol.store_longlong(field.val_int(thd, row)?, field.is_unsigned(), zerofill),
        Float => protocol.store_float(field.val_real(thd, row)? as f32, dec, zerofill),
        Double => protocol.store_double(field.val_real(thd, row)?, dec, zerofill),
        Newdecimal => {
            let precision = match field.kind {
                FieldKind::NewDecimal { precision, .. } if zerofill > 0 => precision as u32,
                _ => 0,
            };
            protocol.store_decimal(&field.val_decimal(thd, row)?, precision, dec);
        }
        Datetime | Timestamp => {
            let dt = field.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
            protocol.store_datetime(&dt, dec);
        }
        Date => {
            let date = field.val_date(thd, row, 0)?.unwrap_or_default();
            protocol.store_date(&date.to_datetime());
        }
        Time => protocol.store_time(&field.val_time(thd, row)?.unwrap_or_default().into(), dec),
        _ => {
            let mut buf = Buf::new();
            protocol.store_string(field.val_str(thd, row, &mut buf)?, field.charset);
        }
    }
    Ok(())
}

impl Items {
    /// `charset_for_protocol`
    pub fn charset_for_protocol(&self, id: ItemId) -> &'static CharsetInfo {
        match (&self[id].kind, self.field_of(id)) {
            (ItemKind::Field(_), Some(field)) if field.is_binary() => my_charset_bin,
            (ItemKind::Field(_), Some(field)) => field.charset,
            _ => self[id].charset_for_protocol(),
        }
    }

    /// `make_field`: the description of the item as a column of the result.
    pub fn make_field(&self, id: ItemId) -> SendField<'_> {
        let item = &self[id];
        let base = &item.base;
        if let ItemKind::Ref(r) = &item.kind {
            let mut field = self.make_field(self.ref_item(r));
            if let Some(name) = &base.item_name.name {
                field.col_name = name;
            }
            if let Some(name) = &r.ident.table_name {
                field.table_name = name;
            }
            if let Some(name) = &r.ident.orig_db_name {
                field.db_name = name;
            }
            if let Some(name) = &r.ident.orig_field_name {
                field.org_col_name = name;
            }
            if let Some(name) = &r.ident.orig_table_name {
                field.org_table_name = name;
            }
            if !matches!(self[self.real_item(id)].kind, ItemKind::Field(_)) {
                field.db_name = b"";
            }
            return field;
        }
        if let ItemKind::Field(f) = &item.kind {
            let field = self.field_of(id).expect("the column is resolved");
            // `Field::make_send_field`; of a table in an outer join nothing is NOT NULL.
            let not_null = if base.nullable { NOT_NULL_FLAG } else { 0 };
            return SendField {
                db_name: f.ident.orig_db_name.as_deref().unwrap_or_default(),
                table_name: f.ident.table_name.as_deref().unwrap_or_default(),
                org_table_name: f.ident.orig_table_name.as_deref().unwrap_or_default(),
                col_name: base.item_name.as_bytes(),
                org_col_name: f.ident.orig_field_name.as_deref().unwrap_or_default(),
                length: field.field_length,
                flags: field.flags & !not_null,
                decimals: if field.is_str() { 0 } else { field.dec as u32 },
                field_type: field.field_type(),
            };
        }
        let mut flags = if base.nullable { 0 } else { NOT_NULL_FLAG };
        if base.data_type != FieldType::Bit && item.charset_for_protocol().state & MY_CS_BINSORT != 0 {
            flags |= BINARY_FLAG;
        }
        if base.unsigned_flag {
            flags |= UNSIGNED_FLAG;
        }
        SendField {
            db_name: b"",
            table_name: b"",
            org_table_name: b"",
            col_name: base.item_name.as_bytes(),
            org_col_name: b"",
            length: base.max_length,
            flags,
            decimals: base.decimals as u32,
            field_type: base.data_type,
        }
    }

    /// `THD::send_result_metadata`: the columns of a result; `flags` as for `Protocol::send_result_metadata`. Hidden items are left out.
    pub fn send_result_metadata(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        fields: &[ItemId],
        flags: u32,
    ) -> Result<(), Reported> {
        let visible: Vec<ItemId> = fields.iter().copied().filter(|&f| !self[f].base.hidden).collect();
        let columns = visible
            .iter()
            .map(|&f| (self.make_field(f), self.charset_for_protocol(f)));
        protocol.send_result_metadata(thd, columns, flags)
    }
}

impl EvalContext<'_> {
    /// `THD::send_result_set_row`: a row of the result. `buffer` holds one string after the other.
    pub fn send_result_set_row(
        &mut self,
        protocol: &mut Protocol,
        fields: &[ItemId],
        buffer: &mut SqlString,
    ) -> Result<(), Reported> {
        protocol.start_row();
        for &field in fields {
            if !self.items[field].base.hidden
                && let Err(e) = self.send(field, protocol, buffer)
            {
                protocol.abort_row();
                return Err(e);
            }
        }
        protocol.end_row(self.thd)
    }

    /// `Item::send`: the value of the item as the next one of the row.
    pub fn send(&mut self, id: ItemId, protocol: &mut Protocol, buffer: &mut SqlString) -> Result<(), Reported> {
        use FieldType::*;
        let Item { base, kind } = &self.items[id];
        if let ItemKind::Field(_) = kind {
            match column(self.tables, self.services, self.items, kind) {
                Some((field, row)) => send_field(self.thd, protocol, field, row)?,
                None => protocol.store_null(),
            }
            return self.thd.check_error();
        }
        if let ItemKind::Ref(r) = kind {
            if self.is_null_row(r) {
                protocol.store_null();
                return Ok(());
            }
            return self.send(self.items.ref_item(r), protocol, buffer);
        }
        let decimals = base.decimals as u32;
        let sent = match base.data_type {
            Tiny => self.val_int(id)?.map(|v| protocol.store_tiny(v, 0)),
            Short | Year => self.val_int(id)?.map(|v| protocol.store_short(v, 0)),
            Int24 | Long => self.val_int(id)?.map(|v| protocol.store_long(v, 0)),
            Longlong => self
                .val_int(id)?
                .map(|v| protocol.store_longlong(v, base.unsigned_flag, 0)),
            Float => self.val_real(id)?.map(|v| protocol.store_float(v as f32, decimals, 0)),
            Double => self.val_real(id)?.map(|v| protocol.store_double(v, decimals, 0)),
            Date => self.val_date(id, 0)?.map(|v| protocol.store_date(&v.to_datetime())),
            Datetime | Timestamp => self.val_datetime(id, 0)?.map(|v| protocol.store_datetime(&v, decimals)),
            Time => self.val_time(id)?.map(|v| protocol.store_time(&v.into(), decimals)),
            _ => self
                .val_str(id, buffer)?
                .map(|()| protocol.store_string(buffer.as_bytes(), buffer.charset())),
        };
        // A warning that a handler has made an error ends the statement here.
        self.thd.check_error()?;
        if sent.is_none() {
            protocol.store_null();
        }
        Ok(())
    }
}
