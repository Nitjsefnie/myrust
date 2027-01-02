// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0start.cc.
//! Starting on a data directory, with recovery if it was not closed cleanly, and stopping.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, log_message};
use errors::*;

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
use crate::fsp0types::*;
use crate::fts0opt::fts_optimize_thread;
use crate::log0files_io::*;
use crate::log0log::*;
use crate::log0recv::*;
use crate::mtr0mtr::*;
use crate::os0file::*;
use crate::srv0srv::*;
use crate::sync0rw::RW_X_LATCH;
use crate::trx0purge::*;
use crate::trx0roll::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::trx0undo::Xid;
use crate::undo::*;
use crate::univ::*;
use crate::ut0mem::*;

#[derive(Clone, Debug)]
pub struct srv_config_t {
    /// `datadir`
    pub datadir: PathBuf,
    /// Others where tablespaces may lie: `innodb_directories` and its kind
    pub directories: Vec<PathBuf>,
    /// `innodb_undo_directory`
    pub undo_directory: PathBuf,
    /// Names of the files of the system tablespace: `innodb_data_file_path`
    pub data_files: Vec<String>,
    pub buffer_pool_size: usize,
    pub redo_log_capacity: u64,
    pub doublewrite: bool,
    pub open_files: usize,
    /// `innodb_rollback_segments`: in each undo tablespace and in the temporary one
    pub rollback_segments: usize,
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
            directories: Vec::new(),
            undo_directory: ".".into(),
            data_files: vec!["ibdata1".into()],
            buffer_pool_size: 128 << 20,
            redo_log_capacity: 100 << 20,
            doublewrite: true,
            open_files: 300,
            rollback_segments: FSP_MAX_ROLLBACK_SEGMENTS,
            log_start_lsn: LOG_START_LSN,
            purge: true,
        }
    }
}

/// The running engine
pub struct srv_t {
    cleaner: Option<buf_flush_page_cleaner>,
    checkpointer: Option<log_checkpointer>,
    purge: Option<srv_purge_thread>,
    stats: Option<dict_stats_thread>,
    fts_optimize: Option<fts_optimize_thread>,
    pub recovery: recv_result_t,
    /// Transactions that a crash interrupted, for [`Self::rollback_recovered`]
    recovered: Vec<trx_t>,
}

/// Size of a new system tablespace: `innodb_data_file_path=ibdata1:12M:autoextend`
const SYSTEM_SPACE_SIZE: u64 = 12 << 20;
const TEMP_SPACE_NAME: &str = "innodb_temporary";
/// `innodb_temp_data_file_path`
const TEMP_SPACE_FILE: &str = "./ibtmp1";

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

/// Makes the files of a new system tablespace and of its log. Nothing is in them yet.
pub fn srv_create_files(cfg: &srv_config_t) -> DbResult<()> {
    let io = |e: std::io::Error| os_file_error(&e);
    let path = cfg.datadir.join(&cfg.data_files[0]);
    let file = os_file_create(&path, true, OS_DATA_FILE, false).map_err(io)?;
    os_file_set_size(&file, 0, SYSTEM_SPACE_SIZE)?;
    let mut page = aligned_buf_t::new(srv_page_size());
    fsp_header_init_fields(&mut page, TRX_SYS_SPACE, predefined_flags());
    buf_flush_init_for_writing(&mut page, 0, srv_checksum_algorithm_t::CRC32, false);
    os_file_write(&file, &page, 0)?;
    os_file_flush(&file);
    let uuid = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.subsec_nanos());
    log_files_create(&cfg.datadir, cfg.log_start_lsn, cfg.redo_log_capacity, uuid)
}

