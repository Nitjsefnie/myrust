// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0sel.cc.
//! Reading rows: a plain scan of an index, the reads of statements with their read views and locks, and values from
//! InnoDB's form to that of MySQL's record buffer.

use std::collections::VecDeque;
use std::sync::Arc;

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL};
use errors::{ER_IB_MSG_1033, ER_IB_MSG_1034, ER_IB_MSG_1035};
use gis::rtree_support::*;

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::buf0buf::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0fil::PageSource;
use crate::fil0types::*;
use crate::gis0rtree::*;
use crate::gis0sea::*;
use crate::lob0lob::*;
use crate::lock0lock::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::os0file::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0mysql::*;
use crate::row0row::*;
use crate::row0vers::*;
use crate::srv0srv::*;
use crate::trx0trx::*;
use crate::univ::*;

/// Calls `f` for every record of the leaf level that is not marked deleted, in key order, whatever transaction wrote it.
/// `f` returns whether to go on.
pub fn row_scan_index<S: PageSource>(
    src: &S,
    index: &Arc<dict_index_t>,
    mut f: impl FnMut(&[u8], usize, &Offsets) -> DbResult<bool>,
) -> DbResult<()> {
    let comp = index.table.is_comp();
    let mut offsets = Offsets::new();
    let mut page_no = index.page;
    let mut level = None;
    while page_no != FIL_NULL {
        page_no = src.with_page(page_id_t::new(index.space, page_no), |p| {
            let this = page_get_level(p);
            if !fil_page_index_page_check(p)
                || page_is_comp(p) != comp
                || page_get_index_id(p) != index.id && index.typ & DICT_SDI == 0
                || level.is_some_and(|l| l != this)
                || page_simple_validate(p).is_err()
            {
                return Err(dberr_t::DB_CORRUPTION);
            }
            let mut rec = page_rec_get_next(p, page_get_infimum_offset(p));
            if this > 0 {
                level = Some(this - 1);
                rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                return Ok(btr_node_ptr_get_child_page_no(p, rec, &offsets));
            }
            level = Some(0);
            while !page_rec_is_supremum(rec) {
                if !rec_get_deleted_flag(p, rec, comp) {
                    rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                    if !rec_validate(rec, &offsets, p.len()) {
                        return Err(dberr_t::DB_CORRUPTION);
                    }
                    if !f(p, rec, &offsets)? {
                        return Ok(FIL_NULL);
                    }
                }
                rec = page_rec_get_next(p, rec);
            }
            Ok(mach_read_from_4(p, FIL_PAGE_NEXT))
        })??;
    }
    Ok(())
}

/// Appends the value of field `n` to `out`, read from LOB pages if it is there. False for NULL.
pub fn row_sel_fetch_field<S: PageSource>(
    src: &S,
    index: &dict_index_t,
    p: &[u8],
    rec: usize,
    offsets: &Offsets,
    n: usize,
    out: &mut Vec<u8>,
) -> DbResult<bool> {
    let Some(v) = rec_get_nth_field(p, rec, offsets, index, n) else {
        return Ok(false);
    };
    if offsets.nth_extern(index, n) {
        btr_copy_externally_stored_field(src, v, out)?;
    } else {
        out.extend_from_slice(v);
    }
    Ok(true)
}

/// `row_sel_field_store_in_mysql_format`: writes a value that is not NULL to its place in MySQL's record buffer. For a
/// BLOB or geometry only the length is stored and `false` returned: what stands for the pointer is the server's.
pub fn row_sel_field_store_in_mysql_format(dest: &mut [u8], templ: &mysql_row_templ_t, data: &[u8]) -> bool {
    let len = data.len();
    match templ.typ {
        DATA_INT => {
            for (d, s) in dest[..len].iter_mut().zip(data.iter().rev()) {
                *d = *s;
            }
            if !templ.is_unsigned {
                dest[len - 1] ^= 128;
            }
        }
        DATA_VARCHAR | DATA_VARMYSQL | DATA_BINARY => {
            if templ.mysql_type == DATA_MYSQL_TRUE_VARCHAR {
                let n = templ.mysql_length_bytes;
                dest[..n].copy_from_slice(&(len as u32).to_le_bytes()[..n]);
                dest[n..n + len].copy_from_slice(data);
                return true;
            }
            dest[..len].copy_from_slice(data);
            row_mysql_pad_col(templ.mbminlen, &mut dest[len..templ.mysql_col_len]);
        }
        DATA_BLOB | DATA_POINT | DATA_VAR_POINT | DATA_GEOMETRY => {
            let n = templ.mysql_col_len - 8;
            dest[..templ.mysql_col_len].fill(0);
            dest[..n].copy_from_slice(&(len as u32).to_le_bytes()[..n]);
            return false;
        }
        DATA_MYSQL => {
            dest[..len].copy_from_slice(data);
            if templ.mbminlen == 1 && templ.mbmaxlen != 1 || templ.is_virtual && templ.mysql_col_len > len {
                dest[len..templ.mysql_col_len].fill(0x20);
            }
        }
        _ => dest[..len].copy_from_slice(data),
    }
    true
}

/// `ROW_SEL_NEXT`, `ROW_SEL_PREV`, and the first call of a scan
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum row_sel_direction_t {
    ROW_SEL_FIRST,
    ROW_SEL_NEXT,
    ROW_SEL_PREV,
}
pub use row_sel_direction_t::*;

