// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0mysql.cc, storage/innobase/include/row0mysql.h.
//! Values between MySQL's record buffer and InnoDB's stored form, and the changes of rows as the server asks for them.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use error_log::ERROR_LEVEL;

use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0boot::is_dd_table_id;
use crate::dict0mem::*;
use crate::dict0stats::row_update_statistics_if_needed;
use crate::fts0fts::*;
use crate::fts0sql::fts_read_doc_id;
use crate::fts0types::FTS_NULL_DOC_ID;
use crate::lock0lock::*;
use crate::os0file::ib_log;
use crate::row0ins::*;
use crate::row0sel::*;
use crate::row0upd::*;
use crate::srv0srv::*;
use crate::trx0trx::*;
use crate::univ::*;

/// How one column lies in MySQL's record buffer
#[derive(Clone, Copy, Debug, Default)]
pub struct mysql_row_templ_t {
    pub mysql_col_offset: usize,
    pub mysql_col_len: usize,
    pub mysql_null_byte_offset: usize,
    pub mysql_null_bit_mask: u8,
    /// InnoDB's main type
    pub typ: u8,
    /// MySQL's type; `DATA_MYSQL_TRUE_VARCHAR` for a `VARCHAR` with a length in front
    pub mysql_type: u32,
    pub mysql_length_bytes: usize,
    pub mbminlen: u8,
    pub mbmaxlen: u8,
    pub is_unsigned: bool,
    pub is_virtual: bool,
}

/// Fills with spaces of the character set.
pub fn row_mysql_pad_col(mbminlen: u8, pad: &mut [u8]) {
    match mbminlen {
        2 | 4 => {
            for c in pad.chunks_exact_mut(mbminlen as usize) {
                c.fill(0);
                c[mbminlen as usize - 1] = 0x20;
            }
        }
        _ => pad.fill(0x20),
    }
}

/// Sets field `i` of the tuple from a value of MySQL's record buffer (`row_format_col`) or key buffer, where every
/// `VARCHAR` has two length bytes. A BLOB in the record buffer is a reference: its bytes come in `blob`.
pub fn row_mysql_store_col_in_innobase_format(
    tuple: &mut dtuple_t,
    i: usize,
    row_format_col: bool,
    mysql_data: &[u8],
    blob: Option<&[u8]>,
    comp: bool,
) {
    let typ = tuple.fields[i].typ;
    let mut len = mysql_data.len();
    match typ.mtype {
        DATA_INT => {
            let mut b = [0u8; 8];
            for (d, s) in b.iter_mut().zip(mysql_data.iter().rev()) {
                *d = *s;
            }
            if typ.prtype & DATA_UNSIGNED == 0 {
                b[0] ^= 128;
            }
            return tuple.set_field(i, Some(&b[..len]));
        }
        DATA_VARCHAR | DATA_VARMYSQL | DATA_BINARY => {
            if typ.prtype & DATA_MYSQL_TYPE_MASK == DATA_MYSQL_TRUE_VARCHAR {
                let two = !row_format_col || typ.prtype & DATA_LONG_TRUE_VARCHAR != 0;
                let (n, len) = if two {
                    (2, u16::from_le_bytes([mysql_data[0], mysql_data[1]]) as usize)
                } else {
                    (1, mysql_data[0] as usize)
                };
                return tuple.set_field(i, Some(&mysql_data[n..n + len]));
            }
            // A type of MySQL 4: trailing spaces are not stored.
            let n = typ.mbminlen.max(1) as usize;
            let mut space = [0; 4];
            space[n - 1] = 0x20;
            len -= len % n;
            while len >= n && mysql_data[len - n..len] == space[..n] {
                len -= n;
            }
        }
        DATA_MYSQL if comp && typ.mbminlen == 1 && typ.mbmaxlen > 1 => {
            // CHAR(n) of a multi-byte character set: at least n bytes stay, so that short updates are in place.
            let n_chars = typ.len as usize / typ.mbmaxlen as usize;
            while len > n_chars && mysql_data[len - 1] == 0x20 {
                len -= 1;
            }
        }
        DATA_BLOB | DATA_GEOMETRY | DATA_POINT | DATA_VAR_POINT if row_format_col => {
            return tuple.set_field(i, Some(blob.expect("a BLOB comes with its bytes")));
        }
        _ => (),
    }
    tuple.set_field(i, Some(&mysql_data[..len]));
}

