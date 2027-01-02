// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0purge.h, storage/innobase/trx/trx0purge.cc (namespace undo, the truncation of
// undo tablespaces), storage/innobase/srv/srv0start.cc (srv_undo_tablespace…), storage/innobase/trx/trx0undo.cc
// (trx_undo_truncate_tablespace), storage/innobase/trx/trx0rseg.cc.
//! The undo tablespaces: which there are, which of them transactions may use, and how one that is too large or not wanted is made
//! anew. A file made anew gets another number of a tablespace; in roll pointers stands only [`undo_id2num`], which stays.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, LogLevel, WARNING_LEVEL, log_message};
use errors::*;
use parking_lot::{Mutex, RwLock};

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::log0log::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::os0file::*;
use crate::srv0srv::*;
use crate::trx0purge::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::univ::*;
use crate::ut0mem::*;

/// `innodb_undo_log_truncate`
pub static srv_undo_log_truncate: AtomicBool = AtomicBool::new(true);
/// `innodb_max_undo_log_size`
pub static srv_max_undo_tablespace_size: AtomicU64 = AtomicU64::new(1 << 30);
/// `innodb_rollback_segments`: of each tablespace, those that transactions are given
pub static srv_rollback_segments: AtomicUsize = AtomicUsize::new(FSP_MAX_ROLLBACK_SEGMENTS);

/// `undo::s_magic`: the file was made anew completely.
const MAGIC: u32 = 76845412;
const PURGE_CHECK_UNDO_TRUNCATE_DELAY: Duration = Duration::from_millis(1000);

/// `Rsegs::undo_space_states`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum undo_space_state {
    INIT,
    ACTIVE,
    /// It is too large and is to be made anew.
    INACTIVE_IMPLICIT,
    /// `ALTER UNDO TABLESPACE ... SET INACTIVE`
    INACTIVE_EXPLICIT,
    EMPTY,
}
use undo_space_state::*;

impl undo_space_state {
    /// `dd_space_state_values`
    pub fn dd_state(self) -> &'static str {
        match self {
            INIT | ACTIVE | INACTIVE_IMPLICIT => "active",
            INACTIVE_EXPLICIT => "inactive",
            EMPTY => "empty",
        }
    }
}

/// `undo::Tablespace`
pub struct Tablespace {
    pub id: space_id_t,
    pub name: String,
    pub file_name: String,
    pub state: undo_space_state,
    rsegs: Vec<Arc<trx_rseg_t>>,
    /// `fil_space_t::m_undo_initial`
    undo_initial: page_no_t,
}

impl Tablespace {
    pub fn num(&self) -> u8 {
        undo_id2num(self.id)
    }

    fn is_implicit(&self) -> bool {
        self.num() as usize <= FSP_IMPLICIT_UNDO_TABLESPACES
    }

    /// `needs_truncation`
    fn needs_truncation(&self) -> bool {
        match self.state {
            INACTIVE_IMPLICIT | INACTIVE_EXPLICIT => true,
            INIT | EMPTY => false,
            ACTIVE => {
                let max = srv_max_undo_tablespace_size.load(Relaxed) / srv_page_size() as u64;
                let max = max.max(self.undo_initial.into());
                srv_undo_log_truncate.load(Relaxed) && fil_space_get(self.id).is_some_and(|s| u64::from(s.size()) > max)
            }
        }
    }
}

/// `undo::Truncate`
pub struct Truncate {
    /// The number of the undo tablespace that is to be made anew next
    marked: Option<u8>,
    marked_is_empty: bool,
    scan_pos: usize,
    timer: Instant,
}

/// `undo::space_id_account`, which a reader of an old version asks without a lock
struct space_id_account {
    space_id: AtomicU32,
    in_use: AtomicBool,
}

/// `undo::Tablespaces`
pub struct Tablespaces {
    /// `srv_undo_dir`
    dir: String,
    spaces: RwLock<Vec<Tablespace>>,
    space_id_bank: [space_id_account; FSP_MAX_UNDO_TABLESPACES],
    /// Held by who makes, alters, drops or truncates an undo tablespace, and while the histories are cut.
    ddl_mutex: Mutex<Truncate>,
    rseg_counter: AtomicUsize,
}

static undo_spaces_global: Global<Tablespaces> = Global::new();

