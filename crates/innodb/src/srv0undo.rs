// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0purge.h and storage/innobase/trx/trx0purge.cc (namespace undo),
// storage/innobase/srv/srv0start.cc (srv_undo_tablespace_…).
//! Undo tablespaces. Each has a number, 1 to 127, that roll pointers name; its tablespace id changes when it is truncated, since a file
//! is then thrown away whole and made anew. A transaction holds its rollback segment (`Arc`), so a space that gives out no more of them
//! is free once nobody else has one and its histories are purged.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::*};

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0path::fil_path_is_same_as;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::flst_get_len;
use crate::ib_log;
use crate::log0log::*;
use crate::mtr0mtr::*;
use crate::os0file::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::univ::*;
use errors::*;

/// `innodb_undo_log_truncate`, `innodb_max_undo_log_size`, `innodb_rollback_segments`
pub static srv_undo_log_truncate: AtomicBool = AtomicBool::new(true);
pub static srv_max_undo_tablespace_size: AtomicU64 = AtomicU64::new(1 << 30);
pub static srv_rollback_segments: AtomicU32 = AtomicU32::new(FSP_MAX_ROLLBACK_SEGMENTS as u32);

/// Ids that an undo tablespace goes through: `dict_sys_t::s_undo_space_id_range`
const UNDO_SPACE_ID_RANGE: u32 = 400_000;

/// `undo::Tablespace` has its state in its rollback segments; here it stands beside them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum undo_state_t {
    UNDO_ACTIVE,
    /// Chosen for a truncation, and active again after it
    UNDO_INACTIVE_IMPLICIT,
    /// `ALTER UNDO TABLESPACE … SET INACTIVE`
    UNDO_INACTIVE_EXPLICIT,
    UNDO_EMPTY,
}
use undo_state_t::*;

pub struct undo_space_t {
    pub num: u8,
    pub id: space_id_t,
    pub name: String,
    pub path: String,
    state: AtomicU8,
    pub rsegs: Vec<Arc<trx_rseg_t>>,
}

impl undo_space_t {
    pub fn new(id: space_id_t, name: &str, path: &str, rsegs: Vec<Arc<trx_rseg_t>>, state: undo_state_t) -> Self {
        undo_space_t {
            num: undo_id2num(id),
            id,
            name: name.into(),
            path: path.into(),
            state: AtomicU8::new(state as u8),
            rsegs,
        }
    }

    pub fn state(&self) -> undo_state_t {
        match self.state.load(Acquire) {
            0 => UNDO_ACTIVE,
            1 => UNDO_INACTIVE_IMPLICIT,
            2 => UNDO_INACTIVE_EXPLICIT,
            _ => UNDO_EMPTY,
        }
    }

    pub fn set_state(&self, state: undo_state_t) {
        self.state.store(state as u8, Release);
    }

    pub fn is_active(&self) -> bool {
        self.state() == UNDO_ACTIVE
    }

    /// `dd_space_state_values`
    pub fn state_name(&self) -> &'static str {
        match self.state() {
            UNDO_ACTIVE | UNDO_INACTIVE_IMPLICIT => "active",
            UNDO_INACTIVE_EXPLICIT => "inactive",
            UNDO_EMPTY => "empty",
        }
    }
}

/// `undo::num2id`: the `ndx`th id of an undo tablespace
fn undo_num2id(num: u8, ndx: u32) -> space_id_t {
    DICT_LOG_SPACE_ID - u32::from(num) - FSP_MAX_UNDO_TABLESPACES as u32 * (ndx % UNDO_SPACE_ID_RANGE)
}

fn undo_id2ndx(id: space_id_t) -> u32 {
    (DICT_LOG_SPACE_ID - 1 - id) / FSP_MAX_UNDO_TABLESPACES as u32
}

/// `undo::space_id_bank`: the next id of each number
static space_id_bank: [AtomicU32; FSP_MAX_UNDO_TABLESPACES + 1] =
    [const { AtomicU32::new(0) }; FSP_MAX_UNDO_TABLESPACES + 1];

fn undo_next_space_id(num: u8) -> space_id_t {
    undo_num2id(num, space_id_bank[usize::from(num)].fetch_add(1, Relaxed))
}

fn undo_use_space_id(id: space_id_t) {
    space_id_bank[usize::from(undo_id2num(id))].store(undo_id2ndx(id) + 1, Relaxed);
}

