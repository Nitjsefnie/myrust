// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0start.cc.
//! Starting on a data directory, with recovery if it was not closed cleanly, and stopping.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

use crate::btr0btr::*;
use crate::buf0buf::*;
use crate::buf0checksum::*;
use crate::buf0dblwr::*;
use crate::buf0flu::*;
use crate::db0err::*;
use crate::dict0boot::*;
use crate::dict0crea::btr_sdi_create_index;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::dict0stats::dict_stats_thread;
use crate::fil0fil::*;
use crate::fil0types::{FIL_PAGE_TYPE, FIL_PAGE_TYPE_LEGACY_DBLWR};
use crate::fsp0fsp::*;
use crate::fsp0sysspace::*;
use crate::fsp0types::*;
use crate::ib_log;
use crate::log0files_io::*;
use crate::log0log::*;
use crate::log0recv::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::os0file::*;
use crate::srv0undo::*;
use crate::sync0rw::RW_X_LATCH;
use crate::trx0purge::*;
use crate::trx0roll::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::univ::*;
use crate::ut0mem::*;
use errors::*;

#[derive(Clone, Debug)]
pub struct srv_config_t {
    /// `datadir`
    pub datadir: PathBuf,
    /// Whether the files are to be made (`--initialize`); `None`: if there are none
    pub create_new_db: Option<bool>,
    /// `innodb_data_home_dir`, `innodb_data_file_path`, `innodb_temp_data_file_path`
    pub data_home: String,
    pub data_file_path: String,
    pub temp_data_file_path: String,
    /// `innodb_log_group_home_dir`, `innodb_doublewrite_dir`
    pub log_group_home_dir: String,
    pub doublewrite_dir: String,
    pub buffer_pool_size: usize,
    pub redo_log_capacity: u64,
    pub doublewrite: bool,
    pub open_files: usize,
    /// `innodb_rollback_segments`: in each undo tablespace and in the temporary one
    pub rollback_segments: usize,
    /// `innodb_directories`, `innodb_undo_directory`: where tablespaces are looked for, and where undo tablespaces are made
    pub directories: Vec<String>,
    pub undo_dir: String,
    /// Where the log of a new data directory begins
    pub log_start_lsn: lsn_t,
    /// Runs the purge of what transactions leave behind.
    pub purge: bool,
}

impl srv_config_t {
    /// MySQL's defaults
    pub fn new(datadir: impl Into<PathBuf>) -> Self {
        srv_config_t {
            datadir: datadir.into(),
            create_new_db: None,
            data_home: String::new(),
            data_file_path: "ibdata1:12M:autoextend".into(),
            temp_data_file_path: "ibtmp1:12M:autoextend".into(),
            log_group_home_dir: "./".into(),
            doublewrite_dir: ".".into(),
            buffer_pool_size: 128 << 20,
            redo_log_capacity: 100 << 20,
            doublewrite: true,
            open_files: 300,
            rollback_segments: FSP_MAX_ROLLBACK_SEGMENTS,
            directories: Vec::new(),
            undo_dir: "./".into(),
            log_start_lsn: LOG_START_LSN,
            purge: true,
        }
    }

    /// The system tablespace and the temporary one as the options have them. `None`: the log has what is wrong.
    pub fn sys_spaces(&self) -> Option<(SysTablespace, SysTablespace)> {
        let (sys, tmp) = (&self.data_file_path, &self.temp_data_file_path);
        let Some(sys_space) = SysTablespace::parse_params(SYS_SPACE_NAME, TRX_SYS_SPACE, &self.data_home, sys) else {
            let text = format!("Unable to parse innodb_data_file_path={sys}");
            ib_log!(Error, ER_IB_MSG_545, &text);
            return None;
        };
        let Some(tmp_space) = SysTablespace::parse_params(TEMP_SPACE_NAME, SRV_TMP_SPACE_ID, &self.data_home, tmp)
        else {
            let text = format!("Unable to parse innodb_temp_data_file_path={tmp}");
            ib_log!(Error, ER_IB_MSG_546, &text);
            return None;
        };
        if sys_space.intersection(&tmp_space) {
            ib_log!(Error, ER_INNODB_FILES_SAME, TEMP_SPACE_NAME, SYS_SPACE_NAME);
            return None;
        }
        Some((sys_space, tmp_space))
    }
}