/// `innodb_rollback_on_timeout`
pub static row_rollback_on_timeout: AtomicBool = AtomicBool::new(false);

/// `row_mysql_handle_errors`: after a wait for a lock that was granted the operation is to be done again: `Ok`. Otherwise
/// what the error asks for is rolled back: the row (`savept`), or the whole transaction.
pub fn row_mysql_handle_errors(e: dberr_t, trx: &mut trx_t, savept: Option<undo_no_t>) -> DbResult<()> {
    let e = if e == dberr_t::DB_LOCK_WAIT {
        match lock_wait_suspend_thread(trx, trx.lock_wait_timeout) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        }
    } else {
        e
    };
    match e {
        dberr_t::DB_DEADLOCK | dberr_t::DB_LOCK_TABLE_FULL => trx.rollback()?,
        dberr_t::DB_LOCK_WAIT_TIMEOUT if row_rollback_on_timeout.load(Relaxed) => trx.rollback()?,
        _ => {
            if let Some(n) = savept {
                trx.rollback_to(n)?;
                // All that the statement has done to documents, as in C++
                if let Some(f) = &mut trx.fts_trx {
                    f.rollback_last_stmt();
                    f.laststmt_refresh();
                }
            }
        }
    }
    Err(e)
}

pub const MODIFICATIONS_NOT_ALLOWED_MSG_FORCE_RECOVERY: &str = "innodb_force_recovery is on. We do not allow database modifications by the user. Shut down mysqld and edit my.cnf to set \
     innodb_force_recovery=0";

/// What `row_insert_for_mysql` and `row_update_for_mysql` ask first: with `innodb_force_recovery` only the dictionary changes, so that tables can
/// be dropped. What the engine writes itself (serialized dictionary information, statistics) is not asked.
pub fn check_force_recovery(table: &dict_table_t, code: u32) -> DbResult<()> {
    let level = srv_force_recovery();
    if level == 0 || table.is_intrinsic() || level < SRV_FORCE_NO_UNDO_LOG_SCAN && is_dd_table_id(table.id) {
        return Ok(());
    }
    ib_log(ERROR_LEVEL, code, MODIFICATIONS_NOT_ALLOWED_MSG_FORCE_RECOVERY);
    Err(dberr_t::DB_READ_ONLY)
}

fn lock_for_change(table: &dict_table_t, prebuilt: &mut row_prebuilt_t, trx: &mut trx_t) -> DbResult<()> {
    trx.start_if_not_started(true)?;
    while prebuilt.sql_stat_start {
        match lock_table(table, LOCK_IX, trx, SELECT_ORDINARY) {
            Ok(()) => prebuilt.sql_stat_start = false,
            Err(e) => row_mysql_handle_errors(e, trx, None)?,
        }
    }
    Ok(())
}

/// `row_insert_for_mysql`: the row in `node`. If it cannot be, nothing of it stays.
pub fn row_insert_for_mysql(
    table: &dict_table_t,
    prebuilt: &mut row_prebuilt_t,
    node: &mut ins_node_t,
    trx: &mut trx_t,
) -> DbResult<()> {
    check_trees_writable(table)?;
    if table.is_intrinsic() {
        node.row_ins_intrinsic(table, trx)?;
        table.state.changed(1);
        return Ok(());
    }
    lock_for_change(table, prebuilt, trx)?;
    if table.doc_col.is_some() && table.has_fts() {
        fts_create_doc_id(table, &mut node.row)?;
    }
    let savept = trx.undo_no;
    while let Err(e) = node.row_ins(table, trx) {
        row_mysql_handle_errors(e, trx, Some(savept))?;
    }
    row_update_statistics_if_needed(table, 1);
    if let (true, Some(col)) = (table.has_fts_index(), table.doc_col) {
        let doc_id = node.row.field(col).map_or(FTS_NULL_DOC_ID, fts_read_doc_id);
        // `skip_alter_undo`: ALTER TABLE copies the rows, which need not be in the order of their numbers.
        let is_copy = table.name.contains("/#sql");
        if let Err(e) = fts_check_user_doc_id(table, doc_id, is_copy) {
            row_mysql_handle_errors(e, trx, Some(savept))?;
        }
        if is_copy {
            if !table.fts()?.is_rebuild.load(Relaxed) {
                fts_add_doc_from_tuple(table, doc_id, &node.row)?;
            }
        } else {
            fts_trx_add_op(trx, table.id, doc_id, fts_row_state::INSERT);
        }
    }
    Ok(())
}