/// How the records have to agree with the search tuple
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum row_sel_match_mode_t {
    #[default]
    ROW_SEL_ANY,
    ROW_SEL_EXACT,
    /// The last field may be the beginning of a value.
    ROW_SEL_EXACT_PREFIX,
}
pub use row_sel_match_mode_t::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum row_read_type_t {
    #[default]
    ROW_READ_WITH_LOCKS,
    /// An UPDATE or DELETE that need not wait for rows whose committed version does not match
    ROW_READ_TRY_SEMI_CONSISTENT,
    /// The row last read is a committed version and not locked.
    ROW_READ_DID_SEMI_CONSISTENT,
}
pub use row_read_type_t::*;

/// `ICP_RESULT`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum icp_result {
    ICP_NO_MATCH,
    ICP_MATCH,
    ICP_OUT_OF_RANGE,
}
pub use icp_result::*;

/// Who gets the rows
pub trait RowSink {
    /// A pushed condition on the columns of the index
    fn check_cond(&mut self, _: &dict_index_t, _: &[u8], _: usize, _: &Offsets) -> DbResult<icp_result> {
        Ok(ICP_MATCH)
    }
    /// The row, as a record of the clustered index or of the one that is read
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()>;
}

/// Rows read one by one before others are read ahead
const MYSQL_FETCH_CACHE_THRESHOLD: usize = 4;
const MYSQL_FETCH_CACHE_SIZE: usize = 100;

/// `row_prebuilt_t`: what one opening of a table keeps between the calls
#[derive(Default)]
pub struct row_prebuilt_t {
    /// The index that is read, by its place in the table
    pub index: usize,
    /// Columns are wanted that the index does not have, or the row will be changed.
    pub need_to_access_clustered: bool,
    /// `LOCK_NONE`: a consistent read
    pub select_lock_type: u32,
    pub select_mode: select_mode,
    /// The first read of a statement takes the lock on the table or the read view.
    pub sql_stat_start: bool,
    pub search_tuple: dtuple_t,
    /// `m_stop_tuple`: where the range ends that the caller reads, and whether that key itself is outside. Without fields:
    /// not known.
    pub stop_tuple: dtuple_t,
    pub stop_before_key: bool,
    m_stop_tuple_found: bool,
    pub row_read_type: row_read_type_t,
    /// A condition was pushed for this index.
    pub idx_cond: bool,
    /// `HANDLER`: goes back and forth, and has to see every record of a unique search.
    pub used_in_HANDLER: bool,
    pub pcur: btr_pcur_t,
    /// The row in the clustered index, where another is read with locks
    pub clust_pcur: btr_pcur_t,
    mode: page_cur_mode_t,
    /// Locks taken for the row last read: on the record of the index and on that of the clustered index
    new_rec_lock: [bool; 2],
    n_rows_fetched: usize,
    fetch_cache: VecDeque<(Vec<u8>, usize, bool)>,
    /// How the read-ahead ended
    fetch_end: Option<dberr_t>,
    offsets: Offsets,
    clust_offsets: Offsets,
    /// The search of a spatial index
    rtr_info: Option<rtr_info_t>,
    /// The document that the row last read is
    pub fts_doc_id: u64,
}

fn index_corruption(rec: usize, next: usize, page_no: page_no_t, index: &dict_index_t, then: &str) -> String {
    let (name, table) = (&index.name, index.table.name.replace('/', "`.`"));
    format!(
        "Index corruption: rec offs {rec} next offs {next}, page no {page_no}, index {name} of table `{table}`. {then}"
    )
}

/// `btr_index_rec_validate`: whether each value has a length that its column allows
fn btr_index_rec_validate(index: &dict_index_t, offsets: &Offsets) -> bool {
    (0..index.fields.len().min(offsets.n_fields())).all(|i| {
        let field = index.get_physical_field(i);
        let fixed = match field.col.typ.mtype {
            DATA_POINT if index.is_spatial() => field.fixed_len as usize,
            _ => field.col.typ.get_fixed_size(offsets.comp()),
        };
        let (_, len) = offsets.nth_low(index.get_field_off_pos(i));
        match field.prefix_len as usize {
            _ if matches!(
                len,
                UNIV_SQL_NULL | UNIV_SQL_ADD_COL_DEFAULT | UNIV_SQL_INSTANT_DROP_COL
            ) =>
            {
                true
            }
            0 => fixed == 0 || len as usize == fixed,
            prefix => len as usize <= prefix,
        }
    })
}

/// What becomes of the record the cursor is on
enum Step {
    Next,
    /// The row is there, in the clustered index if there is a version or a clustered record of it.
    Row,
    End(dberr_t),
    /// Not a lock could be had: the caller waits and comes back.
    Wait(dberr_t),
}

impl row_prebuilt_t {
    /// For another scan, or none
    pub fn clear_scan(&mut self) {
        self.fetch_cache.clear();
        self.fetch_end = None;
        self.n_rows_fetched = 0;
        self.new_rec_lock = [false; 2];
        self.m_stop_tuple_found = false;
        // Pages that a search has still to read stay in the tree for it.
        self.rtr_info = None;
        if self.row_read_type == ROW_READ_DID_SEMI_CONSISTENT {
            self.row_read_type = ROW_READ_TRY_SEMI_CONSISTENT;
        }
    }

    /// The cursor on the clustered index that an update or a delete of the row last read goes by
    pub fn row_cursor(&mut self) -> &mut btr_pcur_t {
        if self.index == 0 {
            &mut self.pcur
        } else {
            &mut self.clust_pcur
        }
    }