/// `undo::spaces`
#[inline]
pub fn undo_spaces() -> &'static Tablespaces {
    undo_spaces_global.get()
}

pub fn undo_spaces_deinit() {
    undo_spaces_global.clear();
}

/// What the dictionary is told of an undo tablespace
pub type undo_change_t = (space_id_t, &'static str);

/// Who knows the dictionary: with the lock on the name of an undo tablespace for itself it makes the change, and writes down what comes
/// of it. False if the lock was not to be had at once or nothing was written.
pub type dd_change_undo_space_t = fn(&str, &mut dyn FnMut() -> Option<undo_change_t>) -> bool;
pub static dd_change_undo_space: OnceLock<dd_change_undo_space_t> = OnceLock::new();

fn change_in_dd(name: &str, mut change: impl FnMut() -> Option<undo_change_t>) -> bool {
    match dd_change_undo_space.get() {
        Some(f) => f(name, &mut change),
        // A test without a dictionary
        None => change().is_some(),
    }
}

fn say(level: LogLevel, code: u32, args: &[Arg]) {
    log_message(level, code, "InnoDB", args);
}

/// `undo::next_space_id`
fn next_space_id(space_id: space_id_t, num: u8) -> space_id_t {
    let first = DICT_LOG_SPACE_ID - num as u32;
    match space_id {
        SPACE_UNKNOWN => first,
        id if id < DICT_MIN_UNDO_SPACE_ID + FSP_MAX_UNDO_TABLESPACES as u32 => first,
        id => id - FSP_MAX_UNDO_TABLESPACES as u32,
    }
}

/// Creates a file of undo logs with its rollback segments; the last steps of it are in the log only.
fn create_file(id: space_id_t, name: &str, file_name: &str, n_pages: page_no_t) -> DbResult<Vec<Arc<trx_rseg_t>>> {
    let page_size = page_size_t::uncompressed(srv_page_size());
    let flags = fsp_flags_init(page_size, false, false, false, false, false);
    fil_create_tablespace(id, name, file_name, flags, n_pages, FIL_TYPE_TABLESPACE)?;
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, id, n_pages)?;
    mtr.restart();
    trx_rseg_array_create(&mut mtr, id)?;
    drop(mtr);
    let mut rsegs = Vec::new();
    add_rollback_segments(id, srv_rollback_segments.load(Relaxed), &mut rsegs)?;
    Ok(rsegs)
}

/// `trx_rseg_add_rollback_segments`
fn add_rollback_segments(id: space_id_t, target: usize, rsegs: &mut Vec<Arc<trx_rseg_t>>) -> DbResult<()> {
    while rsegs.len() < target {
        let mut mtr = mtr_t::start_for(fsp_is_system_temporary(id));
        let page_no = trx_rseg_header_create(&mut mtr, id, rsegs.len())?;
        drop(mtr);
        rsegs.push(trx_rseg_mem_create(page_id_t::new(id, page_no))?.0);
    }
    Ok(())
}

fn delete_if_exists(path: &Path) -> DbResult<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(os_file_error(&e)),
        _ => Ok(()),
    }
}

/// An undo tablespace as `INNODB_TABLESPACES` and the dictionary have it: number, name, file, state
pub type undo_space_info = (space_id_t, String, String, undo_space_state);

/// Why an undo tablespace is not dropped
pub enum not_droppable {
    Implicit,
    Active,
    NotYetEmpty,
}

impl Tablespaces {
    fn find(spaces: &mut [Tablespace], num: u8) -> Option<&mut Tablespace> {
        spaces.iter_mut().find(|space| space.num() == num)
    }

    fn account(&self, num: u8) -> &space_id_account {
        &self.space_id_bank[num as usize - 1]
    }

    /// `undo::num2id`
    pub fn num2id(&self, num: u8) -> Option<space_id_t> {
        let account = self.space_id_bank.get((num as usize).checked_sub(1)?)?;
        account.in_use.load(Acquire).then(|| account.space_id.load(Acquire))
    }

    fn use_space_id(&self, id: space_id_t) {
        let account = self.account(undo_id2num(id));
        account.space_id.store(id, Release);
        account.in_use.store(true, Release);
    }