/// The running engine
pub struct srv_t {
    cleaner: Option<buf_flush_page_cleaner>,
    checkpointer: Option<log_checkpointer>,
    purge: Option<srv_purge_thread>,
    stats: Option<dict_stats_thread>,
    pub recovery: recv_result_t,
    /// Transactions that a crash interrupted, for [`Self::rollback_recovered`]
    recovered: Vec<trx_t>,
}

/// `dict_sys_t::s_sys_space_name`, `s_temp_space_name`
pub const SYS_SPACE_NAME: &str = "innodb_system";
pub const TEMP_SPACE_NAME: &str = "innodb_temporary";
/// `MIN_EXPECTED_TABLESPACE_SIZE`, and what the temporary tablespace needs
const MIN_EXPECTED_TABLESPACE_SIZE: u64 = 5 << 20;
const MIN_TEMP_SPACE_SIZE: u64 = 12 << 20;

/// `dict_sys_t::s_dd_space_name`, `s_dd_space_file_name`
pub const DICT_SPACE_NAME: &str = "mysql";
pub const DICT_SPACE_FILE: &str = "mysql.ibd";

/// `predefined_flags`: of the system tablespace and of the dictionary's
pub fn predefined_flags() -> u32 {
    let flags = fsp_flags_init(
        page_size_t::uncompressed(srv_page_size()),
        false,
        false,
        true,
        false,
        false,
    );
    flags | FSP_FLAGS_MASK_SDI
}

/// The first page of a new system tablespace, whose number recovery looks for. Nothing else is in the files yet.
fn write_sys_space_header(space: &fil_space_t) -> DbResult<()> {
    let mut page = aligned_buf_t::new(srv_page_size());
    fsp_header_init_fields(&mut page, TRX_SYS_SPACE, space.flags());
    buf_flush_init_for_writing(&mut page, 0, srv_checksum_algorithm_t::CRC32, false);
    fil_io_write(page_id_t::new(TRX_SYS_SPACE, 0), &page)?;
    fil_flush(TRX_SYS_SPACE);
    Ok(())
}

/// `read_lsn_and_check_flags`, `Datafile::validate_first_page`: the first page of the system tablespace, from its copy if it is damaged.
/// Returns up to where the log was written when the server stopped.
fn read_sys_space_header(space: &fil_space_t, copies: &Pages) -> DbResult<lsn_t> {
    let id = page_id_t::new(TRX_SYS_SPACE, 0);
    let path = space.path();
    let mut page = aligned_buf_t::new(srv_page_size());
    let mut validate = || {
        fil_io_read(id, &mut page)?;
        let flags = fsp_header_get_flags(&page);
        let wrong = if page.iter().all(|&b| b == 0) {
            "Header page consists of zero bytes"
        } else if page_size_t::from_flags(flags).logical != srv_page_size() {
            let text = format!(
                "Data file '{path}' uses page size {}, but the innodb_page_size start-up parameter is {}",
                page_size_t::from_flags(flags).logical,
                srv_page_size()
            );
            ib_log!(Error, ER_IB_MSG_397, &text);
            return Err(dberr_t::DB_ERROR);
        } else if !fsp_flags_is_valid(flags) {
            "Tablespace flags are invalid"
        } else if page_get_page_no(&page) != 0 {
            "Header page contains inconsistent data"
        } else if fsp_header_get_space_id(&page) != TRX_SYS_SPACE {
            return Err(dberr_t::DB_WRONG_FILE_NAME);
        } else if buf_page_is_corrupted(&page, srv_checksum_algorithm_t::CRC32) {
            "Checksum mismatch"
        } else {
            space.set_flags(flags);
            return Ok(mach_read_from_8(&page, FIL_PAGE_FILE_FLUSH_LSN));
        };
        let text = format!(
            "{wrong} in datafile: {path}, Space ID:0, Flags: {flags}. Please refer to http://dev.mysql.com/doc/refman/9.7/en/innodb-troubleshooting-datadict.html for \
             how to resolve the issue."
        );
        ib_log!(Error, ER_IB_MSG_399, &text);
        Err(dberr_t::DB_CORRUPTION)
    };
    validate().or_else(|e| {
        if !copies.has(id) {
            let text = format!(
                "Corrupted page [page id: space=0, page number=0] of datafile '{path}' could not be found in the doublewrite buffer."
            );
            ib_log!(Error, ER_IB_MSG_412, &text);
            return Err(e);
        }
        copies.recover(space)?;
        validate()
    })
}