    /// `row_search_mvcc`: reads a row by the index: with `ROW_SEL_FIRST` the first one that `search_tuple` and `mode` say, then
    /// the next or the one before. Waits for locks as long as `trx.lock_wait_timeout` says. `DB_RECORD_NOT_FOUND`,
    /// `DB_END_OF_INDEX`: there is none.
    pub fn row_search_mvcc(
        &mut self,
        table: &dict_table_t,
        trx: &mut trx_t,
        mode: page_cur_mode_t,
        match_mode: row_sel_match_mode_t,
        direction: row_sel_direction_t,
        sink: &mut dyn RowSink,
    ) -> DbResult<()> {
        let index = table.indexes.get(self.index).ok_or(dberr_t::DB_ERROR)?.clone();
        let index = &*index;
        if direction == ROW_SEL_FIRST {
            self.clear_scan();
            self.mode = mode;
        } else {
            if let Some((v, o, clust)) = self.fetch_cache.pop_front() {
                self.n_rows_fetched += 1;
                let i = if clust { index.clust_index() } else { index };
                rec_get_offsets(&v, o, i, &mut self.offsets, ULINT_UNDEFINED);
                return sink.store(i, &v, o, &self.offsets);
            }
            if let Some(e) = self.fetch_end.take() {
                return Err(e);
            }
        }
        self.new_rec_lock = [false; 2];
        if index.is_spatial() && !(PAGE_CUR_CONTAIN..=PAGE_CUR_MBR_EQUAL).contains(&self.mode) {
            return Err(dberr_t::DB_END_OF_INDEX);
        }
        let unique_search = match_mode == ROW_SEL_EXACT
            && index.is_unique()
            && self.search_tuple.n_fields() == index.n_uniq
            && (index.is_clustered() || !self.search_tuple.contains_null(index.n_uniq));
        if unique_search && direction != ROW_SEL_FIRST && !self.used_in_HANDLER {
            // The first call has given the only one.
            return Err(dberr_t::DB_RECORD_NOT_FOUND);
        }
        if table.is_intrinsic() {
            self.sql_stat_start = false;
        } else {
            trx.start_if_not_started(false)?;
        }
        if self.sql_stat_start {
            if self.select_lock_type == LOCK_NONE {
                trx.assign_read_view();
            } else {
                let mode = if self.select_lock_type == LOCK_S {
                    LOCK_IS
                } else {
                    LOCK_IX
                };
                loop {
                    match lock_table(table, mode, trx, SELECT_ORDINARY) {
                        Err(dberr_t::DB_LOCK_WAIT) => lock_wait_suspend_thread(trx, trx.lock_wait_timeout)?,
                        r => break r?,
                    }
                }
            }
            self.sql_stat_start = false;
        } else if self.select_lock_type == LOCK_NONE {
            trx.assign_read_view();
        }
        let scan = Scan {
            index,
            unique_search,
            match_mode,
            direction,
            moves_up: match direction {
                ROW_SEL_FIRST => matches!(self.mode, PAGE_CUR_GE | PAGE_CUR_G),
                d => d == ROW_SEL_NEXT,
            },
            gap_locks: trx.isolation_level > READ_COMMITTED && self.select_lock_type != LOCK_NONE,
        };
        if index.is_spatial() {
            self.rtr_scan(&scan, trx, sink)
        } else {
            self.scan(&scan, trx, sink)
        }
    }

    /// What `row_search_mvcc` does for a spatial index, whose records have no order
    fn rtr_scan(&mut self, s: &Scan<'_>, trx: &mut trx_t, sink: &mut dyn RowSink) -> DbResult<()> {
        let index = s.index;
        let key = rtr_get_mbr_from_tuple(&self.search_tuple);
        let locks = rtr_locks_t {
            lock_type: self.select_lock_type,
            mode: self.select_mode,
            need_prdt: s.gap_locks,
        };
        if s.direction == ROW_SEL_FIRST {
            self.rtr_info.insert(rtr_info_t::default()).restart(index);
        }
        loop {
            if trx.is_interrupted() {
                return self.end(dberr_t::DB_INTERRUPTED, sink, index);
            }
            self.new_rec_lock = [false; 2];
            let info = self.rtr_info.as_mut().ok_or(dberr_t::DB_ERROR)?;
            let (v, rec, max_trx_id) = match info.move_to_next(index, &key, self.mode, &locks, trx) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    let e = if s.match_mode == ROW_SEL_ANY {
                        dberr_t::DB_END_OF_INDEX
                    } else {
                        dberr_t::DB_RECORD_NOT_FOUND
                    };
                    return self.end(e, sink, index);
                }
                Err(dberr_t::DB_LOCK_WAIT) => {
                    lock_wait_suspend_thread(trx, trx.lock_wait_timeout)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            rec_get_offsets(&v, rec, index, &mut self.offsets, ULINT_UNDEFINED);
            let by_version = self.select_lock_type == LOCK_NONE
                && trx.isolation_level != READ_UNCOMMITTED
                && !index.table.is_temporary()
                && trx.read_view.as_ref().is_some_and(|view| !view.sees(max_trx_id));
            if !by_version && rec_get_deleted_flag(&v, rec, self.offsets.comp()) {
                continue;
            }
            match self.via_clust(None, (&v, rec), index, trx, sink)? {
                Step::Row if self.fetch_cache.is_empty() => {
                    self.n_rows_fetched += 1;
                    return Ok(());
                }
                Step::Row if self.fetch_cache.len() >= MYSQL_FETCH_CACHE_SIZE => {
                    return self.first_of_cache(sink, index);
                }
                Step::Row | Step::Next => (),
                Step::End(e) => return self.end(e, sink, index),
                Step::Wait(dberr_t::DB_LOCK_WAIT) => {
                    self.rtr_info.as_mut().expect("the search goes on").push_back(v, rec);
                    self.new_rec_lock = [false; 2];
                    lock_wait_suspend_thread(trx, trx.lock_wait_timeout)?;
                }
                Step::Wait(e) => return Err(e),
            }
        }
    }

