// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_checksum_table).

//! CHECKSUM TABLE

use crate::locked_tables::{close_locked_tables, open_and_lock_tables};
use crate::sql_parse::Command;
use crate::sql_show::empty_string;
use crate::table::{TableName, table_name};
use crate::transaction::trans_rollback_stmt;
use ::auth::check_table_access;
use errors::{ER_NONUNIQ_TABLE, HaError};
use handler::{FieldType, HA_HAS_CHECKSUM, HA_OPTION_PACK_RECORD, Table};
use mysys::my_checksum;
use parser::{T_EXTEND, T_QUICK, TableIdent};
use protocol::SendField;
use session::auth_acls::SELECT_ACL;
use session::{Reported, Thd};
use strings::{SqlString, my_charset_bin, my_charset_utf8mb3_general_ci as system_charset_info};

pub fn checksum_table(command: Command, tables: &[TableIdent], flags: u32) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let names = tables
        .iter()
        .map(|t| table_name(thd, t))
        .collect::<Result<Vec<_>, _>>()?;
    for name in &names {
        check_table_access(thd, SELECT_ACL, name.db.as_bytes(), name.table_name.as_bytes(), false)?;
    }
    let same = |(i, name): (usize, &TableName)| names[..i].iter().any(|n| n.is(&name.db, &name.table_name));
    if let Some((i, _)) = names.iter().enumerate().find(|&n| same(n)) {
        return Err(thd.my_error(ER_NONUNIQ_TABLE, &[(&names[i].table_name).into()]));
    }
    let (table, cs) = empty_string(b"Table", 384);
    let table = SendField { flags: 0, ..table };
    let checksum = SendField {
        col_name: b"Checksum",
        length: 22,
        // BINARY_FLAG
        flags: 128,
        decimals: 0,
        field_type: FieldType::Longlong,
        ..table
    };
    let columns = [(table, cs), (checksum, my_charset_bin)];
    protocol.send_result_metadata(thd, columns.into_iter(), protocol::SEND_NUM_ROWS | protocol::SEND_EOF)?;
    // One after the other, to keep each lock for a short time.
    for name in names {
        let text = format!("{}.{}", name.db, name.table_name);
        let sum = match open_and_lock_tables(thd, std::slice::from_ref(&name), false) {
            Err(_) => None,
            Ok(mut open) => {
                let sum = checksum_of(thd, &mut open[0], flags);
                trans_rollback_stmt(thd);
                close_locked_tables(thd, open);
                sum
            }
        };
        thd.check_killed()?;
        protocol.start_row();
        protocol.store_string(text.as_bytes(), system_charset_info);
        match sum {
            Some(sum) => protocol.store_longlong(sum as i64, true, 0),
            None => protocol.store_null(),
        }
        // What is wrong with a table is a warning beside its NULL.
        thd.da().reset_status();
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

fn checksum_of(thd: &mut Thd, table: &mut Table, flags: u32) -> Option<u64> {
    let has_own = table.file.table_flags(thd) & HA_HAS_CHECKSUM != 0;
    if has_own && flags & T_EXTEND == 0 {
        return Some(table.file.checksum().into());
    }
    if !has_own && flags & T_QUICK != 0 {
        return None;
    }
    let share = table.share.clone();
    let null_mask = (256 - (1 << share.last_null_bit_pos)) as u8;
    table.ha_rnd_init(thd, true).ok()?;
    let mut crc = 0u32;
    loop {
        if thd.check_killed().is_err() {
            break;
        }
        match table.ha_rnd_next(thd) {
            Ok(()) => {}
            Err(HaError::RECORD_DELETED) => continue,
            Err(_) => break,
        }
        let mut row_crc = 0;
        let nulls = share.null_bytes as usize;
        if nulls > 0 {
            let row = &mut table.record[0];
            row.buf[nulls - 1] |= null_mask;
            if share.db_create_options & HA_OPTION_PACK_RECORD == 0 {
                row.buf[0] |= 1;
            }
            row_crc = my_checksum(row_crc, &row.buf[..nulls]);
        }
        for field in &share.fields {
            let row = &table.record[0];
            use FieldType::*;
            row_crc = match field.field_type() {
                Blob | TinyBlob | MediumBlob | LongBlob | Vector | Varchar | Geometry | Json | Bit => {
                    let mut text = SqlString::default();
                    let _ = field.val_str_into(thd, row, &mut text);
                    my_checksum(row_crc, text.as_bytes())
                }
                _ => {
                    let at = field.offset as usize;
                    my_checksum(row_crc, &row.buf[at..at + field.pack_length() as usize])
                }
            };
        }
        crc = crc.wrapping_add(row_crc);
    }
    let _ = table.ha_index_or_rnd_end();
    Some(crc.into())
}