/// `create_log_files` … `trx_sys_create_sys_pages`, `dict_create`: what is in a new system tablespace
fn create_new_db() -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let size = (SYSTEM_SPACE_SIZE / srv_page_size() as u64) as page_no_t;
    fsp_header_init(&mut mtr, TRX_SYS_SPACE, size)?;
    btr_create(
        &mut mtr,
        DICT_CLUSTERED | DICT_IBUF,
        TRX_SYS_SPACE,
        DICT_IBUF_ID_MIN,
        false,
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
fn open_tmp_tablespace(cfg: &srv_config_t) -> DbResult<Vec<page_no_t>> {
    let _ = std::fs::remove_file(cfg.datadir.join(TEMP_SPACE_FILE));
    let page_size = page_size_t::uncompressed(srv_page_size());
    let flags = fsp_flags_init(page_size, false, false, true, true, false);
    let size = (SYSTEM_SPACE_SIZE / srv_page_size() as u64) as page_no_t;
    let typ = FIL_TYPE_TEMPORARY;
    fil_create_tablespace(SRV_TMP_SPACE_ID, TEMP_SPACE_NAME, TEMP_SPACE_FILE, flags, size, typ)?;
    let mut mtr = mtr_t::start_for(true);
    fsp_header_init(&mut mtr, SRV_TMP_SPACE_ID, size)?;
    drop(mtr);
    let create = |slot| {
        let mut mtr = mtr_t::start_for(true);
        trx_rseg_header_create(&mut mtr, SRV_TMP_SPACE_ID, slot)
    };
    (0..cfg.rollback_segments).map(create).collect()
}

/// `srv_start` on a data directory. An empty one gets the files first. The page size has been set.
pub fn srv_start(cfg: &srv_config_t) -> DbResult<srv_t> {
    let read_only = srv_read_only_mode();
    if srv_force_recovery() > 0 {
        let text = format!("!!! innodb_force_recovery is set to {} !!!", srv_force_recovery());
        ib_log(INFORMATION_LEVEL, ER_IB_MSG_1121, &text);
    }
    let first = cfg.datadir.join(&cfg.data_files[0]);
    let create = !first.exists();
    if create && read_only {
        let text = format!("Can't create file '{}' when --innodb-read-only is set", first.display());
        ib_log(ERROR_LEVEL, ER_IB_MSG_448, &text);
        return Err(dberr_t::DB_ERROR);
    }
    if create {
        srv_create_files(cfg)?;
    }
    fil_init(&cfg.datadir, cfg.open_files);
    let io = |e: std::io::Error| os_file_error(&e);
    let mut space = None;
    for name in &cfg.data_files {
        let path = cfg.datadir.join(name);
        let (s, file) = match &space {
            Some(s) => (s, os_file_create(&path, false, OS_DATA_FILE, read_only).map_err(io)?),
            None => {
                // Nothing of the directory is read before this lock is there, and the file stays open: to close it would
                // give the lock back.
                let file = os_file_open_retry(&path, OS_DATA_FILE, read_only).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        let p = if read_only { "readable" } else { "writable" };
                        let text = format!("The innodb_system data file '{name}' must be {p}");
                        ib_log(ERROR_LEVEL, ER_IB_MSG_446, &text);
                        ib_log(ERROR_LEVEL, ER_IB_MSG_453, &text);
                        return dberr_t::DB_ERROR;
                    }
                    os_file_log_error(&e);
                    let text = format!("Cannot open datafile '{}'", path.display());
                    ib_log(ERROR_LEVEL, ER_IB_MSG_390, &text);
                    log_message(ERROR_LEVEL, ER_IB_MSG_1134, "InnoDB", &[]);
                    let why = ["".into(), "Cannot open a file".into()];
                    log_message(ERROR_LEVEL, ER_IB_MSG_1105, "InnoDB", &why);
                    dberr_t::DB_CANNOT_OPEN_FILE
                })?;
                let d = Datafile::new(file, &path).map_err(|_| dberr_t::DB_CORRUPTION)?;
                if d.space_id != TRX_SYS_SPACE || d.page_size.logical != srv_page_size() {
                    return Err(dberr_t::DB_ERROR);
                }
                let s = fil_space_create("innodb_system", TRX_SYS_SPACE, d.flags, FIL_TYPE_TABLESPACE)
                    .ok_or(dberr_t::DB_ERROR)?;
                (&*space.insert(s), d.into_file())
            }
        };
        let pages = file.metadata().map_err(io)?.len() / srv_page_size() as u64;
        let pages = pages as page_no_t;
        fil_node_create_open(s, name, pages, pages, Some(file));
    }
    let copies = if cfg.doublewrite {
        Pages::load(&cfg.datadir)?
    } else {
        Pages::default()
    };
    let space = space.ok_or(dberr_t::DB_ERROR)?;
    copies.recover(&space)?;
    fil_space_read_header(&space)?;
    fil_system().scan(&cfg.directories, &cfg.undo_directory).map_err(io)?;
    undo_spaces_init(&cfg.undo_directory.to_string_lossy());
    srv_rollback_segments.store(cfg.rollback_segments, Relaxed);
    let dblwr = if cfg.doublewrite {
        dblwr_t::open(&cfg.datadir)?
    } else {
        dblwr_t::disabled()
    };
    let pool = buf_pool_init(cfg.buffer_pool_size, dblwr, log_write_up_to)?;
    let recovery = recv_recovery_from_checkpoint_start(&cfg.datadir, &copies, cfg.redo_log_capacity)?;
    let mut srv = srv_t {
        cleaner: Some(buf_flush_page_cleaner::start(pool).map_err(io)?),
        checkpointer: match read_only {
            true => None,
            false => Some(log_checkpointer::start().map_err(io)?),
        },
        purge: None,
        stats: None,
        fts_optimize: None,
        recovery,
        recovered: Vec::new(),
    };
    if create {
        create_new_db()?;
        undo_spaces().init()?;
        create_dict_space()?;
    } else if let Some(path) = fil_system().get_scanned_filename_by_space_id(DICT_SPACE_ID) {
        // `dd_open_hardcoded`
        fil_ibd_open(DICT_SPACE_ID, DICT_SPACE_NAME, &path)?;
    }
    if !create
        && let Err(e) = undo_spaces().init()
        && srv_force_recovery() < SRV_FORCE_NO_UNDO_LOG_SCAN
    {
        return Err(e);
    }
    let temp_rsegs = open_tmp_tablespace(cfg)?;
    srv.recovered = trx_sys_init_at_db_start(&temp_rsegs)?;
    undo_spaces().adjust_rollback_segments(cfg.rollback_segments)?;
    dict_boot()?;
    Ok(srv)
}