    /// `undo::use_next_space_id`
    fn use_next_space_id(&self, num: u8) -> space_id_t {
        let id = next_space_id(self.account(num).space_id.load(Acquire), num);
        self.use_space_id(id);
        id
    }

    /// `undo::unuse_space_id`
    pub fn unuse_space_id(&self, id: space_id_t) {
        self.account(undo_id2num(id)).in_use.store(false, Release);
    }

    /// `undo::make_file_name`
    fn make_file_name(&self, num: u8) -> String {
        self.in_dir(&format!("undo_{num:03}"))
    }

    fn in_dir(&self, name: &str) -> String {
        format!("{}/{name}", self.dir.trim_end_matches('/'))
    }

    /// `undo::Tablespace::set_file_name`: a name without a directory lies in that of the undo logs.
    pub fn file_name(&self, name: &str) -> String {
        match name.contains('/') {
            true => name.to_owned(),
            false => self.in_dir(name),
        }
    }

    /// `make_log_file_name`: the file that says that an undo tablespace is being made
    fn log_file_name(&self, num: u8) -> PathBuf {
        fil_system().path(&self.in_dir(&format!("undo_{num}_trunc.log")))
    }

    /// `undo::start_logging`
    fn start_logging(&self, num: u8) -> DbResult<()> {
        let path = self.log_file_name(num);
        delete_if_exists(&path)?;
        let file = os_file_create(&path, true, OS_LOG_FILE, false).map_err(|e| os_file_error(&e))?;
        os_file_write(&file, &aligned_buf_t::new(srv_page_size()), 0)?;
        os_file_flush(&file);
        os_dir_flush(&path);
        Ok(())
    }

    /// `undo::done_logging`. What the file tells of has to be in the log on the disk.
    fn done_logging(&self, num: u8) {
        let path = self.log_file_name(num);
        if !path.exists() {
            return;
        }
        log_sys().write_up_to(log_sys().get_lsn(), true);
        if let Ok(file) = os_file_create(&path, false, OS_LOG_FILE, srv_read_only_mode()) {
            let mut page = aligned_buf_t::new(srv_page_size());
            mach_write_to_4(&mut page, 0, MAGIC);
            if os_file_write(&file, &page, 0).is_ok() {
                os_file_flush(&file);
            }
        }
        let _ = delete_if_exists(&path);
    }

    /// `undo::is_active_truncate_log_present`
    pub fn is_active_truncate_log_present(&self, num: u8) -> bool {
        let path = self.log_file_name(num);
        let Ok(page) = std::fs::read(&path) else { return false };
        if page.len() < srv_page_size() || mach_read_from_4(&page, 0) == MAGIC {
            if !srv_read_only_mode() {
                let _ = delete_if_exists(&path);
            }
            return false;
        }
        true
    }

    /// `srv_undo_tablespace_create` and what makes it ready. Who calls holds `ddl_mutex`.
    fn create_low(&self, id: space_id_t, name: &str, file_name: &str) -> DbResult<Tablespace> {
        let num = undo_id2num(id);
        if let Err(e) = self.start_logging(num) {
            let path = self.log_file_name(num).display().to_string();
            say(ERROR_LEVEL, ER_IB_MSG_1070, &[(&path).into(), name.into()]);
            return Err(e);
        }
        let n_pages = undo_initial_size_in_pages();
        let made = create_file(id, name, file_name, n_pages);
        if made.is_err() {
            let _ = fil_delete_tablespace(id);
        }
        self.done_logging(num);
        let space = Tablespace {
            id,
            name: name.to_owned(),
            file_name: file_name.to_owned(),
            state: INIT,
            rsegs: made?,
            undo_initial: fil_space_get(id).map_or(n_pages, |space| space.size()),
        };
        Ok(space)
    }

    /// `innodb_create_undo_tablespace`, the part that is not the dictionary's. `None`: there is no number left.
    pub fn create(&self, name: &str, file_name: &str) -> DbResult<Option<space_id_t>> {
        let _ddl = self.ddl_mutex.lock();
        let mut nums = FSP_IMPLICIT_UNDO_TABLESPACES as u8 + 1..=FSP_MAX_UNDO_TABLESPACES as u8;
        let Some(num) = nums.find(|&num| self.num2id(num).is_none()) else {
            return Ok(None);
        };
        let id = self.use_next_space_id(num);
        let mut space = self
            .create_low(id, name, &self.file_name(file_name))
            .inspect_err(|_| self.unuse_space_id(id))?;
        space.state = ACTIVE;
        self.spaces.write().push(space);
        Ok(Some(id))
    }

