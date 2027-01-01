// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/p_s.cc, storage/innobase/trx/trx0i_s.cc (p_s_fill_lock_data, trx_i_s_create_lock_id),
// storage/innobase/row/row0row.cc (row_raw_format).

//! `performance_schema.data_locks` and `data_lock_waits`. All locks are copied at once; the records that they are on are read afterwards, so
//! LOCK_DATA can be that of a moment later.

use crate::srv0srv::trx_get_id_for_print;
use innodb::buf0buf::Page_fetch;
use innodb::data0type::*;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::*;
use innodb::lock0lock::*;
use innodb::mach0data::mach_read_from_8;
use innodb::mtr0mtr::mtr_t;
use innodb::page0page::*;
use innodb::rem0rec::*;
use innodb::sync0types::RW_S_LATCH;
use innodb::univ::*;
use perfschema::{Row, StateTable, Value, register, text};
use sql::sql_table::filename_to_tablename;
use std::collections::HashMap;
use std::sync::Arc;
use strings::{copy_and_convert, find_by_id, my_charset_bin, my_charset_utf8mb3_general_ci as system_charset_info};

const ENGINE: &str = "INNODB";
/// `TRX_I_S_LOCK_DATA_MAX_LEN`
const MAX_LOCK_DATA: usize = 8192;

pub fn init() {
    register("data_locks", StateTable::readonly(|_| Ok(data_locks())));
    register("data_lock_waits", StateTable::readonly(|_| Ok(data_lock_waits())));
}

/// `trx_i_s_create_lock_id`. A transaction is told apart from another by where it lies, as MySQL does.
fn lock_id(lock: &lock_row_t) -> String {
    let trx = Arc::as_ptr(&lock.trx) as u64;
    match lock.place {
        lock_place_t::Table(id) => format!("{trx}:1:{id}:{}", lock.number),
        lock_place_t::Rec(page, heap_no) => {
            format!("{trx}:1:{}:{}:{heap_no}:{}", page.space, page.page_no, lock.number)
        }
    }
}

/// The transaction, the thread and its event
fn owner(lock: &lock_row_t) -> [Value; 3] {
    let (thread, event) = lock.psi;
    [trx_get_id_for_print(&lock.trx), thread, event].map(Value::Uint)
}

/// `dict_name::get_table`, `get_partition`: OBJECT_SCHEMA, OBJECT_NAME, PARTITION_NAME, SUBPARTITION_NAME
fn names(path: &str) -> [Value; 4] {
    let (schema, table) = path.split_once('/').unwrap_or(("", path));
    let (table, parts) = table
        .split_once("#p#")
        .map_or((table, None), |(table, parts)| (table, Some(parts)));
    let (part, sub) = parts.map_or((None, None), |parts| match parts.split_once("#sp#") {
        Some((part, sub)) => (Some(part), Some(sub)),
        None => (Some(parts), None),
    });
    let decoded = |name: Option<&str>| name.map_or(Value::Null, |name| text(filename_to_tablename(name).0));
    [text(schema), text(table), decoded(part), decoded(sub)]
}

fn data_locks() -> Vec<Row> {
    let mut pages = HashMap::new();
    let row = |lock: lock_row_t| {
        let (path, index, data) = match lock.place {
            lock_place_t::Table(id) => (dict_sys().get(id)?.name.clone(), Value::Null, Value::Null),
            lock_place_t::Rec(id, heap_no) => {
                let page = pages.entry(id).or_insert_with(|| LockedPage::read(id)).as_ref()?;
                let data = page.lock_data(heap_no).map_or(Value::Null, text);
                (page.index.table.name.clone(), text(&page.index.name), data)
            }
        };
        let mut row = vec![text(ENGINE), text(lock_id(&lock))];
        row.extend(owner(&lock));
        row.extend(names(&path));
        row.extend([index, Value::Uint(lock.number)]);
        let is_record = matches!(lock.place, lock_place_t::Rec(..));
        row.extend([
            text(if is_record { "RECORD" } else { "TABLE" }),
            text(lock.mode()),
            text(if lock.is_waiting() { "WAITING" } else { "GRANTED" }),
            data,
        ]);
        Some(row)
    };
    // What is not there any more has been dropped since the locks were copied.
    lock_rows().into_iter().filter_map(row).collect()
}