impl srv_t {
    /// What a crash interrupted in the dictionary, once `dict_sys` has its tables
    pub fn rollback_dictionary(&mut self, is_logged: &dyn Fn(&Xid) -> Option<bool>) -> DbResult<()> {
        if srv_read_only_mode() {
            return Ok(());
        }
        let rolls_back = srv_force_recovery() < SRV_FORCE_NO_TRX_UNDO;
        trx_rollback_dictionary(&mut self.recovered, is_logged, rolls_back)
    }

    /// Rolls back what a crash interrupted, and begins to purge. Before it `dict_sys` has to be able to find tables. Returns
    /// the transactions that were prepared, whose fate is the binary log's or a coordinator's, and those that cannot be rolled back.
    pub fn rollback_recovered(&mut self, cfg: &srv_config_t) -> DbResult<(Vec<trx_t>, Vec<stuck_trx_t>)> {
        if srv_read_only_mode() {
            return Ok(Default::default());
        }
        let mut found = std::mem::take(&mut self.recovered);
        if srv_force_recovery() >= SRV_FORCE_NO_TRX_UNDO {
            let is_prepared = |trx: &mut trx_t| trx.state() == TRX_STATE_PREPARED;
            let prepared = found.extract_if(.., is_prepared).collect();
            self.recovered = std::mem::replace(&mut found, prepared);
        }
        let found = trx_rollback_or_clean_recovered(found)?;
        if cfg.purge && srv_force_recovery() < SRV_FORCE_NO_BACKGROUND {
            let thread = srv_purge_thread::start().map_err(|e| os_file_error(&e))?;
            self.purge = Some(thread);
        }
        if cfg.purge {
            self.stats = Some(dict_stats_thread::start().map_err(|e| os_file_error(&e))?);
            self.fts_optimize = Some(fts_optimize_thread::start().map_err(|e| os_file_error(&e))?);
        }
        Ok(found)
    }

    /// Leaves a transaction as it is for the next start of a server.
    pub fn keep(&mut self, trx: trx_t) {
        self.recovered.push(trx);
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
        undo_spaces_deinit();
        dict_sys().clear();
        crate::dict0persist::dict_persist_close();
    }

    /// `srv_shutdown`: everything goes to its place, so that the next start has nothing to do. Transactions have to have
    /// ended, but for those found at the start and prepared ones.
    pub fn shutdown(mut self) -> DbResult<()> {
        self.fts_optimize = None;
        self.stats = None;
        self.purge = None;
        crate::dict0persist::dict_persist_to_dd_table_buffer();
        self.close();
        // The temporary tablespace is thrown away.
        fil_delete_tablespace(SRV_TMP_SPACE_ID)?;
        self.stop_threads();
        if !srv_read_only_mode() {
            log_sys().make_checkpoint_at_latest();
            let lsn = log_sys().get_lsn();
            assert_eq!(lsn, log_sys().last_checkpoint_lsn());
            fil_write_flushed_lsn(lsn)?;
        }
        buf_pool_free();
        log_sys_close();
        fil_close_all_files();
        Ok(())
    }

    /// Stops the background threads. From then on pages are written only where frames run out.
    pub fn stop_threads(&mut self) {
        if let Some(t) = &mut self.fts_optimize {
            t.syncs_at_end = false;
        }
        self.fts_optimize = None;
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