/// `log_sys_init`: whether the directory of the log is what the start needs. `new_files_lsn`: a log is made that begins there.
fn log_sys_check_directory(cfg: &srv_config_t, create: bool, flushed_lsn: lsn_t) -> DbResult<()> {
    let root = format!("{}/", cfg.log_group_home_dir.trim_end_matches('/'));
    let subdir = format!("{root}{LOG_DIRECTORY_NAME}/");
    let not_empty = |dir: &str| {
        ib_log!(Error, ER_IB_MSG_LOG_INIT_DIR_NOT_EMPTY_WONT_INITIALIZE, dir);
        Err(dberr_t::DB_ERROR)
    };
    let path = |name: &str| fil_system().path(name);
    let Ok(entries) = std::fs::read_dir(path(&root)) else {
        ib_log!(Error, ER_IB_MSG_LOG_INIT_DIR_LIST_FAILED, &root);
        return Err(dberr_t::DB_NOT_FOUND);
    };
    let is_old = |name: &str| {
        name.strip_prefix("ib_logfile")
            .is_some_and(|n| n.parse::<u32>().is_ok())
    };
    if entries.flatten().any(|e| is_old(&e.file_name().to_string_lossy())) {
        // shortcut: a log from before 8.0.30 is refused, as is every other file format of old; to be read when upgrades are ported.
        return if create {
            not_empty(&root)
        } else {
            Err(dberr_t::DB_UNSUPPORTED)
        };
    }
    let dir = path(&subdir);
    let new_files_lsn = match std::fs::read_dir(&dir) {
        Ok(entries) => {
            let is_used = |name: &str| log_file_parse_name(name).is_some_and(|(_, unused)| !unused);
            let is_empty = !entries.flatten().any(|e| is_used(&e.file_name().to_string_lossy()));
            match (create, is_empty) {
                (true, false) => return not_empty(&subdir),
                (true, true) => cfg.log_start_lsn,
                (false, false) => return Ok(()),
                // It was closed cleanly, and somebody took the log away.
                (false, true) => flushed_lsn.next_multiple_of(OS_FILE_LOG_BLOCK_SIZE as u64),
            }
        }
        Err(_) if create => {
            std::fs::create_dir(&dir).map_err(|e| {
                os_file_handle_error(&e, &subdir, "mkdir", false);
                dberr_t::DB_ERROR
            })?;
            cfg.log_start_lsn
        }
        Err(_) => {
            let missing = [LOG_DIRECTORY_NAME, "ib_logfile", &root];
            ib_log!(
                Error,
                ER_IB_MSG_LOG_INIT_DIR_MISSING_SUBDIR,
                missing[0],
                missing[1],
                missing[2]
            );
            return Err(dberr_t::DB_ERROR);
        }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let uuid = now.map_or(1, |d| d.subsec_nanos());
    log_files_create(&path(&root), new_files_lsn, cfg.redo_log_capacity, uuid)?;
    let first = new_files_lsn + LOG_BLOCK_HDR_SIZE as lsn_t;
    ib_log!(Information, ER_IB_MSG_LOG_FILES_INITIALIZED, first);
    Ok(())
}

/// `create_log_files` … `trx_sys_create_sys_pages`, `dict_create`, what is in a new system tablespace
fn create_new_db(size: page_no_t) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, TRX_SYS_SPACE, size)?;
    btr_create(
        &mut mtr,
        DICT_CLUSTERED | DICT_IBUF,
        TRX_SYS_SPACE,
        DICT_IBUF_ID_MIN,
        false,
        None,
    )?;
    mtr.restart();
    trx_sysf_create(&mut mtr)?;
    mtr.restart();
    dict_hdr_create(&mut mtr)?;
    drop(mtr);
    btr_sdi_create_index(TRX_SYS_SPACE)?;
    dblwr_v1_create()?;
    Ok(())
}

