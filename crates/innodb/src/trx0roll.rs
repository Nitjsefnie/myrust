// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0roll.cc.
//! Rolling back: a whole transaction, a statement, what came after a savepoint, or what a crash interrupted.

use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0sdi::DICT_SDI_TABLE_ID_BASE;
use crate::row0ins::check_trees_writable;
use crate::row0undo::*;
use crate::trx0rec::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::trx0undo::*;
use crate::univ::*;
use std::collections::BTreeSet;

impl trx_t {
    /// A table that the transaction has changed and whose changes cannot be undone here. To be asked before a rollback, which has no
    /// way back.
    pub fn table_not_undoable(&self) -> DbResult<Option<table_id_t>> {
        let p = &self.rsegs[M_REDO];
        let mut seen = BTreeSet::new();
        for (undo, is_insert) in [(&p.insert_undo, true), (&p.update_undo, false)] {
            let Some(undo) = undo else { continue };
            let mut at = undo.top;
            while let Some((page_no, offset, _)) = at {
                let roll_ptr = trx_undo_build_roll_ptr(RollPtr {
                    is_insert,
                    undo_space_num: undo_id2num(undo.space),
                    page_no,
                    offset,
                });
                let id = trx_undo_rec_get_pars(&trx_undo_get_undo_rec_low(roll_ptr, false)?)?.table_id;
                if seen.insert(id) {
                    match dict_sys().open_on_id(id) {
                        Ok(table) if table.as_ref().is_none_or(|t| check_trees_writable(t).is_ok()) => {}
                        _ => return Ok(Some(id)),
                    }
                }
                at = trx_undo_get_prev_rec(undo, page_no, offset)?;
            }
        }
        Ok(None)
    }

    /// The table of the last undo record
    fn top_table_id(&self) -> DbResult<Option<table_id_t>> {
        let p = &self.rsegs[M_REDO];
        let logs = [(&p.insert_undo, true), (&p.update_undo, false)];
        let tops = logs.into_iter().filter_map(|(u, is_insert)| {
            let u = u.as_ref()?;
            u.top.map(|t| (t, is_insert, u.space))
        });
        let Some(((page_no, offset, _), is_insert, space)) = tops.max_by_key(|(t, ..)| t.2) else {
            return Ok(None);
        };
        let roll_ptr = trx_undo_build_roll_ptr(RollPtr {
            is_insert,
            undo_space_num: undo_id2num(space),
            page_no,
            offset,
        });
        let rec = trx_undo_get_undo_rec_low(roll_ptr, false)?;
        Ok(Some(trx_undo_rec_get_pars(&rec)?.table_id))
    }

    /// `trx_roll_pop_top_rec_of_trx`: the last undo record of the transaction, unless its number is below `limit`, and the
    /// roll pointer to it. The logs end before it from then on; on the disk that is noted a page at a time.
    fn pop_top_rec(&mut self, which: usize, limit: undo_no_t) -> DbResult<Option<(Vec<u8>, roll_ptr_t)>> {
        let Some(rseg) = self.rsegs[which].rseg.clone() else {
            return Ok(None);
        };
        let p = &mut self.rsegs[which];
        let top_no = |u: &Option<trx_undo_t>| u.as_ref().and_then(|u| u.top).map(|t| t.2);
        let (ins, upd) = (top_no(&p.insert_undo), top_no(&p.update_undo));
        let is_insert = ins > upd;
        if ins.max(upd).is_none_or(|n| n < limit) {
            // `trx_roll_try_truncate`
            for u in [&mut p.insert_undo, &mut p.update_undo].into_iter().flatten() {
                trx_undo_truncate_end(&rseg, u, self.undo_no)?;
            }
            return Ok(None);
        }
        let undo = if is_insert {
            &mut p.insert_undo
        } else {
            &mut p.update_undo
        };
        let undo = undo.as_mut().unwrap();
        let (page_no, offset, undo_no) = undo.top.unwrap();
        let roll_ptr = trx_undo_build_roll_ptr(RollPtr {
            is_insert,
            undo_space_num: undo_id2num(undo.space),
            page_no,
            offset,
        });
        let rec = trx_undo_get_undo_rec_low(roll_ptr, which == M_NOREDO)?;
        undo.top = trx_undo_get_prev_rec(undo, page_no, offset)?;
        if undo.top.is_none_or(|t| t.0 != page_no) {
            // The record is still needed should the server stop before it is undone.
            trx_undo_truncate_end(&rseg, undo, undo_no + 1)?;
        }
        self.undo_no = undo_no;
        self.shared.undo_no.store(undo_no, std::sync::atomic::Ordering::Relaxed);
        Ok(Some((rec, roll_ptr)))
    }