    fn scan(&mut self, s: &Scan<'_>, trx: &mut trx_t, sink: &mut dyn RowSink) -> DbResult<()> {
        let index = s.index;
        let mut mtr = mtr_t::start();
        let mut step = None;
        if s.direction != ROW_SEL_FIRST {
            let (process, _) = self.restore_position(&mut mtr, index, s.moves_up)?;
            if process {
                if self.row_read_type == ROW_READ_DID_SEMI_CONSISTENT {
                    self.row_read_type = ROW_READ_TRY_SEMI_CONSISTENT;
                }
            } else if self.row_read_type != ROW_READ_DID_SEMI_CONSISTENT {
                step = Some(Step::Next);
            }
        } else if self.search_tuple.n_fields() > 0 {
            self.pcur
                .open(&mut mtr, index, &self.search_tuple, self.mode, BTR_SEARCH_LEAF)?;
            if !s.moves_up && s.gap_locks && !page_rec_is_supremum(self.pcur.rec()) {
                let next = page_rec_get_next(mtr.page(self.pcur.block()), self.pcur.rec());
                step = self
                    .lock(&mtr, index, next, LOCK_GAP, trx, self.select_mode)
                    .err()
                    .map(Step::Wait);
            }
        } else {
            self.pcur
                .open_at_side(&mut mtr, self.mode == PAGE_CUR_G, index, BTR_SEARCH_LEAF)?;
        }
        let mut did_semi_consistent_read = false;
        // Whether the cursor was on a record of this page that is before the end of the range
        let mut prev_rec = false;
        loop {
            let now = match step.take() {
                Some(s) => s,
                None if trx.is_interrupted() => {
                    self.pcur.store_position(&mtr, index);
                    return self.end(dberr_t::DB_INTERRUPTED, sink, index);
                }
                None => {
                    did_semi_consistent_read = false;
                    self.new_rec_lock = [false; 2];
                    self.process(&mut mtr, s, trx, sink, &mut did_semi_consistent_read, &mut prev_rec)?
                }
            };
            match now {
                Step::Row => {
                    if self.fetch_cache.is_empty() || self.select_lock_type != LOCK_NONE {
                        self.pcur.store_position(&mtr, index);
                        if self.row_read_type != ROW_READ_WITH_LOCKS {
                            self.row_read_type = if did_semi_consistent_read {
                                ROW_READ_DID_SEMI_CONSISTENT
                            } else {
                                ROW_READ_TRY_SEMI_CONSISTENT
                            };
                        }
                        self.n_rows_fetched += 1;
                        return Ok(());
                    }
                    if self.fetch_cache.len() >= MYSQL_FETCH_CACHE_SIZE {
                        self.pcur.store_position(&mtr, index);
                        drop(mtr);
                        return self.first_of_cache(sink, index);
                    }
                }
                Step::Next => (),
                Step::End(e) => return self.end(e, sink, index),
                Step::Wait(e) => {
                    self.pcur.store_position(&mtr, index);
                    mtr.commit();
                    self.new_rec_lock = [false; 2];
                    if e != dberr_t::DB_LOCK_WAIT {
                        return Err(e);
                    }
                    lock_wait_suspend_thread(trx, trx.lock_wait_timeout)?;
                    mtr = mtr_t::start();
                    // The record may be another one now; it is looked at from the beginning.
                    self.restore_position(&mut mtr, index, s.moves_up)?;
                    prev_rec = false;
                    continue;
                }
            }
            let moved = if s.moves_up {
                self.pcur.move_to_next(&mut mtr, index)?
            } else {
                self.pcur.move_to_prev(&mut mtr, index)?
            };
            if !moved {
                self.pcur.store_position(&mtr, index);
                let e = if s.match_mode == ROW_SEL_ANY {
                    dberr_t::DB_END_OF_INDEX
                } else {
                    dberr_t::DB_RECORD_NOT_FOUND
                };
                return self.end(e, sink, index);
            }
        }
    }

    fn first_of_cache(&mut self, sink: &mut dyn RowSink, index: &dict_index_t) -> DbResult<()> {
        let (v, o, clust) = self.fetch_cache.pop_front().ok_or(dberr_t::DB_ERROR)?;
        self.n_rows_fetched += 1;
        let i = if clust { index.clust_index() } else { index };
        rec_get_offsets(&v, o, i, &mut self.offsets, ULINT_UNDEFINED);
        sink.store(i, &v, o, &self.offsets)
    }

    /// The scan is at its end: rows read ahead come first.
    fn end(&mut self, e: dberr_t, sink: &mut dyn RowSink, index: &dict_index_t) -> DbResult<()> {
        if self.fetch_cache.is_empty() {
            return Err(e);
        }
        self.fetch_end = Some(e);
        self.first_of_cache(sink, index)
    }

    /// `sel_restore_position_for_mysql`: whether the cursor is on a record that was not given yet, and whether it is on the
    /// same as before
    fn restore_position(&mut self, mtr: &mut mtr_t, index: &dict_index_t, moves_up: bool) -> DbResult<(bool, bool)> {
        let p = &mut self.pcur;
        let same = p.restore_position(mtr, index, BTR_SEARCH_LEAF)?;
        let process = match p.rel_pos {
            BTR_PCUR_ON => {
                if !same && moves_up {
                    p.move_to_next(mtr, index)?;
                }
                !same
            }
            BTR_PCUR_AFTER => {
                p.pos_state = BTR_PCUR_IS_POSITIONED;
                if p.is_on_user_rec() && !moves_up {
                    p.move_to_prev(mtr, index)?;
                }
                true
            }
            BTR_PCUR_BEFORE => {
                if p.is_positioned_optimistic() {
                    p.pos_state = BTR_PCUR_IS_POSITIONED;
                    if self.mode == PAGE_CUR_GE && p.is_on_user_rec() && !moves_up {
                        p.move_to_prev(mtr, index)?;
                    }
                } else if moves_up && p.is_on_user_rec() {
                    p.move_to_next(mtr, index)?;
                }
                true
            }
            _ => true,
        };
        Ok((process, same))
    }