/// `dblwr::v1::create`: two extents that nothing uses any more, but every server expects them in their place.
fn dblwr_v1_create() -> DbResult<()> {
    let at = srv_page_size() - TRX_SYS_DOUBLEWRITE;
    let extent = fsp_extent_size(srv_page_size());
    let page = page_id_t::new(TRX_SYS_SPACE, FSP_TRX_SYS_PAGE_NO);
    let mut mtr = mtr_t::start();
    let b = mtr.page_get(page, RW_X_LATCH)?;
    let seg = ptr_t::new(b, at + TRX_SYS_DOUBLEWRITE_FSEG);
    fseg_create_general(&mut mtr, TRX_SYS_SPACE, Some(seg), at + TRX_SYS_DOUBLEWRITE_FSEG, false)?;
    let mut prev = 0;
    for i in 0..2 * extent + extent / 2 {
        if i % 16 == 0 {
            mtr.restart();
        }
        let b = mtr.page_get(page, RW_X_LATCH)?;
        let header = fseg_header_read(mtr.page(b), at + TRX_SYS_DOUBLEWRITE_FSEG);
        let new = fseg_alloc_free_page_general(&mut mtr, header, prev + 1, FSP_UP, false)?;
        prev = mtr.id(new).page_no;
        mtr.write_2(ptr_t::new(new, FIL_PAGE_TYPE), FIL_PAGE_TYPE_LEGACY_DBLWR as usize);
        let block = match i {
            _ if i == extent / 2 => TRX_SYS_DOUBLEWRITE_BLOCK1,
            _ if i == extent / 2 + extent => TRX_SYS_DOUBLEWRITE_BLOCK2,
            _ => continue,
        };
        if prev != (i + extent / 2) {
            return Err(dberr_t::DB_ERROR);
        }
        for repeat in [0, TRX_SYS_DOUBLEWRITE_REPEAT] {
            mtr.write_4(ptr_t::new(b, at + block + repeat), prev);
        }
    }
    let b = mtr.page_get(page, RW_X_LATCH)?;
    for repeat in [0, TRX_SYS_DOUBLEWRITE_REPEAT] {
        mtr.write_4(
            ptr_t::new(b, at + TRX_SYS_DOUBLEWRITE_MAGIC + repeat),
            TRX_SYS_DOUBLEWRITE_MAGIC_N,
        );
    }
    let stored = ptr_t::new(b, at + TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED);
    mtr.write_4(stored, TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N);
    Ok(())
}

/// `dd_create_hardcoded`: the tablespace of the dictionary's own tables, still without them
fn create_dict_space() -> DbResult<()> {
    let (id, size) = (DICT_SPACE_ID, FIL_IBD_FILE_INITIAL_SIZE);
    let file = format!("./{DICT_SPACE_FILE}");
    fil_create_tablespace(
        id,
        DICT_SPACE_NAME,
        &file,
        predefined_flags(),
        size,
        FIL_TYPE_TABLESPACE,
    )?;
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, id, size)?;
    drop(mtr);
    btr_sdi_create_index(id)
}

/// `srv_open_tmp_tablespace`: made anew at every start. Returns its rollback segments.
fn open_tmp_tablespace(cfg: &srv_config_t, space: &mut SysTablespace) -> DbResult<Vec<page_no_t>> {
    space.delete_files();
    ib_log!(Information, ER_IB_MSG_1098);
    space.check_file_spec(true, MIN_TEMP_SPACE_SIZE).inspect_err(|_| {
        ib_log!(Error, ER_IB_MSG_1100, TEMP_SPACE_NAME);
    })?;
    let page_size = page_size_t::uncompressed(srv_page_size());
    let flags = fsp_flags_init(page_size, false, false, true, true, false);
    space.open_or_create(true, flags, FIL_TYPE_TEMPORARY).inspect_err(|_| {
        ib_log!(Error, ER_IB_MSG_1101, TEMP_SPACE_NAME);
    })?;
    let mut mtr = mtr_t::start_for(true);
    fsp_header_init(&mut mtr, SRV_TMP_SPACE_ID, space.get_sum_of_sizes())?;
    drop(mtr);
    create_rsegs(SRV_TMP_SPACE_ID, cfg.rollback_segments)
}