    /// `undo::Tablespace::alter_active`
    pub fn alter_active(&self, num: u8) {
        let ddl = self.ddl_mutex.lock();
        if let Some(space) = Self::find(&mut self.spaces.write(), num) {
            match space.state {
                EMPTY => space.state = ACTIVE,
                INACTIVE_EXPLICIT if ddl.marked == Some(num) => space.state = INACTIVE_IMPLICIT,
                INACTIVE_EXPLICIT => space.state = ACTIVE,
                _ => (),
            }
        }
    }

    /// `innodb_alter_undo_tablespace_inactive`. `Ok(false)`: it is empty already, and the dictionary says so. The error is its name,
    /// if fewer than two others would be left.
    pub fn alter_inactive(&self, num: u8, dd_says_empty: bool) -> Result<bool, String> {
        let ddl = self.ddl_mutex.lock();
        let mut spaces = self.spaces.write();
        let is_left = |space: &&Tablespace| {
            let comes_back = space.state == INACTIVE_IMPLICIT && ddl.marked == Some(space.num());
            space.num() != num && (space.state == ACTIVE || comes_back)
        };
        let n_left = spaces.iter().filter(is_left).count();
        let Some(space) = Self::find(&mut spaces, num) else {
            return Ok(false);
        };
        match space.state {
            EMPTY if dd_says_empty => return Ok(false),
            ACTIVE if n_left < FSP_IMPLICIT_UNDO_TABLESPACES => return Err(space.name.clone()),
            _ => (),
        }
        space.state = INACTIVE_EXPLICIT;
        drop(spaces);
        drop(ddl);
        purge_sys().wake_up();
        Ok(true)
    }

    /// `innodb_drop_undo_tablespace`: forgets it. Its file, which comes back, goes with the statement.
    pub fn drop_space(&self, num: u8) -> Result<Option<String>, (String, not_droppable)> {
        let _ddl = self.ddl_mutex.lock();
        let mut spaces = self.spaces.write();
        let Some(space) = Self::find(&mut spaces, num) else {
            return Ok(None);
        };
        let why = match space.state {
            _ if space.is_implicit() => not_droppable::Implicit,
            EMPTY => {
                let file_name = space.file_name.clone();
                spaces.retain(|space| space.num() != num);
                return Ok(Some(file_name));
            }
            ACTIVE | INACTIVE_IMPLICIT => not_droppable::Active,
            _ => not_droppable::NotYetEmpty,
        };
        Err((space.name.clone(), why))
    }

    /// `Log_DDL::replay_delete_space_log` of an undo tablespace: after a restart it was there again.
    pub fn delete_file(&self, id: space_id_t, delete: impl FnOnce() -> DbResult<()>) -> DbResult<()> {
        let _ddl = self.ddl_mutex.lock();
        self.spaces.write().retain(|space| space.id != id);
        delete()?;
        self.unuse_space_id(id);
        Ok(())
    }

    /// `get_next_redo_rseg`: one of the next tablespace each time, so that all are used alike
    pub fn get_next_redo_rseg(&self) -> DbResult<rseg_ref_t> {
        let spaces = self.spaces.read();
        let (n_spaces, n_rsegs) = (spaces.len().max(1), srv_rollback_segments.load(Relaxed).max(1));
        for _ in 0..n_spaces * n_rsegs {
            let window = self.rseg_counter.fetch_add(1, Relaxed) % (n_spaces * n_rsegs);
            let space = spaces.get(window % n_spaces).filter(|space| space.state == ACTIVE);
            if let Some(rseg) = space.and_then(|space| space.rsegs.get(window / n_spaces)) {
                return Ok(rseg_ref_t::new(rseg.clone()));
            }
        }
        Err(dberr_t::DB_READ_ONLY)
    }

    pub fn all(&self) -> Vec<undo_space_info> {
        let info = |s: &Tablespace| (s.id, s.name.clone(), s.file_name.clone(), s.state);
        self.spaces.read().iter().map(info).collect()
    }