    /// `sel_set_rec_lock`
    fn lock(
        &mut self,
        mtr: &mtr_t,
        index: &dict_index_t,
        rec: usize,
        gap_mode: u32,
        trx: &mut trx_t,
        sel: select_mode,
    ) -> DbResult<bool> {
        if index.table.is_temporary() {
            return Ok(false);
        }
        let b = self.pcur.block();
        rec_get_offsets(mtr.page(b), rec, index, &mut self.offsets, ULINT_UNDEFINED);
        lock_rec_read_check_and_lock(
            mtr,
            b,
            rec,
            index,
            &self.offsets,
            sel,
            self.select_lock_type,
            gap_mode,
            trx,
        )
    }

    /// `row_compare_row_to_range`: whether the record can be in the range, whether the gap before it can, and whether nothing
    /// of the range comes behind it
    fn compare_to_range(&self, p: &[u8], rec: usize, s: &Scan<'_>) -> (bool, bool, bool) {
        let index = s.index;
        let at_key = || {
            index.is_clustered()
                && self.mode == PAGE_CUR_GE
                && s.direction == ROW_SEL_FIRST
                && self.search_tuple.n_fields() == index.n_uniq
                && cmp_dtuple_rec(&self.search_tuple, p, rec, index, &self.offsets).is_eq()
        };
        let deleted = rec_get_deleted_flag(p, rec, self.offsets.comp());
        if !s.gap_locks || s.unique_search && !deleted || at_key() {
            return (true, false, false);
        }
        let stop_len = self.stop_tuple.n_fields();
        if self.used_in_HANDLER
            || !index.is_clustered()
            || !s.moves_up
            || !matches!(self.mode, PAGE_CUR_GE | PAGE_CUR_G)
            || !(1..=index.n_uniq).contains(&stop_len)
        {
            return (true, true, false);
        }
        match cmp_dtuple_rec(&self.stop_tuple, p, rec, index, &self.offsets) {
            std::cmp::Ordering::Less => (false, !self.m_stop_tuple_found, false),
            std::cmp::Ordering::Equal => (!self.stop_before_key, true, stop_len == index.n_uniq),
            std::cmp::Ordering::Greater => (true, true, false),
        }
    }

    /// A record leads to no other one. Whoever dumps a damaged table with `innodb_force_recovery` gets what the other pages have.
    #[cold]
    fn skip_damage(&mut self, page_no: page_no_t, supremum: usize, next_offs: usize, s: &Scan<'_>) -> DbResult<Step> {
        let text = |then| index_corruption(self.pcur.rec(), next_offs, page_no, s.index, then);
        if srv_force_recovery() == 0 || !s.moves_up {
            let then = "Run CHECK TABLE. You may need to restore from a backup, or dump + drop + reimport the table.";
            ib_log(ERROR_LEVEL, ER_IB_MSG_1033, &text(then));
            return Err(dberr_t::DB_CORRUPTION);
        }
        let text = text("We try to skip the rest of the page.");
        ib_log(INFORMATION_LEVEL, ER_IB_MSG_1034, &text);
        self.pcur.btr_cur.rec = supremum;
        Ok(Step::Next)
    }