/// `srv_start`'s last check: the files are those that the tablespace's header speaks of.
fn check_sum_of_sizes(space: &fil_space_t, sys_space: &SysTablespace) -> DbResult<()> {
    let (in_header, sum) = (space.size_in_header.load(Relaxed), sys_space.get_sum_of_sizes());
    let grows = sys_space.can_auto_extend_last_file();
    if sum >= in_header && (grows || sum == in_header) {
        return Ok(());
    }
    let codes = match grows {
        true => (ER_IB_MSG_1149, ER_IB_MSG_1150),
        false => (ER_IB_MSG_1147, ER_IB_MSG_1148),
    };
    ib_log!(Error, codes.0, in_header, sum);
    if sum >= in_header {
        return Ok(());
    }
    ib_log!(Error, codes.1);
    Err(dberr_t::DB_ERROR)
}

/// `innobase_init_files`, `srv_start`. An empty data directory gets the files first. The page size has been set.
pub fn srv_start(cfg: &srv_config_t) -> DbResult<srv_t> {
    srv_is_being_started.store(true, Relaxed);
    let (mut sys_space, mut tmp_space) = cfg.sys_spaces().ok_or(dberr_t::DB_ERROR)?;
    fil_init(&cfg.datadir, cfg.open_files);
    let exists = || fil_system().path(&sys_space.files[0].path).exists();
    let create = cfg.create_new_db.unwrap_or_else(|| !exists());
    sys_space.check_file_spec(create, MIN_EXPECTED_TABLESPACE_SIZE)?;
    let srv = start(cfg, create, &mut sys_space, &mut tmp_space).inspect_err(|e| {
        let code = if create { ER_IB_MSG_1104 } else { ER_IB_MSG_1105 };
        ib_log!(Error, code, "", e.text());
    })?;
    srv_is_being_started.store(false, Relaxed);
    Ok(srv)
}

fn start(
    cfg: &srv_config_t,
    create: bool,
    sys_space: &mut SysTablespace,
    tmp_space: &mut SysTablespace,
) -> DbResult<srv_t> {
    fil_system().set_dirs(&cfg.directories, &cfg.undo_dir);
    fil_system().scan()?;
    srv_rollback_segments.store(cfg.rollback_segments as u32, Relaxed);
    let io = |e: std::io::Error| os_file_error(&e);
    let opened = sys_space.open_or_create(create, predefined_flags(), FIL_TYPE_TABLESPACE);
    let (space, sum_new_sizes) = opened.inspect_err(|e| {
        if *e == dberr_t::DB_CANNOT_OPEN_FILE {
            ib_log!(Error, ER_IB_MSG_1134);
        }
    })?;
    let doublewrite_dir = fil_system().path(&cfg.doublewrite_dir);
    let copies = match cfg.doublewrite && doublewrite_dir.exists() {
        true => Pages::load(&doublewrite_dir)?,
        false => Pages::default(),
    };
    let mut flushed_lsn = cfg.log_start_lsn;
    if create {
        write_sys_space_header(&space)?;
    } else {
        flushed_lsn = read_sys_space_header(&space, &copies)?;
        if flushed_lsn < LOG_START_LSN {
            ib_log!(Error, ER_IB_MSG_DATA_DIRECTORY_NOT_INITIALIZED_OR_CORRUPTED);
            return Err(dberr_t::DB_ERROR);
        }
    }
    copies.recover(&space)?;
    fil_space_read_header(&space)?;
    let dblwr = match cfg.doublewrite {
        true => dblwr_t::open(&doublewrite_dir)?,
        false => dblwr_t::disabled(),
    };
    let pool = buf_pool_init(cfg.buffer_pool_size, dblwr, log_write_up_to)?;
    log_sys_check_directory(cfg, create, flushed_lsn)?;
    let log_dir = fil_system().path(&cfg.log_group_home_dir);
    let recovery = recv_recovery_from_checkpoint_start(&log_dir, &copies, cfg.redo_log_capacity)?;
    let mut srv = srv_t {
        cleaner: Some(buf_flush_page_cleaner::start(pool).map_err(io)?),
        checkpointer: Some(log_checkpointer::start().map_err(io)?),
        purge: None,
        stats: None,
        recovery,
        recovered: Vec::new(),
    };
    if create {
        create_new_db(sum_new_sizes)?;
        create_dict_space()?;
    } else if let Some(path) = fil_system().get_scanned_filename_by_space_id(DICT_SPACE_ID) {
        // `dd_open_hardcoded`
        fil_ibd_open(DICT_SPACE_ID, DICT_SPACE_NAME, &path)?;
    }
    let undo_spaces = srv_undo_tablespaces_open()?;
    let temp_rsegs = open_tmp_tablespace(cfg, tmp_space)?;
    srv.recovered = trx_sys_init_at_db_start(&undo_spaces, &temp_rsegs)?;
    dict_boot()?;
    if !create {
        fil_space_read_header(&space)?;
        check_sum_of_sizes(&space, sys_space)?;
    }
    Ok(srv)
}

