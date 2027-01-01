// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/binlog/event/rows_event.h, rows_event.cpp, sql/log_event.cc (the write functions).

//! The events of rows: which table it is and what its columns are, and the rows as they were and are.

use crate::*;

/// `Table_map_event::flag_set`
pub const TM_NO_FLAGS: u16 = 0;
/// `TM_BIT_LEN_EXACT_F`
pub const TM_BIT_LEN_EXACT_F: u16 = 1;
/// `TM_REFERRED_FK_DB_F`
pub const TM_REFERRED_FK_DB_F: u16 = 2;
/// `TM_GENERATED_INVISIBLE_PK_F`
pub const TM_GENERATED_INVISIBLE_PK_F: u16 = 4;

/// `Table_map_event`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableMapEvent {
    pub table_id: u64,
    pub flags: u16,
    pub db: Vec<u8>,
    pub table: Vec<u8>,
    /// `enum_field_types` of each column
    pub column_types: Vec<u8>,
    pub field_metadata: Vec<u8>,
    /// A bit for each column that may be NULL
    pub null_bits: Vec<u8>,
    /// The fields of `Optional_metadata_field_type`, each with its type and its length
    pub optional_metadata: Vec<u8>,
}

impl TableMapEvent {
    pub fn write_body(&self, out: &mut Vec<u8>) {
        out.extend(&self.table_id.to_le_bytes()[..6]);
        out.extend(self.flags.to_le_bytes());
        for name in [&self.db, &self.table] {
            put_packed(out, name.len() as u64);
            out.extend_from_slice(name);
            out.push(0);
        }
        put_packed(out, self.column_types.len() as u64);
        out.extend_from_slice(&self.column_types);
        put_packed(out, self.field_metadata.len() as u64);
        out.extend_from_slice(&self.field_metadata);
        out.extend_from_slice(&self.null_bits);
        out.extend_from_slice(&self.optional_metadata);
    }

    pub fn read(r: &mut Reader) -> EventResult<Self> {
        let (table_id, flags) = (r.uint(6)?, r.u16()?);
        let mut name = || {
            let len = r.packed()? as usize;
            let name = r.bytes(len)?.to_vec();
            r.bytes(1)?;
            Ok(name)
        };
        let (db, table) = (name()?, name()?);
        let columns = r.packed()? as usize;
        let column_types = r.bytes(columns)?.to_vec();
        let mut event = TableMapEvent {
            table_id,
            flags,
            db,
            table,
            column_types,
            ..TableMapEvent::default()
        };
        if !r.is_empty() {
            let len = r.packed()? as usize;
            if len > columns * 4 {
                return Err(EventError("Invalid m_field_metadata_size"));
            }
            event.field_metadata = r.bytes(len)?.to_vec();
            event.null_bits = r.bytes(columns.div_ceil(8))?.to_vec();
        }
        event.optional_metadata = r.rest().to_vec();
        Ok(event)
    }
}

/// `Rows_event::enum_flag`
pub const STMT_END_F: u16 = 1;
pub const NO_FOREIGN_KEY_CHECKS_F: u16 = 2;
pub const RELAXED_UNIQUE_CHECKS_F: u16 = 4;
pub const COMPLETE_ROWS_F: u16 = 8;
/// The server checks foreign keys, not the engine.
pub const USE_SQL_FOREIGN_KEY_F: u16 = 1 << 4;
pub const ROWS_HEADER_LEN_V2: usize = 10;

/// `Rows_event`: one of the five of today. `rows` holds the images one after the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowsEvent {
    pub type_code: LogEventType,
    pub table_id: u64,
    pub flags: u16,
    /// What follows the two bytes of its length: partition and NDB's own
    pub extra_row_info: Vec<u8>,
    pub width: usize,
    /// The columns that stand in the image before, and for an update in the one after
    pub columns_before: Vec<u8>,
    pub columns_after: Vec<u8>,
    pub rows: Vec<u8>,
}

impl RowsEvent {
    fn is_update(type_code: LogEventType) -> bool {
        matches!(
            type_code,
            LogEventType::UPDATE_ROWS_EVENT | LogEventType::PARTIAL_UPDATE_ROWS_EVENT
        )
    }

    /// What stands before the rows
    pub fn write_head(&self, out: &mut Vec<u8>) {
        out.extend(&self.table_id.to_le_bytes()[..6]);
        out.extend(self.flags.to_le_bytes());
        out.extend((self.extra_row_info.len() as u16 + 2).to_le_bytes());
        out.extend_from_slice(&self.extra_row_info);
        put_packed(out, self.width as u64);
        if self.type_code != LogEventType::WRITE_ROWS_EVENT {
            out.extend_from_slice(&self.columns_before);
        }
        if self.type_code != LogEventType::DELETE_ROWS_EVENT {
            out.extend_from_slice(&self.columns_after);
        }
    }

    pub fn write_body(&self, out: &mut Vec<u8>) {
        self.write_head(out);
        out.extend_from_slice(&self.rows);
    }

    pub fn read(r: &mut Reader, type_code: LogEventType) -> EventResult<Self> {
        let (table_id, flags, extra) = (r.uint(6)?, r.u16()?, r.u16()?);
        if extra < 2 {
            return Err(EventError("Invalid m_extra_row_ev_len"));
        }
        let extra_row_info = r.bytes(usize::from(extra) - 2)?.to_vec();
        let width = r.packed()? as usize;
        if width == 0 {
            return Err(EventError("Invalid number of columns in Rows event"));
        }
        let first = r.bytes(width.div_ceil(8))?.to_vec();
        let (mut columns_before, mut columns_after) = (Vec::new(), Vec::new());
        match type_code {
            LogEventType::WRITE_ROWS_EVENT => columns_after = first,
            LogEventType::DELETE_ROWS_EVENT => columns_before = first,
            _ => (columns_before, columns_after) = (first, r.bytes(width.div_ceil(8))?.to_vec()),
        }
        debug_assert_eq!(
            Self::is_update(type_code),
            !columns_before.is_empty() && !columns_after.is_empty()
        );
        Ok(RowsEvent {
            type_code,
            table_id,
            flags,
            extra_row_info,
            width,
            columns_before,
            columns_after,
            rows: r.rest().to_vec(),
        })
    }
}