    /// What `rec_loop` does with one record
    fn process(
        &mut self,
        mtr: &mut mtr_t,
        s: &Scan<'_>,
        trx: &mut trx_t,
        sink: &mut dyn RowSink,
        did_semi: &mut bool,
        prev_rec: &mut bool,
    ) -> DbResult<Step> {
        let index = s.index;
        let (b, mut rec) = (self.pcur.block(), self.pcur.rec());
        let locking = self.select_lock_type != LOCK_NONE;
        if page_rec_is_infimum(rec) {
            *prev_rec = false;
            return Ok(Step::Next);
        }
        if page_rec_is_supremum(rec) {
            if std::mem::take(prev_rec) && s.moves_up && !self.idx_cond && self.stop_tuple.n_fields() > 0 {
                // The last record of the page may be the last of the range.
                let page = mtr.page(b);
                let last = page_rec_get_prev(page, rec);
                rec_get_offsets(page, last, index, &mut self.offsets, ULINT_UNDEFINED);
                let c = cmp_dtuple_rec(&self.stop_tuple, page, last, index, &self.offsets);
                if c.is_lt() || c.is_eq() && self.stop_before_key {
                    return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
                }
            }
            if s.gap_locks
                && let Err(e) = self.lock(mtr, index, rec, LOCK_ORDINARY, trx, self.select_mode)
            {
                return Ok(Step::Wait(e));
            }
            return Ok(Step::Next);
        }
        let next_offs = rec_get_next_offs(mtr.page(b), rec, page_is_comp(mtr.page(b)));
        let page = mtr.page(b);
        if next_offs < page_get_supremum_offset(page) || next_offs >= page.len() - PAGE_DIR {
            return self.skip_damage(mtr.id(b).page_no, page_get_supremum_offset(page), next_offs, s);
        }
        rec_get_offsets(page, rec, index, &mut self.offsets, ULINT_UNDEFINED);
        if srv_force_recovery() > 0
            && !(rec_validate(rec, &self.offsets, page.len()) && btr_index_rec_validate(index, &self.offsets))
        {
            let text = index_corruption(rec, next_offs, mtr.id(b).page_no, index, "We try to skip the record.");
            ib_log(INFORMATION_LEVEL, ER_IB_MSG_1035, &text);
            *prev_rec = false;
            return Ok(Step::Next);
        }
        *prev_rec = true;
        let same = match s.match_mode {
            ROW_SEL_ANY => true,
            ROW_SEL_EXACT => cmp_dtuple_rec(&self.search_tuple, mtr.page(b), rec, index, &self.offsets).is_eq(),
            ROW_SEL_EXACT_PREFIX => {
                cmp_dtuple_is_prefix_of_rec(&self.search_tuple, mtr.page(b), rec, index, &self.offsets)
            }
        };
        if !same {
            if s.gap_locks
                && let Err(e) = self.lock(mtr, index, rec, LOCK_GAP, trx, self.select_mode)
            {
                return Ok(Step::Wait(e));
            }
            self.pcur.store_position(mtr, index);
            // This record may be the next one that is asked for.
            self.pcur.rel_pos = BTR_PCUR_BEFORE;
            return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
        }
        let mut version: Option<(Vec<u8>, usize)> = None;
        let mut via_clust = false;
        if locking && !index.table.is_temporary() {
            let (in_range, gap, at_end) = self.compare_to_range(mtr.page(b), rec, s);
            let lock_type = match (in_range, gap) {
                (true, true) => LOCK_ORDINARY,
                (true, false) => LOCK_REC_NOT_GAP,
                (false, true) => LOCK_GAP,
                (false, false) => return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND)),
            };
            let semi = self.row_read_type == ROW_READ_TRY_SEMI_CONSISTENT && !s.unique_search && index.is_clustered();
            let sel = if semi { SELECT_SKIP_LOCKED } else { self.select_mode };
            match self.lock(mtr, index, rec, lock_type, trx, sel) {
                Ok(new) => {
                    self.new_rec_lock[0] = new && trx.isolation_level <= READ_COMMITTED;
                    self.m_stop_tuple_found |= at_end;
                }
                Err(dberr_t::DB_SKIP_LOCKED) if self.select_mode == SELECT_SKIP_LOCKED => return Ok(Step::Next),
                Err(dberr_t::DB_SKIP_LOCKED) => {
                    // `row_sel_build_committed_vers_for_mysql`
                    let page = mtr.page(b);
                    match row_vers_build_for_semi_consistent_read(page, rec, index, &mut self.offsets)? {
                        SemiConsistent::None => return Ok(Step::Next),
                        SemiConsistent::Older(v) => version = Some(v),
                        SemiConsistent::Current => (),
                    }
                    *did_semi = true;
                }
                Err(e) => return Ok(Step::Wait(e)),
            }
            if !in_range {
                return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
            }
        } else if trx.isolation_level == READ_UNCOMMITTED || index.table.is_temporary() {
            // The newest version, whoever made it
        } else if let Some(view) = trx.read_view.clone() {
            let page = mtr.page(b);
            if index.is_clustered() {
                let id = row_get_rec_trx_id(page, rec, index, &self.offsets);
                if !trx.sees(&view, id) && srv_force_recovery() < SRV_FORCE_NO_UNDO_LOG_SCAN {
                    let sees = |id| trx.sees(&view, id);
                    let v = row_vers_build_for_consistent_read(page, rec, index, &mut self.offsets, sees)?;
                    let Some(v) = v else { return Ok(Step::Next) };
                    version = Some(v);
                }
            } else if !view.sees(page_get_max_trx_id(page)) {
                match self.check_cond(sink, index, page, rec)? {
                    ICP_NO_MATCH => return Ok(Step::Next),
                    ICP_OUT_OF_RANGE => {
                        self.pcur.store_position(mtr, index);
                        return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
                    }
                    ICP_MATCH => via_clust = true,
                }
            }
        }
        if !via_clust {
            let page = version.as_ref().map_or(mtr.page(b), |v| &v.0);
            rec = version.as_ref().map_or(rec, |v| v.1);
            if rec_get_deleted_flag(page, rec, self.offsets.comp()) {
                if !*did_semi {
                    self.unlock_latched(Some(mtr), index, &trx.shared);
                }
                if index.is_clustered() && s.unique_search && !self.used_in_HANDLER {
                    return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
                }
                return Ok(Step::Next);
            }
            match self.check_cond(sink, index, page, rec)? {
                ICP_NO_MATCH => {
                    if !*did_semi {
                        self.unlock_latched(Some(mtr), index, &trx.shared);
                    }
                    return Ok(Step::Next);
                }
                ICP_OUT_OF_RANGE => {
                    self.pcur.store_position(mtr, index);
                    return Ok(Step::End(dberr_t::DB_RECORD_NOT_FOUND));
                }
                ICP_MATCH => via_clust = !index.is_clustered() && self.need_to_access_clustered,
            }
        }
        if via_clust {
            let page = mtr.page(b);
            return self.via_clust(Some(mtr), (page, rec), index, trx, sink);
        }
        let page = version.as_ref().map_or(mtr.page(b), |v| &v.0);
        self.give(page, rec, index, false, sink)?;
        Ok(Step::Row)
    }

    fn check_cond(&self, sink: &mut dyn RowSink, index: &dict_index_t, p: &[u8], rec: usize) -> DbResult<icp_result> {
        if self.idx_cond {
            sink.check_cond(index, p, rec, &self.offsets)
        } else {
            Ok(ICP_MATCH)
        }
    }

    /// Hands the row over, or keeps it if rows are read ahead.
    fn give(
        &mut self,
        p: &[u8],
        rec: usize,
        index: &dict_index_t,
        clust: bool,
        sink: &mut dyn RowSink,
    ) -> DbResult<()> {
        let offsets = if clust { &self.clust_offsets } else { &self.offsets };
        if self.select_lock_type == LOCK_NONE
            && self.n_rows_fetched >= MYSQL_FETCH_CACHE_THRESHOLD
            && !self.used_in_HANDLER
        {
            let v = rec_copy(p, rec, offsets);
            self.fetch_cache.push_back((v, offsets.extra_size(), clust));
            return Ok(());
        }
        sink.store(index, p, rec, offsets)
    }

    /// `row_sel_get_clust_rec_for_mysql`: the row in the clustered index for the record of another, which lies in a page that `mtr` holds or is
    /// a copy
    fn via_clust(
        &mut self,
        mtr: Option<&mtr_t>,
        (page, rec): (&[u8], usize),
        index: &dict_index_t,
        trx: &mut trx_t,
        sink: &mut dyn RowSink,
    ) -> DbResult<Step> {
        let clust = index.clust_index();
        let mut r = dtuple_t::default();
        row_build_row_ref(&mut r, page, rec, index, &self.offsets);
        let mut clust_mtr = mtr_t::start();
        if !row_search_on_row_ref(&mut clust_mtr, &mut self.clust_pcur, BTR_SEARCH_LEAF, clust, &r)? {
            // The row was purged, or its insertion undone, and this record is still to go.
            return Ok(Step::Next);
        }
        let (cb, crec) = (self.clust_pcur.block(), self.clust_pcur.rec());
        let mut cpage = clust_mtr.page(cb);
        rec_get_offsets(cpage, crec, clust, &mut self.clust_offsets, ULINT_UNDEFINED);
        let mut version = None;
        let sec_deleted = rec_get_deleted_flag(page, rec, self.offsets.comp());
        // A record of an R-tree is a copy: its page may have changed.
        let mut check = sec_deleted || index.is_spatial() || trx.isolation_level == READ_UNCOMMITTED;
        if self.select_lock_type != LOCK_NONE {
            if !index.table.is_temporary() {
                let (sel, lock) = (self.select_mode, self.select_lock_type);
                let o = &self.clust_offsets;
                match lock_rec_read_check_and_lock(&clust_mtr, cb, crec, clust, o, sel, lock, LOCK_REC_NOT_GAP, trx) {
                    Ok(new) => self.new_rec_lock[1] = new && trx.isolation_level <= READ_COMMITTED,
                    Err(dberr_t::DB_SKIP_LOCKED) => return Ok(Step::Next),
                    Err(e) => return Ok(Step::Wait(e)),
                }
            }
            self.clust_pcur.store_position(&clust_mtr, clust);
        } else if trx.isolation_level != READ_UNCOMMITTED
            && !index.table.is_temporary()
            && let Some(view) = trx.read_view.clone()
            && !trx.sees(&view, row_get_rec_trx_id(cpage, crec, clust, &self.clust_offsets))
        {
            let sees = |id| trx.sees(&view, id);
            let v = row_vers_build_for_consistent_read(cpage, crec, clust, &mut self.clust_offsets, sees)?;
            let Some(v) = v else { return Ok(Step::Next) };
            version = Some(v);
            check = true;
        }
        let mut crec = crec;
        if let Some(v) = &version {
            (cpage, crec) = (&v.0, v.1);
        }
        let deleted = rec_get_deleted_flag(cpage, crec, self.clust_offsets.comp());
        let wrong = check
            && !sec_rec_is_for_clust_rec(
                (page, rec, &self.offsets),
                index,
                (cpage, crec, &self.clust_offsets),
                clust,
            )?;
        if deleted || wrong {
            if deleted && version.is_none() {
                self.unlock_latched(mtr, index, &trx.shared);
            }
            return Ok(Step::Next);
        }
        if self.need_to_access_clustered {
            self.give(cpage, crec, clust, true, sink)?;
        } else {
            // The version is the one that is seen, and the index has all that is wanted: also the virtual columns.
            self.give(page, rec, index, false, sink)?;
        }
        Ok(Step::Row)
    }

    /// `try_unlock`, `row_unlock_for_mysql` while the record of the index is latched
    fn unlock_latched(&mut self, mtr: Option<&mtr_t>, index: &dict_index_t, trx: &Arc<trx_shared_t>) {
        if std::mem::take(&mut self.new_rec_lock[0])
            && let Some(mtr) = mtr
        {
            let (b, rec) = (self.pcur.block(), self.pcur.rec());
            let heap_no = page_rec_get_heap_no(mtr.page(b), rec);
            lock_rec_unlock(mtr.id(b), heap_no, self.select_lock_type, trx);
        }
        if std::mem::take(&mut self.new_rec_lock[1]) && !index.is_clustered() {
            let mut m = mtr_t::start();
            let clust = index.clust_index();
            if let Ok(true) = self.clust_pcur.restore_position(&mut m, clust, BTR_SEARCH_LEAF) {
                let (b, rec) = (self.clust_pcur.block(), self.clust_pcur.rec());
                let heap_no = page_rec_get_heap_no(m.page(b), rec);
                lock_rec_unlock(m.id(b), heap_no, self.select_lock_type, trx);
            }
        }
    }

    /// `row_unlock_for_mysql`: the row last read does not match: its locks go, with READ COMMITTED.
    pub fn row_unlock(&mut self, table: &dict_table_t, trx: &Arc<trx_shared_t>) -> DbResult<()> {
        if self.row_read_type == ROW_READ_DID_SEMI_CONSISTENT || self.new_rec_lock == [false; 2] {
            self.new_rec_lock = [false; 2];
            return Ok(());
        }
        let Some(index) = table.indexes.get(self.index) else {
            return Ok(());
        };
        let mut mtr = mtr_t::start();
        // Of a spatial index only the lock on the row goes.
        if index.is_spatial() || self.pcur.restore_position(&mut mtr, index, BTR_SEARCH_LEAF)? {
            self.unlock_latched(Some(&mtr), index, trx);
        }
        self.new_rec_lock = [false; 2];
        Ok(())
    }
}