/// `row_update_for_mysql`: changes or deletes the row that was read last with a lock.
pub fn row_update_for_mysql(
    table: &dict_table_t,
    prebuilt: &mut row_prebuilt_t,
    node: &mut upd_node_t,
    trx: &mut trx_t,
) -> DbResult<()> {
    check_trees_writable(table)?;
    if table.is_intrinsic() {
        node.row_upd(table, prebuilt.row_cursor(), trx)?;
        table.state.changed(-(node.is_delete as i64));
        return Ok(());
    }
    lock_for_change(table, prebuilt, trx)?;
    let savept = trx.undo_no;
    while let Err(e) = node.row_upd(table, prebuilt.row_cursor(), trx) {
        if e == dberr_t::DB_RECORD_NOT_FOUND {
            return Err(e);
        }
        row_mysql_handle_errors(e, trx, Some(savept))?;
    }
    row_update_statistics_if_needed(table, -(node.is_delete as i64));
    // `row_fts_update_or_delete`
    if table.has_fts_index() {
        if node.is_delete {
            fts_trx_add_op(trx, table.id, prebuilt.fts_doc_id, fts_row_state::DELETE);
        } else if let Some(new) = node.fts_next_doc_id {
            fts_trx_add_op(trx, table.id, prebuilt.fts_doc_id, fts_row_state::DELETE);
            fts_trx_add_op(trx, table.id, new, fts_row_state::INSERT);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_and_back() {
        // Type, column in MySQL's buffer, value as InnoDB stores it (row0mysql.cc)
        let int = |prtype| dtype_t::new(DATA_INT, prtype, 4);
        let vc = |prtype| dtype_t::new(DATA_VARMYSQL, DATA_MYSQL_TRUE_VARCHAR | prtype, 300);
        let utf8 = dtype_t {
            mbmaxlen: 4,
            ..dtype_t::new(DATA_MYSQL, 254, 12)
        };
        let cases: [(dtype_t, &[u8], &[u8]); 7] = [
            (int(0), &[1, 0, 0, 0], &[0x80, 0, 0, 1]),
            (int(0), &[0xFF; 4], &[0x7F, 0xFF, 0xFF, 0xFF]),
            (int(DATA_UNSIGNED), &[1, 2, 3, 4], &[4, 3, 2, 1]),
            (vc(0), b"\x02ab", b"ab"),
            (vc(DATA_LONG_TRUE_VARCHAR), b"\x02\x00ab", b"ab"),
            (utf8, b"a           ", b"a  "),
            (utf8, b"\xC3\xA4\xC3\xA4 x      ", b"\xC3\xA4\xC3\xA4 x"),
        ];
        for (typ, mysql, innodb) in cases {
            let mut t = dtuple_t::new(1);
            t.fields[0].typ = typ;
            row_mysql_store_col_in_innobase_format(&mut t, 0, true, mysql, None, true);
            assert_eq!(t.field(0), Some(innodb), "{typ:?}");
            let templ = mysql_row_templ_t {
                typ: typ.mtype,
                mysql_type: typ.prtype & 255,
                mysql_col_len: mysql.len(),
                mysql_length_bytes: if typ.prtype & DATA_LONG_TRUE_VARCHAR != 0 { 2 } else { 1 },
                mbminlen: typ.mbminlen,
                mbmaxlen: typ.mbmaxlen,
                is_unsigned: typ.prtype & DATA_UNSIGNED != 0,
                ..Default::default()
            };
            let mut back = vec![0; mysql.len()];
            assert!(row_sel_field_store_in_mysql_format(&mut back, &templ, innodb));
            assert_eq!(back, mysql, "{typ:?}");
        }
    }
}
