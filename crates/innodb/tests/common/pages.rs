//! Random changes of index pages through mini-transactions, with a record type of the redo log for each kind of
//! change. The trees they belong to become nonsense, the pages stay whole.

use std::sync::Arc;

use innodb::btr0btr::*;
use innodb::btr0cur::*;
use innodb::buf0buf::*;
use innodb::data0data::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0mem::*;
use innodb::dict0sdi::*;
use innodb::fil0types::*;
use innodb::ibuf0ibuf::*;
use innodb::log0log::*;
use innodb::mach0data::*;
use innodb::mtr0log::*;
use innodb::mtr0mtr::*;
use innodb::page0cur::*;
use innodb::page0page::*;
use innodb::rem0rec::*;
use innodb::row0row::*;
use innodb::row0sel::*;
use innodb::row0upd::*;
use innodb::sync0rw::*;
use innodb::univ::*;

use super::table_from_sdi;

pub fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 33) as usize
}

/// An index and its pages of the leaf level and the one above
pub struct Target {
    pub index: Arc<dict_index_t>,
    pub levels: Vec<Vec<page_no_t>>,
}

/// The pages of every index of every table in the tablespace
pub fn targets(space: space_id_t) -> DbResult<Vec<Target>> {
    let pool = buf_pool();
    let mut out = Vec::new();
    for (typ, _, json) in dict_sdi_read_all(&pool, space)?.unwrap_or_default() {
        let Some(info) = (typ == SDI_TYPE_TABLE).then(|| table_from_sdi(&json, space)).flatten() else {
            continue;
        };
        for index in &info.table.indexes {
            let mut levels = Vec::new();
            let mut first = index.page;
            while first != FIL_NULL {
                let (mut pages, mut page_no, mut down) = (Vec::new(), first, FIL_NULL);
                while page_no != FIL_NULL {
                    let g = pool.page_get(page_id_t::new(space, page_no), RW_S_LATCH)?;
                    let p = g.data();
                    if down == FIL_NULL && !page_is_leaf(p) {
                        let rec = page_rec_get_next(p, page_get_infimum_offset(p));
                        let mut offsets = Offsets::new();
                        rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                        down = btr_node_ptr_get_child_page_no(p, rec, &offsets);
                    }
                    pages.push(page_no);
                    page_no = mach_read_from_4(p, FIL_PAGE_NEXT);
                }
                levels.push(pages);
                first = down;
            }
            out.push(Target {
                index: index.clone(),
                levels,
            });
        }
    }
    Ok(out)
}

fn nth(page: &[u8], seed: &mut u64) -> Option<usize> {
    let n = page_get_n_recs(page);
    (n > 0).then(|| page_rec_get_nth(page, 1 + random(seed) % n))
}