struct Scan<'a> {
    index: &'a dict_index_t,
    unique_search: bool,
    match_mode: row_sel_match_mode_t,
    direction: row_sel_direction_t,
    moves_up: bool,
    /// Gaps are locked too: a locking read with REPEATABLE READ or more
    gap_locks: bool,
}

/// `row_sel_sec_rec_is_for_clust_rec`: whether a version of a row has the values of the record of a secondary index
fn sec_rec_is_for_clust_rec(
    sec: rec_ref<'_>,
    index: &dict_index_t,
    c: rec_ref<'_>,
    clust: &dict_index_t,
) -> DbResult<bool> {
    if rec_get_deleted_flag(c.0, c.1, c.2.comp()) {
        return Ok(false);
    }
    let mut row = dtuple_t::default();
    if index.has_virtual() {
        row_build(&mut row, c.0, c.1, clust, c.2);
        row_compute_v_cols(&mut row, &clust.table)?;
    }
    for i in 0..index.n_user_defined_cols {
        let f = index.get_field(i);
        if f.col.is_virtual() {
            let mut v = row.v_field(f.col.ind as usize);
            if f.prefix_len > 0 {
                v = v.map(|v| &v[..dtype_get_at_most_n_mbchars(&f.col.typ, f.prefix_len as usize, v)]);
            }
            let sv = rec_get_nth_field(sec.0, sec.1, sec.2, index, i);
            if cmp_data(f.col.typ.mtype, f.col.typ.prtype, true, v, sv).is_ne() {
                return Ok(false);
            }
            continue;
        }
        let pos = clust
            .get_col_pos(f.col.ind as usize, false, false)
            .ok_or(dberr_t::DB_CORRUPTION)?;
        let mut v = rec_get_nth_field(c.0, c.1, c.2, clust, pos);
        let sv = rec_get_nth_field(sec.0, sec.1, sec.2, index, i);
        let mut prefix = Vec::new();
        if let (true, Some(whole), Some(sv)) = (f.prefix_len > 0, v, sv) {
            let (typ, n) = (&f.col.typ, f.prefix_len as usize);
            let ext = c.2.nth_extern(clust, pos);
            let local = &whole[..whole.len() - if ext { BTR_EXTERN_FIELD_REF_SIZE } else { 0 }];
            let mut part = &local[..dtype_get_at_most_n_mbchars(typ, n, local)];
            if ext && (part.len() < sv.len() || clust.table.has_atomic_blobs() && sv.is_empty()) {
                // `row_sel_sec_rec_is_for_blob`
                prefix.extend_from_slice(local);
                let r = ref_t::parse(whole);
                lob_read(&buf_pool(), &r, n.saturating_sub(local.len()), &mut prefix)?;
                if prefix.is_empty() {
                    return Ok(false);
                }
                part = &prefix[..dtype_get_at_most_n_mbchars(typ, n, &prefix)];
            }
            v = Some(part);
        }
        if let (true, Some(v), Some(sv)) = (index.is_spatial() && i == 0, v, sv) {
            let (_, mbr) = rtr_mbr_of_value(index, v, c.2.nth_extern(clust, pos))?;
            if !mbr_equal_physically(&mbr, &read_mbr(sv)) {
                return Ok(false);
            }
            continue;
        }
        if cmp_data(f.col.typ.mtype, f.col.typ.prtype, true, v, sv).is_ne() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `row_search_max_autoinc`: the greatest value of an AUTO_INCREMENT column, 0 if there is none above. An index has to begin with
/// the column; without one every row is looked at.
pub fn row_search_max_autoinc(table: &dict_table_t, col: usize) -> DbResult<u64> {
    let by_col = |i: &&Arc<dict_index_t>| i.get_field(0).col.ind as usize == col && !i.get_field(0).col.is_virtual();
    let index = table.indexes.iter().find(by_col);
    let (index, first) = (index.unwrap_or(table.first_index()), index.is_some());
    let pos = index.get_col_pos(col, false, false).ok_or(dberr_t::DB_CORRUPTION)?;
    let typ = table.cols[col].typ;
    let mut max = 0;
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    let mut offsets = Offsets::new();
    // Descending keys have the greatest value first.
    let forth = !first || !index.get_field(0).is_ascending;
    pcur.open_at_side(&mut mtr, forth, index, BTR_SEARCH_LEAF)?;
    while if forth {
        pcur.move_to_next_user_rec(&mut mtr, index)?
    } else {
        pcur.move_to_prev_user_rec(&mut mtr, index)?
    } {
        let (p, rec) = (mtr.page(pcur.block()), pcur.rec());
        if rec_get_deleted_flag(p, rec, table.is_comp()) {
            continue;
        }
        rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
        if let Some(v) = rec_get_nth_field(p, rec, &offsets, index, pos) {
            max = max.max(autoinc_value(&typ, v));
        }
        if first {
            break;
        }
    }
    Ok(max)
}

/// `row_parse_int`
fn autoinc_value(typ: &dtype_t, v: &[u8]) -> u64 {
    match typ.mtype {
        DATA_INT => {
            let n = v.iter().fold(0u64, |a, b| a << 8 | *b as u64);
            if typ.prtype & DATA_UNSIGNED != 0 {
                return n;
            }
            // The sign bit is stored turned round.
            let sign = 1u64 << (8 * v.len() - 1);
            if n & sign != 0 { n ^ sign } else { 0 }
        }
        DATA_FLOAT => f32::from_le_bytes(v.try_into().unwrap_or_default()).max(0.0) as u64,
        DATA_DOUBLE => mach_double_read(v).max(0.0) as u64,
        _ => 0,
    }
}