/// The path of an undo tablespace that the server makes itself
pub fn undo_default_path(num: u8) -> String {
    let dir = fil_system().undo_dir();
    format!("{}/undo_{num:03}", dir.trim_end_matches('/'))
}

pub fn undo_default_name(num: u8) -> String {
    format!("innodb_undo_{num:03}")
}

/// `undo::start_logging`: the file that tells that the truncation of this space has to be finished
fn truncation_log(num: u8) -> std::path::PathBuf {
    fil_system().path(&format!("undo_{num}_trunc.log"))
}

/// `srv_undo_tablespace_create`, `trx_rseg_create` … : an undo tablespace with its file and its rollback segments
pub fn srv_undo_tablespace_create(id: space_id_t, name: &str, path: &str) -> DbResult<()> {
    let flags = fsp_flags_init(
        page_size_t::uncompressed(srv_page_size()),
        false,
        false,
        false,
        false,
        false,
    );
    let size = undo_initial_size_in_pages();
    if srv_is_being_started.load(Relaxed) {
        ib_log!(Information, ER_IB_MSG_1071, path);
        let mib = (u64::from(size) * srv_page_size() as u64) >> 20;
        ib_log!(Information, ER_IB_MSG_1072, path, mib);
    }
    fil_create_tablespace(id, name, path, flags, size, FIL_TYPE_TABLESPACE)?;
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, id, size)?;
    drop(mtr);
    create_rsegs(id, srv_rollback_segments.load(Relaxed) as usize)?;
    Ok(())
}

/// The rollback segments of a new undo tablespace or of the temporary one
pub fn create_rsegs(space: space_id_t, n: usize) -> DbResult<Vec<page_no_t>> {
    let temporary = fsp_is_system_temporary(space);
    let mut mtr = mtr_t::start_for(temporary);
    if !temporary {
        trx_rseg_array_create(&mut mtr, space)?;
        mtr.restart();
    }
    let mut pages = Vec::new();
    for slot in 0..n {
        pages.push(trx_rseg_header_create(&mut mtr, space, slot)?);
        mtr.restart();
    }
    Ok(pages)
}

/// The rollback segments of a space that has just been made
fn load_rsegs(id: space_id_t) -> DbResult<Vec<Arc<trx_rseg_t>>> {
    let pages = trx_rsegs_of(id)?.into_iter();
    pages.map(|page| trx_rseg_mem_create(page).map(|r| r.0)).collect()
}

/// `srv_undo_tablespaces_open`: those that the scan has found, the lowest number first. One whose truncation was interrupted is
/// made anew.
pub fn srv_undo_tablespaces_open() -> DbResult<Vec<(space_id_t, String)>> {
    let mut ids: Vec<_> = fil_system().scanned_ids();
    ids.extend(fil_space_ids());
    ids.retain(|&id| id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id));
    ids.sort_unstable_by_key(|&id| undo_id2num(id));
    ids.dedup();
    let mut found: Vec<(space_id_t, String)> = Vec::new();
    for id in ids {
        undo_use_space_id(id);
        let path = fil_system().get_scanned_filename_by_space_id(id);
        let path = path.or_else(|| fil_space_get(id).map(|s| s.path()));
        found.extend(path.map(|p| (id, p)));
    }
    for num in 1..=FSP_MAX_UNDO_TABLESPACES as u8 {
        let log = truncation_log(num);
        if !log.exists() {
            continue;
        }
        // `srv_undo_tablespace_fixup_num`
        let at = found.iter().position(|(id, _)| undo_id2num(*id) == num);
        let path = match at {
            Some(at) => {
                let (id, path) = found.remove(at);
                if fil_space_get(id).is_some() {
                    fil_delete_tablespace(id)?;
                } else {
                    let _ = std::fs::remove_file(fil_system().path(&path));
                    fil_system().erase_path(id);
                }
                path
            }
            None => undo_default_path(num),
        };
        let id = undo_next_space_id(num);
        srv_undo_tablespace_create(id, &undo_default_name(num), &path)?;
        log_sys().flush_to_disk();
        let _ = std::fs::remove_file(log);
        found.push((id, path));
    }
    found.sort_unstable_by_key(|(id, _)| undo_id2num(*id));
    for (id, path) in &found {
        let num = undo_id2num(*id);
        let default = undo_default_path(num);
        if !fil_path_is_same_as(&default, path) {
            if usize::from(num) <= FSP_IMPLICIT_UNDO_TABLESPACES {
                ib_log!(Information, ER_IB_MSG_1080, &default, path, u64::from(*id));
                return Err(dberr_t::DB_WRONG_FILE_NAME);
            }
            if !path.ends_with(".ibu") {
                ib_log!(Information, ER_IB_MSG_NOT_END_WITH_IBU, path);
                return Err(dberr_t::DB_WRONG_FILE_NAME);
            }
        }
        ib_log!(Information, ER_IB_MSG_USING_UNDO_SPACE, path);
        fil_ibd_open(*id, &undo_default_name(num), path)?;
    }
    if !found.is_empty() {
        ib_log!(Information, ER_IB_MSG_OPENED_N_UNDO_TS, found.len() as u64);
    }
    // `srv_undo_tablespaces_create`
    let is_there = |num: &u8| found.iter().any(|(id, _)| undo_id2num(*id) == *num);
    let missing: Vec<u8> = (1..=FSP_IMPLICIT_UNDO_TABLESPACES as u8)
        .filter(|n| !is_there(n))
        .collect();
    for &num in &missing {
        let (id, path) = (undo_next_space_id(num), undo_default_path(num));
        srv_undo_tablespace_create(id, &undo_default_name(num), &path)?;
        found.push((id, path));
    }
    if !missing.is_empty() {
        ib_log!(Information, ER_IB_MSG_1090, missing.len() as u64);
        found.sort_unstable_by_key(|(id, _)| undo_id2num(*id));
    }
    Ok(found)
}

