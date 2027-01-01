// Copyright (c) 2026, the myrust contributors.

//! Rows of the small tables that the engine keeps for itself in `mysql.ibd`. C++ has an SQL parser of its own for them (pars0pars.cc).

use crate::db0err::*;
use crate::dict0mem::*;
use crate::lock0lock::*;
use crate::page0cur::*;
use crate::rem0rec::*;
use crate::row0ins::*;
use crate::row0mysql::*;
use crate::row0sel::*;
use crate::row0upd::*;
use crate::trx0trx::*;

/// Inserts a row: the values of its columns as they are stored.
pub fn sys_insert(table: &dict_table_t, values: &[Option<&[u8]>], trx: &mut trx_t) -> DbResult<()> {
    let mut prebuilt = row_prebuilt_t::default();
    prebuilt.sql_stat_start = true;
    let mut node = ins_node_t::default();
    node.reset(table);
    for (i, v) in values.iter().enumerate() {
        node.row.set_field(i, *v);
    }
    row_insert_for_mysql(table, &mut prebuilt, &mut node, trx)
}

/// Each row that is read, if one is wanted
struct Rows<'a>(Option<&'a mut dyn FnMut(&[Option<Vec<u8>>])>);

impl RowSink for Rows<'_> {
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()> {
        let Some(f) = &mut self.0 else { return Ok(()) };
        let col = |n: usize| {
            let pos = index.get_col_pos(n, false, false)?;
            rec_get_nth_field(p, rec, offsets, index, pos).map(<[u8]>::to_vec)
        };
        let row: Vec<_> = (0..index.table.n_user_cols()).map(col).collect();
        f(&row);
        Ok(())
    }
}

/// Goes through the rows whose primary key begins with `key`, and calls `each` after each of them has been read.
fn scan(
    table: &dict_table_t,
    key: &[&[u8]],
    lock: u32,
    trx: &mut trx_t,
    mut rows: Rows,
    each: &mut dyn FnMut(&mut row_prebuilt_t, &mut trx_t) -> DbResult<()>,
) -> DbResult<()> {
    let index = table.first_index();
    let mut prebuilt = row_prebuilt_t::default();
    prebuilt.select_lock_type = lock;
    prebuilt.need_to_access_clustered = true;
    prebuilt.sql_stat_start = true;
    for (i, v) in key.iter().enumerate() {
        prebuilt.search_tuple.push(index.get_col(i).typ, Some(v));
    }
    let (first, matching) = match key {
        [] => (PAGE_CUR_G, ROW_SEL_ANY),
        _ => (PAGE_CUR_GE, ROW_SEL_EXACT),
    };
    let mut direction = ROW_SEL_FIRST;
    loop {
        match prebuilt.row_search_mvcc(table, trx, first, matching, direction, &mut rows) {
            Ok(()) => each(&mut prebuilt, trx)?,
            Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => break,
            Err(e) => return Err(e),
        }
        direction = ROW_SEL_NEXT;
    }
    prebuilt.clear_scan();
    Ok(())
}

pub fn sys_delete(table: &dict_table_t, key: &[&[u8]], trx: &mut trx_t) -> DbResult<()> {
    let mut node = upd_node_t::default();
    scan(table, key, LOCK_X, trx, Rows(None), &mut |prebuilt, trx| {
        node.reset();
        node.is_delete = true;
        row_update_for_mysql(table, prebuilt, &mut node, trx)
    })
}

/// Reads rows, whoever has written them.
pub fn sys_select(table: &dict_table_t, key: &[&[u8]], mut f: impl FnMut(&[Option<Vec<u8>>])) -> DbResult<()> {
    let mut trx = trx_t::new();
    trx.isolation_level = READ_UNCOMMITTED;
    let done = scan(table, key, LOCK_NONE, &mut trx, Rows(Some(&mut f)), &mut |_, _| Ok(()));
    trx.commit_low()?;
    done
}