    /// The same, but not while one of them is made, dropped or made anew
    pub fn with_rsegs(&self, f: impl FnOnce(Vec<Arc<trx_rseg_t>>) -> DbResult<()>) -> DbResult<()> {
        let _ddl = self.ddl_mutex.lock();
        let rsegs = self
            .spaces
            .read()
            .iter()
            .flat_map(|space| space.rsegs.clone())
            .collect();
        f(rsegs)
    }

    /// `trx_rseg_adjust_rollback_segments`, `innodb_rollback_segments_update`
    pub fn adjust_rollback_segments(&self, target: usize) -> DbResult<()> {
        let _ddl = self.ddl_mutex.lock();
        add_rollback_segments(SRV_TMP_SPACE_ID, target, &mut trx_sys().tmp_rsegs.write())?;
        if srv_read_only_mode() || srv_force_recovery() > 0 {
            self.use_existing_rollback_segments(target);
            return Ok(());
        }
        for num in 1..=FSP_MAX_UNDO_TABLESPACES as u8 {
            // Who waits for a page may need the lock on the list.
            let found = Self::find(&mut self.spaces.write(), num).map(|space| (space.id, space.rsegs.clone()));
            let Some((id, mut rsegs)) = found else { continue };
            add_rollback_segments(id, target, &mut rsegs)?;
            if let Some(space) = Self::find(&mut self.spaces.write(), num) {
                space.rsegs = rsegs;
                space.undo_initial = fil_space_get(id).map_or(0, |space| space.size());
            }
        }
        srv_rollback_segments.store(target, Relaxed);
        Ok(())
    }

    /// The same where no rollback segment may be made: the least that an undo tablespace has is the limit.
    fn use_existing_rollback_segments(&self, target: usize) {
        let mut least = target;
        let spaces = self.spaces.read();
        let may_be_read = srv_force_recovery() < SRV_FORCE_NO_UNDO_LOG_SCAN;
        for space in spaces.iter().filter(|space| may_be_read && space.rsegs.len() < target) {
            let n = space.rsegs.len();
            least = least.min(n);
            let why = match (srv_read_only_mode(), srv_force_recovery() > 0) {
                (true, true) => " read-only mode is set and innodb_force_recovery is set",
                (true, false) => " read-only mode is set",
                _ => " innodb_force_recovery is set",
            };
            let text = format!(
                "Could not create all {target} rollback segments in undo tablespace number {} because {why}. Only {n} are active.",
                space.num()
            );
            ib_log(INFORMATION_LEVEL, ER_IB_MSG_1191, &text);
        }
        srv_rollback_segments.store(least, Relaxed);
    }

    /// `trx_purge_mark_undo_for_truncate`, `trx_purge_check_if_marked_undo_is_empty`: the name of the undo tablespace that can be made
    /// anew now. `n` were made anew just before.
    fn next_to_truncate(&self, n: usize, in_shutdown: bool) -> Option<(u8, String)> {
        let mut ddl = self.ddl_mutex.lock();
        let mut spaces = self.spaces.write();
        if ddl.marked.is_none() {
            let explicit = spaces.iter().position(|space| space.state == INACTIVE_EXPLICIT);
            let found = explicit.or_else(|| {
                let n_active = spaces.iter().filter(|space| space.state == ACTIVE).count();
                if !srv_undo_log_truncate.load(Relaxed) {
                    return None;
                }
                if !in_shutdown {
                    if n_active == 1 || n > 0 || ddl.timer.elapsed() < PURGE_CHECK_UNDO_TRUNCATE_DELAY {
                        return None;
                    }
                    ddl.timer = Instant::now();
                }
                let n_spaces = spaces.len();
                let mut places = (0..n_spaces).map(|i| (ddl.scan_pos + i) % n_spaces);
                let place = places.find(|&place| spaces[place].needs_truncation())?;
                ddl.scan_pos = (place + 1) % n_spaces;
                Some(place)
            });
            let space = &mut spaces[found?];
            if space.state == ACTIVE {
                space.state = INACTIVE_IMPLICIT;
            }
            ddl.marked = Some(space.num());
            ddl.marked_is_empty = false;
        }
        let num = ddl.marked?;
        let space = Self::find(&mut spaces, num)?;
        let is_free =
            |rseg: &Arc<trx_rseg_t>| rseg.trx_ref_count.load(Acquire) == 0 && rseg.inner.enter().last.is_none();
        ddl.marked_is_empty = ddl.marked_is_empty || space.rsegs.iter().all(is_free);
        ddl.marked_is_empty.then(|| (num, space.name.clone()))
    }