/// `innodb_create_undo_tablespace`: the id of the new space, which transactions use at once. `None`: there are 127 already.
pub fn undo_create(name: &str, path: &str) -> DbResult<Option<space_id_t>> {
    let sys = trx_sys();
    let _ddl = sys.undo_ddl_mutex.lock();
    let used: Vec<u8> = sys.undo_spaces.read().iter().map(|s| s.num).collect();
    let Some(num) = (1..=FSP_MAX_UNDO_TABLESPACES as u8).find(|n| !used.contains(n)) else {
        return Ok(None);
    };
    let id = undo_next_space_id(num);
    srv_undo_tablespace_create(id, name, path)?;
    let space = undo_space_t::new(id, name, path, load_rsegs(id)?, UNDO_ACTIVE);
    let mut spaces = sys.undo_spaces.write();
    spaces.push(Arc::new(space));
    spaces.sort_unstable_by_key(|s| s.num);
    Ok(Some(id))
}

/// The undo tablespace with this number
pub fn undo_space_of(id: space_id_t) -> Option<Arc<undo_space_t>> {
    let num = undo_id2num(id);
    let spaces = trx_sys().undo_spaces.read();
    spaces.iter().find(|s| s.num == num).cloned()
}

/// What the dictionary knows of a space after the start: its name, and that it gives no rollback segments
pub fn undo_set_from_dictionary(id: space_id_t, name: &str, state: undo_state_t) {
    let mut spaces = trx_sys().undo_spaces.write();
    let Some(space) = spaces.iter_mut().find(|s| s.num == undo_id2num(id)) else {
        return;
    };
    *space = Arc::new(undo_space_t::new(
        space.id,
        name,
        &space.path,
        space.rsegs.clone(),
        state,
    ));
    if let Some(s) = fil_space_get(space.id) {
        s.set_name(name);
    }
}

/// `undo::spaces->drop`: the space is forgotten if it is empty; its file is the DDL log's.
pub fn undo_drop(space: &Arc<undo_space_t>) -> bool {
    let sys = trx_sys();
    let _ddl = sys.undo_ddl_mutex.lock();
    let is_empty = space.state() == UNDO_EMPTY;
    if is_empty {
        sys.undo_spaces.write().retain(|s| s.num != space.num);
    }
    is_empty
}