impl srv_t {
    /// What a crash interrupted in the dictionary, once `dict_sys` has its tables
    pub fn rollback_dictionary(&mut self) -> DbResult<()> {
        trx_rollback_dictionary(&mut self.recovered)
    }

    /// Rolls back what a crash interrupted, and begins to purge. Before it `dict_sys` has to be able to find tables. Returns
    /// the transactions that were prepared: their fate is the binary log's or a coordinator's.
    pub fn rollback_recovered(&mut self, cfg: &srv_config_t) -> DbResult<Vec<trx_t>> {
        let prepared = trx_rollback_or_clean_recovered(std::mem::take(&mut self.recovered))?;
        if cfg.purge {
            let thread = srv_purge_thread::start().map_err(|e| os_file_error(&e))?;
            self.purge = Some(thread);
            self.stats = Some(dict_stats_thread::start().map_err(|e| os_file_error(&e))?);
        }
        Ok(prepared)
    }

    /// How many transactions [`Self::rollback_recovered`] would find
    pub fn n_recovered(&self) -> usize {
        self.recovered.len()
    }

    fn close(&mut self) {
        for mut trx in std::mem::take(&mut self.recovered) {
            trx.forget();
        }
        trx_purge_sys_close();
        trx_sys_close();
        dict_sys().clear();
        crate::dict0persist::dict_persist_close();
    }

    /// `srv_shutdown`: everything goes to its place, so that the next start has nothing to do. Transactions have to have
    /// ended, but for those found at the start and prepared ones.
    pub fn shutdown(mut self) -> DbResult<()> {
        self.stats = None;
        self.purge = None;
        crate::dict0persist::dict_persist_to_dd_table_buffer();
        self.close();
        // The temporary tablespace is thrown away.
        fil_delete_tablespace(SRV_TMP_SPACE_ID)?;
        self.stop_threads();
        log_sys().make_checkpoint_at_latest();
        let lsn = log_sys().get_lsn();
        assert_eq!(lsn, log_sys().last_checkpoint_lsn());
        fil_write_flushed_lsn(lsn)?;
        buf_pool_free();
        log_sys_close();
        fil_close_all_files();
        Ok(())
    }

    /// Stops the background threads. From then on pages are written only where frames run out.
    pub fn stop_threads(&mut self) {
        self.stats = None;
        self.purge = None;
        self.checkpointer = None;
        self.cleaner = None;
    }

    /// Stops without writing anything: what a crash leaves. For tests.
    pub fn crash(mut self) {
        self.stop_threads();
        self.close();
        buf_pool_discard();
        log_sys_close();
        fil_close_all_files();
    }
}