    /// `trx_undo_truncate_tablespace`: a new file in the place of the old one, and what it is in the dictionary from now on. No
    /// transaction gets it yet.
    fn truncate_marked(&self, ddl: &Truncate, num: u8) -> DbResult<Option<undo_change_t>> {
        // Another thread may have been faster.
        if ddl.marked != Some(num) || !ddl.marked_is_empty {
            return Ok(None);
        }
        let old = Self::find(&mut self.spaces.write(), num).map(|s| (s.id, s.name.clone(), s.file_name.clone()));
        let Some((old_id, name, file_name)) = old else {
            return Ok(None);
        };
        self.start_logging(num).inspect_err(|_| {
            let code = ER_IB_MSG_UNDO_TRUNCATE_DELAY_BY_LOG_CREATE;
            say(ERROR_LEVEL, code, &[(&name).into()]);
        })?;
        let mut n_pages = undo_initial_size_in_pages();
        if let Some(space) = fil_space_get(old_id) {
            let grew = space
                .last_extended
                .lock()
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
            if space.undo_extend.load(Relaxed) > n_pages && grew {
                n_pages = space.size() / 4;
            }
            fil_delete_tablespace(old_id)?;
        } else {
            // The attempt before this one did not come to its end.
            delete_if_exists(&fil_system().path(&file_name))?;
        }
        let id = self.use_next_space_id(num);
        let rsegs = create_file(id, &name, &file_name, n_pages).inspect_err(|_| {
            let _ = fil_delete_tablespace(id);
        })?;
        let mut spaces = self.spaces.write();
        let space = Self::find(&mut spaces, num).ok_or(dberr_t::DB_ERROR)?;
        space.id = id;
        space.rsegs = rsegs;
        space.undo_initial = fil_space_get(id).map_or(n_pages, |space| space.size());
        Ok(Some((id, Self::state_when_made(space.state).dd_state())))
    }

    fn state_when_made(was: undo_space_state) -> undo_space_state {
        if was == INACTIVE_EXPLICIT { EMPTY } else { ACTIVE }
    }

    /// The end of `trx_purge_truncate_marked_undo`. Transactions get the undo tablespace after its log file is gone, while MySQL lets them
    /// before: a start that finds the file deletes the undo logs, and what had not been committed would stay.
    fn finish_truncate(&self, ddl: &mut Truncate, num: u8) {
        self.done_logging(num);
        if let Some(space) = Self::find(&mut self.spaces.write(), num) {
            space.state = Self::state_when_made(space.state);
        }
        (ddl.marked, ddl.marked_is_empty, ddl.timer) = (None, false, Instant::now());
    }

    /// `trx_purge_truncate_undo_spaces`. Returns whether one waits for its transactions to end.
    pub fn truncate_undo_spaces(&self, in_shutdown: bool) -> bool {
        // In the head of the loop the lock would be held until its end.
        let n_spaces = self.spaces.read().len();
        for n in 0..n_spaces {
            let Some((num, name)) = self.next_to_truncate(n, in_shutdown) else {
                break;
            };
            say(INFORMATION_LEVEL, ER_IB_MSG_UNDO_TRUNCATE_START, &[(&name).into()]);
            let mut ddl = self.ddl_mutex.lock();
            let mut made = None;
            let is_told = change_in_dd(&name, || {
                made = Some(self.truncate_marked(&ddl, num));
                made.as_ref()?.as_ref().ok().copied().flatten()
            });
            match made {
                None => {
                    say(
                        INFORMATION_LEVEL,
                        ER_IB_MSG_UNDO_TRUNCATE_DELAY_BY_MDL,
                        &[(&name).into()],
                    );
                    break;
                }
                Some(Ok(None)) => break,
                Some(Ok(Some(_))) if is_told => {
                    self.finish_truncate(&mut ddl, num);
                    say(INFORMATION_LEVEL, ER_IB_MSG_UNDO_TRUNCATE_COMPLETE, &[(&name).into()]);
                }
                // It stays marked and is made anew once more.
                Some(_) => {
                    say(
                        WARNING_LEVEL,
                        ER_IB_MSG_UNDO_TRUNCATE_DELAY_BY_FAILURE,
                        &[(&name).into()],
                    );
                    break;
                }
            }
        }
        self.ddl_mutex.lock().marked.is_some()
    }