/// `trx_rseg_adjust_rollback_segments`: `innodb_rollback_segments` is greater than before.
pub fn undo_add_rsegs(n: u32) -> DbResult<()> {
    srv_rollback_segments.store(n, Relaxed);
    let sys = trx_sys();
    let _ddl = sys.undo_ddl_mutex.lock();
    let old = sys.undo_spaces.read().clone();
    for space in old.iter().filter(|s| s.rsegs.len() < n as usize) {
        let mut rsegs = space.rsegs.clone();
        for slot in rsegs.len()..n as usize {
            let mut mtr = mtr_t::start();
            let page = trx_rseg_header_create(&mut mtr, space.id, slot)?;
            drop(mtr);
            rsegs.push(trx_rseg_mem_create(page_id_t::new(space.id, page))?.0);
        }
        let new = undo_space_t::new(space.id, &space.name, &space.path, rsegs, space.state());
        let mut spaces = sys.undo_spaces.write();
        if let Some(s) = spaces.iter_mut().find(|s| s.num == space.num) {
            *s = Arc::new(new);
        }
    }
    Ok(())
}

/// Whether purge has cut off all of a rollback segment's history
fn history_is_empty(rseg: &trx_rseg_t) -> DbResult<bool> {
    if rseg.inner.enter().last.is_some() {
        return Ok(false);
    }
    let mut mtr = mtr_t::start();
    let header = trx_rsegf_get(&mut mtr, rseg)?;
    Ok(flst_get_len(mtr.page(header.b), header.at(TRX_RSEG_HISTORY).o) == 0)
}

/// `trx_purge_mark_undo_for_truncate`: a space that is inactive, or one that has grown too large, which becomes inactive
fn choose_for_truncation() -> Option<Arc<undo_space_t>> {
    let spaces = trx_sys().undo_spaces.read();
    let waits = |s: &&Arc<undo_space_t>| matches!(s.state(), UNDO_INACTIVE_EXPLICIT | UNDO_INACTIVE_IMPLICIT);
    if let Some(space) = spaces.iter().find(waits) {
        return Some(space.clone());
    }
    let n_active = spaces.iter().filter(|s| s.is_active()).count();
    if !srv_undo_log_truncate.load(Relaxed) || n_active < 2 {
        return None;
    }
    let max = srv_max_undo_tablespace_size.load(Relaxed) / srv_page_size() as u64;
    let is_large = |s: &&Arc<undo_space_t>| fil_space_get(s.id).is_some_and(|f| u64::from(f.size()) > max);
    let space = spaces.iter().filter(|s| s.is_active()).find(is_large)?;
    space.set_state(UNDO_INACTIVE_IMPLICIT);
    Some(space.clone())
}

/// `trx_purge_truncate_undo_spaces`, by the thread that purges, which holds no rollback segment now. Whether a space was truncated.
pub fn trx_purge_truncate_undo_spaces() -> DbResult<bool> {
    let Some(space) = choose_for_truncation() else {
        return Ok(false);
    };
    let sys = trx_sys();
    let _ddl = sys.undo_ddl_mutex.lock();
    drop(space);
    // Who takes a segment looks at the state under this lock.
    let waiting = {
        let spaces = sys.undo_spaces.write();
        let waits = |s: &&Arc<undo_space_t>| matches!(s.state(), UNDO_INACTIVE_EXPLICIT | UNDO_INACTIVE_IMPLICIT);
        let Some(space) = spaces.iter().find(waits) else {
            return Ok(false);
        };
        if space.rsegs.iter().any(|r| Arc::strong_count(r) > 1) {
            return Ok(false);
        }
        space.clone()
    };
    for rseg in &waiting.rsegs {
        if !history_is_empty(rseg)? {
            return Ok(false);
        }
    }
    let num = waiting.num;
    let log = os_file_create(&truncation_log(num), true, OS_LOG_FILE, false).map_err(|e| os_file_error(&e))?;
    os_file_flush(&log);
    os_dir_flush(&truncation_log(num));
    fil_delete_tablespace(waiting.id)?;
    let id = undo_next_space_id(num);
    srv_undo_tablespace_create(id, &waiting.name, &waiting.path)?;
    let rsegs = load_rsegs(id)?;
    log_sys().flush_to_disk();
    std::fs::remove_file(truncation_log(num)).map_err(|e| os_file_error(&e))?;
    // ALTER may have made it active meanwhile.
    let state = match waiting.state() {
        UNDO_INACTIVE_EXPLICIT => UNDO_EMPTY,
        _ => UNDO_ACTIVE,
    };
    let new = undo_space_t::new(id, &waiting.name, &waiting.path, rsegs, state);
    let mut spaces = sys.undo_spaces.write();
    if let Some(s) = spaces.iter_mut().find(|s| s.num == num) {
        *s = Arc::new(new);
    }
    Ok(true)
}