fn data_lock_waits() -> Vec<Row> {
    let half = |lock: &lock_row_t| {
        let mut row = vec![text(lock_id(lock))];
        row.extend(owner(lock));
        row.push(Value::Uint(lock.number));
        row
    };
    let rows = lock_wait_rows().into_iter();
    rows.map(|(waiting, blocking)| [vec![text(ENGINE)], half(&waiting), half(&blocking)].concat())
        .collect()
}

/// A page with locks, as it is now
struct LockedPage {
    page: Vec<u8>,
    index: Arc<dict_index_t>,
    is_in_pool: bool,
}

impl LockedPage {
    /// MySQL has the index in the lock; here the page says which it is.
    fn read(id: page_id_t) -> Option<LockedPage> {
        let mut mtr = mtr_t::start();
        let cached = mtr.page_get_gen(id, RW_S_LATCH, Page_fetch::PEEK_IF_IN_POOL).ok()?;
        let is_in_pool = cached.is_some();
        let block = match cached {
            Some(block) => block,
            None => mtr.page_get(id, RW_S_LATCH).ok()?,
        };
        let page = mtr.page(block).to_vec();
        mtr.commit();
        let index = dict_sys().find_index(id.space, mach_read_from_8(&page, PAGE_HEADER + PAGE_INDEX_ID))?;
        Some(LockedPage {
            page,
            index,
            is_in_pool,
        })
    }

    /// `p_s_fill_lock_data`
    fn lock_data(&self, heap_no: usize) -> Option<String> {
        if heap_no == PAGE_HEAP_NO_SUPREMUM {
            return Some("supremum pseudo-record".into());
        }
        if !self.is_in_pool {
            return None;
        }
        // `page_find_rec_with_heap_no`
        let page = &self.page[..];
        let mut rec = page_get_infimum_offset(page);
        while page_rec_get_heap_no(page, rec) != heap_no {
            if page_rec_is_supremum(rec) {
                return None;
            }
            rec = page_rec_get_next(page, rec);
        }
        let mut offsets = Offsets::default();
        rec_get_offsets(page, rec, &self.index, &mut offsets, ULINT_UNDEFINED);
        let field = |n| {
            let data = rec_get_nth_field(page, rec, &offsets, &self.index, n);
            row_raw_format(data, self.index.get_col(n))
        };
        let fields: Vec<String> = (0..self.index.n_unique_in_tree()).map(field).collect();
        let mut data = fields.join(", ");
        data.truncate(data.floor_char_boundary(MAX_LOCK_DATA - 1));
        Some(data)
    }
}

/// `row_raw_format`
fn row_raw_format(data: Option<&[u8]>, col: &dict_col_t) -> String {
    let Some(data) = data else { return "NULL".into() };
    let coll = dtype_get_charset_coll(col.typ.prtype);
    match col.typ.mtype {
        DATA_INT if data.len() <= 8 => {
            let is_unsigned = col.typ.prtype & DATA_UNSIGNED != 0;
            let value = data.iter().fold(0u64, |n, &byte| n << 8 | u64::from(byte));
            // A signed number has its highest bit turned round.
            let bits = 8 * data.len() as u32;
            let sign = 1u64.checked_shl(bits.wrapping_sub(1)).unwrap_or(0);
            match is_unsigned {
                true => value.to_string(),
                false => (i128::from(value) - i128::from(sign)).to_string(),
            }
        }
        DATA_CHAR | DATA_VARCHAR | DATA_MYSQL | DATA_VARMYSQL if coll != my_charset_bin.number => {
            let mut text = Vec::new();
            copy_and_convert(
                &mut text,
                system_charset_info,
                data,
                find_by_id(coll).unwrap_or(my_charset_bin),
            );
            ut_str_sql_format(&String::from_utf8_lossy(&text))
        }
        _ => data
            .iter()
            .fold("0x".to_string(), |text, byte| text + &format!("{byte:02X}")),
    }
}

/// `ut_str_sql_format`
fn ut_str_sql_format(text: &str) -> String {
    let text = text.replace('\\', "\\\\").replace('\'', "''").replace('\0', "\\0");
    format!("'{text}'")
}