    /// `srv_undo_tablespace_open`
    fn open(&self, id: space_id_t, name: &str, file_name: &str) -> DbResult<()> {
        fil_ibd_open(id, name, file_name)?;
        fil_rename_tablespace_by_id(id, name);
        self.use_space_id(id);
        self.spaces.write().push(Tablespace {
            id,
            name: name.to_owned(),
            file_name: file_name.to_owned(),
            state: INIT,
            rsegs: Vec::new(),
            undo_initial: undo_initial_size_in_pages(),
        });
        Ok(())
    }

    /// `srv_undo_tablespace_open_by_num`
    fn open_by_num(&self, id: space_id_t, found: &str) -> DbResult<()> {
        let num = undo_id2num(id);
        let name = format!("innodb_undo_{num:03}");
        let expected = self.make_file_name(num);
        let real = |path: &str| fil_system().path(path).canonicalize().ok();
        if real(&expected) == real(found) {
            return self.open(id, &name, &expected);
        }
        if num as usize <= FSP_IMPLICIT_UNDO_TABLESPACES {
            say(
                ERROR_LEVEL,
                ER_IB_MSG_1080,
                &[(&expected).into(), found.into(), id.into()],
            );
            return Err(dberr_t::DB_WRONG_FILE_NAME);
        }
        if !found.ends_with(".ibu") {
            say(ERROR_LEVEL, ER_IB_MSG_NOT_END_WITH_IBU, &[found.into()]);
            return Err(dberr_t::DB_WRONG_FILE_NAME);
        }
        self.open(id, &name, found)
    }

    /// `srv_undo_tablespace_fixup_num`: of a file that was not finished nothing is used.
    fn fixup_num(&self, num: u8, ids: &[space_id_t]) -> DbResult<()> {
        say(INFORMATION_LEVEL, ER_IB_MSG_1077, &[u32::from(num).into()]);
        if srv_read_only_mode() {
            say(ERROR_LEVEL, ER_IB_MSG_1078, &[]);
            return Err(dberr_t::DB_READ_ONLY);
        }
        for &id in ids.iter().filter(|&&id| undo_id2num(id) == num) {
            match (fil_space_get(id), fil_system().get_scanned_filename_by_space_id(id)) {
                (Some(_), _) => fil_delete_tablespace(id)?,
                (None, Some(path)) => delete_if_exists(&fil_system().path(&path))?,
                _ => (),
            }
            fil_system().erase_path(id);
        }
        if num as usize <= FSP_IMPLICIT_UNDO_TABLESPACES {
            delete_if_exists(&fil_system().path(&self.make_file_name(num)))?;
        }
        Ok(())
    }