/// One random change of page `b`; `other` is another one of the same level.
fn change(mtr: &mut mtr_t, b: block_t, other: Option<block_t>, index: &dict_index_t, r: &mut u64) -> DbResult<()> {
    let comp = index.table.is_comp();
    let leaf = page_is_leaf(mtr.page(b));
    let mut offsets = Offsets::new();
    let Some(rec) = nth(mtr.page(b), r) else {
        // An empty page gets records from the other one.
        if let Some(o) = other {
            let (from, to, log) = mtr.pages(o, b);
            page_copy_rec_list_end(to, from, page_get_infimum_offset(from), index, log);
            mtr.modify_clock_inc(b);
        }
        return Ok(());
    };
    let full = |p: &[u8], rec, offsets: &mut Offsets| rec_get_offsets(p, rec, index, offsets, ULINT_UNDEFINED);
    let kind = random(r) % 100;
    match kind {
        0..40 => {
            let from = nth(mtr.page(b), r).unwrap();
            let after = if random(r) % 4 == 0 {
                match page_header_get_field(mtr.page(b), PAGE_LAST_INSERT) {
                    0 => rec,
                    o => o,
                }
            } else {
                rec
            };
            let (p, log) = mtr.page_mut(b);
            if leaf {
                let mut t = dtuple_t::default();
                full(p, from, &mut offsets);
                row_rec_to_index_entry(&mut t, p, from, index, &offsets);
                t.info_bits &= REC_INFO_DELETED_FLAG;
                page_cur_tuple_insert(p, after, index, &t, &mut Vec::new(), &mut offsets, log);
            } else {
                let copy = p.to_vec();
                full(p, from, &mut offsets);
                page_cur_insert_rec_low(p, after, index, &copy, from, &offsets, log);
            }
        }
        40..60 => {
            let (p, log) = mtr.page_mut(b);
            full(p, rec, &mut offsets);
            page_cur_delete_rec(p, rec, index, &offsets, false, log);
            mtr.modify_clock_inc(b);
        }
        60..70 if leaf => {
            let (p, log) = mtr.page_mut(b);
            let val = !rec_get_deleted_flag(p, rec, comp);
            if index.is_clustered() {
                full(p, rec, &mut offsets);
                let (trx_id, roll_ptr) = (random(r) as u64 * 5000, random(r) as u64 * 9_000_000);
                rec_set_deleted_flag(p, rec, comp, true);
                let pos = index.get_field_off_pos(index.get_sys_col_pos(DATA_TRX_ID).unwrap());
                row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
                btr_cur_del_mark_set_clust_rec_log(p, rec, index, trx_id, roll_ptr, log);
            } else {
                btr_cur_del_mark_set_sec_rec_low(p, rec, val, log);
            }
        }
        70..85 if leaf => {
            let (p, log) = mtr.page_mut(b);
            full(p, rec, &mut offsets);
            let mut u = upd_t::new();
            u.info_bits = rec_get_info_bits(p, rec, comp);
            for i in 0..index.n_fields {
                let sys = index.get_col(i).typ.mtype == DATA_SYS;
                if sys || offsets.nth_extern(index, i) || offsets.nth_default(index, i) || random(r) % 3 != 0 {
                    continue;
                }
                if let Some(v) = rec_get_nth_field(p, rec, &offsets, index, i) {
                    let new: Vec<u8> = v.iter().map(|b| b ^ random(r) as u8).collect();
                    u.push(i, index.get_col(i).typ, Some(&new));
                }
            }
            let (trx_id, roll_ptr) = (random(r) as u64 * 5000, random(r) as u64 * 9_000_000);
            if index.is_clustered() {
                let pos = index.get_field_off_pos(index.get_sys_col_pos(DATA_TRX_ID).unwrap());
                row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
            }
            row_upd_rec_in_place(p, rec, index, &offsets, &u);
            let flags = if index.is_clustered() { 0 } else { BTR_KEEP_SYS_FLAG };
            btr_cur_update_in_place_log(flags, p, rec, index, &u, trx_id, roll_ptr, log);
        }
        85..90 => {
            let (p, log) = mtr.page_mut(b);
            btr_page_reorganize_low(p, index, log);
            mtr.modify_clock_inc(b);
        }
        90..92 => {
            let (p, log) = mtr.page_mut(b);
            page_delete_rec_list_end(p, rec, index, false, log);
            mtr.modify_clock_inc(b);
        }
        92..94 => {
            let (p, log) = mtr.page_mut(b);
            page_delete_rec_list_start(p, rec, index, false, log);
            mtr.modify_clock_inc(b);
        }
        94..96 if other.is_some() => {
            let (from, to, log) = mtr.pages(other.unwrap(), b);
            page_create_empty(to, index, log);
            if let Some(rec) = nth(from, r) {
                page_copy_rec_list_end(to, from, rec, index, log);
            }
            mtr.modify_clock_inc(b);
        }
        96..98 if other.is_some() => {
            let (from, to, log) = mtr.pages(other.unwrap(), b);
            if page_get_data_size(from) + 2 * page_get_n_recs(from) < page_get_max_insert_size(to, 1)
                && let Some(rec) = nth(from, r)
            {
                page_copy_rec_list_start(to, from, rec, index, log);
            }
        }
        98 if leaf && index.is_sec_or_ibuf() => {
            let before = page_get_max_insert_size_after_reorganize(mtr.page(b), 1);
            let (p, log) = mtr.page_mut(b);
            page_update_max_trx_id(p, random(r) as u64 * 5000, log);
            page_delete_rec_list_end(p, rec, index, false, log);
            mtr.modify_clock_inc(b);
            ibuf_update_free_bits_low(mtr, b, before)?;
        }
        _ => {
            let (p, log) = mtr.page_mut(b);
            btr_set_min_rec_mark(p, rec, log);
        }
    }
    Ok(())
}

/// `steps` mini-transactions of one to four changes
pub fn work(targets: &[Target], mut seed: u64, steps: usize) -> DbResult<()> {
    let r = &mut seed;
    for _ in 0..steps {
        log_sys().free_check();
        let t = &targets[random(r) % targets.len()];
        let level = &t.levels[random(r) % t.levels.len()];
        let mut mtr = mtr_t::start();
        let id = |no| page_id_t::new(t.index.space, no);
        // Latched in the order of their numbers, so that two threads do not wait for each other.
        let (a, b) = (level[random(r) % level.len()], level[random(r) % level.len()]);
        let first = mtr.page_get(id(a.min(b)), RW_X_LATCH)?;
        let second = if a != b {
            Some(mtr.page_get(id(a.max(b)), RW_X_LATCH)?)
        } else {
            None
        };
        for _ in 0..1 + random(r) % 4 {
            match second {
                Some(s) if random(r) % 2 == 0 => change(&mut mtr, s, Some(first), &t.index, r)?,
                _ => change(&mut mtr, first, second, &t.index, r)?,
            }
        }
        if mtr.log.is_empty() {
            // Records that did not fit, or an empty page copied: a page asked for in X must have redo all the same.
            let (p, log) = mtr.page_mut(first);
            mlog_write_2(p, PAGE_HEADER + PAGE_LEVEL, page_get_level(p), log);
        }
        mtr.commit();
    }
    Ok(())
}