    fn undo_down_to(&mut self, limit: undo_no_t, partial: bool) -> DbResult<()> {
        let mut node = undo_node_t {
            trx_id: self.id,
            partial: partial && self.isolation_level >= REPEATABLE_READ,
            ..Default::default()
        };
        for which in [M_REDO, M_NOREDO] {
            while let Some((rec, roll_ptr)) = self.pop_top_rec(which, limit)? {
                row_undo(&mut node, &rec, roll_ptr)?;
            }
        }
        self.undo_no = self.undo_no.min(limit);
        self.shared
            .undo_no
            .store(self.undo_no, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// `trx_rollback_for_mysql`: the whole transaction, a prepared one too
    pub fn rollback(&mut self) -> DbResult<()> {
        if !self.is_started() {
            return Ok(());
        }
        self.fts_trx = None;
        self.unprepare()?;
        self.undo_down_to(0, false)?;
        self.commit_low()
    }

    /// `trx_rollback_to_savepoint`: what came after the undo record number `least_undo_no`
    pub fn rollback_to(&mut self, least_undo_no: undo_no_t) -> DbResult<()> {
        if self.is_rseg_updated() {
            self.undo_down_to(least_undo_no, true)?;
        }
        Ok(())
    }

    /// `trx_rollback_last_sql_stat_for_mysql`
    pub fn rollback_last_sql_stat(&mut self) -> DbResult<()> {
        if self.is_started() {
            self.rollback_to(self.last_sql_stat_start)?;
            if let Some(f) = &mut self.fts_trx {
                f.rollback_last_stmt();
            }
            self.mark_sql_stat_end();
        }
        Ok(())
    }

    fn savepoint_find(&self, name: &str) -> DbResult<usize> {
        let i = self.trx_savepoints.iter().position(|s| s.name == name);
        i.ok_or(dberr_t::DB_NO_SAVEPOINT)
    }

    /// `trx_savepoint_for_mysql`
    pub fn savepoint(&mut self, name: &str, mysql_binlog_cache_pos: i64) -> DbResult<()> {
        self.start_if_not_started(false)?;
        if let Ok(i) = self.savepoint_find(name) {
            self.trx_savepoints.remove(i);
        }
        self.trx_savepoints.push(trx_named_savept_t {
            name: name.into(),
            least_undo_no: self.undo_no,
            mysql_binlog_cache_pos,
        });
        if let Some(f) = &mut self.fts_trx {
            f.take(name);
        }
        Ok(())
    }

    /// `trx_rollback_to_savepoint_for_mysql`: later savepoints go. Returns the place in the binary log's cache.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> DbResult<i64> {
        let i = self.savepoint_find(name)?;
        self.trx_savepoints.truncate(i + 1);
        let s = &self.trx_savepoints[i];
        let (limit, pos) = (s.least_undo_no, s.mysql_binlog_cache_pos);
        self.rollback_to(limit)?;
        if let Some(f) = &mut self.fts_trx {
            f.rollback(name);
        }
        self.mark_sql_stat_end();
        Ok(pos)
    }

    /// `trx_release_savepoint_for_mysql`
    pub fn release_savepoint(&mut self, name: &str) -> DbResult<()> {
        let i = self.savepoint_find(name)?;
        self.trx_savepoints.remove(i);
        if let Some(f) = &mut self.fts_trx {
            f.release(name);
        }
        Ok(())
    }
}

/// A transaction that cannot be rolled back, and the table that is the reason
pub struct stuck_trx_t {
    pub trx: trx_t,
    pub table_id: table_id_t,
}

/// Rolls back what a crash interrupted in the dictionary's own tables and in the documents beside the tables: before anybody reads the
/// dictionary to write it again. The others stay in `found`, since their tables are known only then. `is_logged` tells of a prepared one whether the
/// binary log has it, and nothing of one that a coordinator decides about. Without `rolls_back` only prepared ones end.
pub fn trx_rollback_dictionary(
    found: &mut Vec<trx_t>,
    is_logged: &dyn Fn(&Xid) -> Option<bool>,
    rolls_back: bool,
) -> DbResult<()> {
    let mut i = 0;
    while i < found.len() {
        let table = found[i].top_table_id()?;
        let is_dictionary = table.is_some_and(|id| id >= DICT_SDI_TABLE_ID_BASE || dict_sys().get(id).is_some());
        let commits = match found[i].state() == TRX_STATE_PREPARED {
            true => found[i].xid().and_then(is_logged),
            false => rolls_back.then_some(false),
        };
        match commits.filter(|_| is_dictionary) {
            Some(true) => found.remove(i).commit()?,
            Some(false) => found.remove(i).rollback()?,
            None => i += 1,
        }
    }
    Ok(())
}

/// `trx_rollback_or_clean_recovered`: rolls back what a crash interrupted. Tables come from `dict_sys`, whose loader has to
/// be there. The prepared transactions stay, and are returned, and so are those that only MySQL can roll back.
pub fn trx_rollback_or_clean_recovered(found: Vec<trx_t>) -> DbResult<(Vec<trx_t>, Vec<stuck_trx_t>)> {
    let (mut prepared, mut stuck) = (Vec::new(), Vec::new());
    let mut found = found.into_iter();
    while let Some(mut trx) = found.next() {
        if trx.state() == TRX_STATE_PREPARED {
            prepared.push(trx);
            continue;
        }
        match trx.table_not_undoable().and_then(|table| match table {
            None => trx.rollback().map(|()| None),
            stuck => Ok(stuck),
        }) {
            Ok(None) => {}
            Ok(Some(table_id)) => stuck.push(stuck_trx_t { trx, table_id }),
            Err(e) => {
                eprintln!(
                    "InnoDB: rollback of transaction {} in table {:?}: {e}",
                    trx.id,
                    trx.top_table_id()
                );
                let others = prepared.into_iter().chain(stuck.into_iter().map(|s| s.trx));
                others.chain([trx]).chain(found).for_each(|mut trx| trx.forget());
                return Err(e);
            }
        }
    }
    Ok((prepared, stuck))
}