    /// `srv_undo_tablespaces_init`: opens what the start has found, and makes the two that every server has.
    pub fn init(&self) -> DbResult<()> {
        let mut ids = fil_system().scanned_ids();
        ids.extend(fil_space_ids());
        ids.retain(|&id| id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id));
        ids.sort_unstable();
        ids.dedup();
        let may_create = !srv_read_only_mode() && srv_force_recovery() == 0;
        for num in 1..=FSP_MAX_UNDO_TABLESPACES as u8 {
            if self.is_active_truncate_log_present(num) {
                self.fixup_num(num, &ids)?;
                continue;
            }
            let found = ids.iter().find(|&&id| undo_id2num(id) == num);
            let found = found.and_then(|&id| Some((id, fil_system().get_scanned_filename_by_space_id(id)?)));
            if let Some((id, path)) = found {
                self.open_by_num(id, &path)?;
            } else if num as usize <= FSP_IMPLICIT_UNDO_TABLESPACES && may_create {
                let id = self.use_next_space_id(num);
                let file_name = self.make_file_name(num);
                let space = self.create_low(id, &format!("innodb_undo_{num:03}"), &file_name)?;
                self.spaces.write().push(Tablespace { state: ACTIVE, ..space });
            }
        }
        let n_implicit = self.spaces.read().iter().filter(|space| space.is_implicit()).count();
        if may_create || n_implicit == FSP_IMPLICIT_UNDO_TABLESPACES {
            return Ok(());
        }
        let mode = if srv_read_only_mode() {
            "read_only"
        } else {
            "force_recovery"
        };
        say(WARNING_LEVEL, ER_IB_MSG_1086, &[mode.into(), n_implicit.into()]);
        if n_implicit == 0 {
            say(ERROR_LEVEL, ER_IB_MSG_1087, &[mode.into()]);
            return Err(dberr_t::DB_ERROR);
        }
        Ok(())
    }

    /// `trx_rsegs_init`: the rollback segments of each undo tablespace that was opened, read by `read`. One that was made by a statement
    /// counts as empty until the dictionary has told its state.
    pub fn read_rsegs(&self, mut read: impl FnMut(space_id_t) -> DbResult<Vec<Arc<trx_rseg_t>>>) -> DbResult<()> {
        for space in self.spaces.write().iter_mut() {
            space.rsegs = read(space.id)?;
            let is_free =
                |rseg: &Arc<trx_rseg_t>| rseg.trx_ref_count.load(Acquire) == 0 && rseg.inner.enter().last.is_none();
            let is_empty = !space.is_implicit() && space.rsegs.iter().all(is_free);
            space.state = if is_empty { EMPTY } else { ACTIVE };
        }
        Ok(())
    }

    /// `Validate_files::check` of an undo tablespace: it gets the name and the state that the dictionary has. One that
    /// was not finished is made here, and the dictionary told of it.
    pub fn apply_dd(&self, id: space_id_t, name: &str, file: &str, state: undo_space_state) -> DbResult<()> {
        let num = undo_id2num(id);
        let file_name = self.file_name(file);
        if self.is_active_truncate_log_present(num) {
            if srv_read_only_mode() {
                return Err(dberr_t::DB_READ_ONLY);
            }
            say(INFORMATION_LEVEL, ER_IB_MSG_1079, &[u32::from(num).into()]);
            delete_if_exists(&fil_system().path(&file_name))?;
            let mut made = Ok(());
            let is_told = change_in_dd(name, || {
                let _ddl = self.ddl_mutex.lock();
                let new_id = next_space_id(id, num);
                self.use_space_id(new_id);
                match self.create_low(new_id, name, &file_name) {
                    Ok(mut space) => {
                        space.state = if state == ACTIVE { ACTIVE } else { EMPTY };
                        let told = (new_id, space.state.dd_state());
                        self.spaces.write().push(space);
                        Some(told)
                    }
                    Err(e) => {
                        made = Err(e);
                        None
                    }
                }
            });
            return made.and(if is_told { Ok(()) } else { Err(dberr_t::DB_ERROR) });
        }
        let is_known = self.spaces.read().iter().any(|space| space.num() == num);
        if !is_known {
            self.open(id, name, &file_name)?;
            let rsegs = trx_rsegs_of(id)?
                .into_iter()
                .map(|page| Ok(trx_rseg_mem_create(page)?.0));
            let rsegs = rsegs.collect::<DbResult<_>>()?;
            if let Some(space) = Self::find(&mut self.spaces.write(), num) {
                space.rsegs = rsegs;
                space.state = EMPTY;
            }
        }
        if let Some(space) = Self::find(&mut self.spaces.write(), num) {
            name.clone_into(&mut space.name);
            fil_rename_tablespace_by_id(space.id, name);
            space.state = state;
        }
        Ok(())
    }
}

/// `undo_spaces_init`: `dir` is where the undo logs lie.
pub fn undo_spaces_init(dir: &str) {
    undo_spaces_global.set(Tablespaces {
        dir: dir.to_owned(),
        spaces: Default::default(),
        space_id_bank: std::array::from_fn(|_| space_id_account {
            space_id: AtomicU32::new(SPACE_UNKNOWN),
            in_use: AtomicBool::new(false),
        }),
        ddl_mutex: Mutex::new(Truncate {
            marked: None,
            marked_is_empty: false,
            scan_pos: 0,
            timer: Instant::now(),
        }),
        rseg_counter: AtomicUsize::new(0),
    });
}
