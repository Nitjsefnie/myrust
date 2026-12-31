// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0start.cc.
//! Starting on a data directory, with recovery if it was not closed cleanly, and stopping.

use std::path::PathBuf;

use crate::buf0buf::*;
use crate::buf0dblwr::*;
use crate::buf0flu::*;
use crate::db0err::*;
use crate::fil0fil::*;
use crate::log0log::*;
use crate::log0recv::*;
use crate::os0file::*;
use crate::univ::*;

#[derive(Clone, Debug)]
pub struct srv_config_t {
    /// `datadir`
    pub datadir: PathBuf,
    /// Names of the files of the system tablespace: `innodb_data_file_path`
    pub data_files: Vec<String>,
    pub buffer_pool_size: usize,
    pub redo_log_capacity: u64,
    pub doublewrite: bool,
    pub open_files: usize,
}

impl srv_config_t {
    /// MySQL's defaults
    pub fn new(datadir: impl Into<PathBuf>) -> Self {
        srv_config_t {
            datadir: datadir.into(),
            data_files: vec!["ibdata1".into()],
            buffer_pool_size: 128 << 20,
            redo_log_capacity: 100 << 20,
            doublewrite: true,
            open_files: 300,
        }
    }
}

/// The running engine
pub struct srv_t {
    cleaner: Option<buf_flush_page_cleaner>,
    checkpointer: Option<log_checkpointer>,
    pub recovery: recv_result_t,
}

/// `srv_start` on a directory that has the system tablespace. The page size has been set.
pub fn srv_start(cfg: &srv_config_t) -> DbResult<srv_t> {
    fil_init(&cfg.datadir, cfg.open_files);
    let io = |e: std::io::Error| os_file_error(&e);
    let mut space = None;
    for name in &cfg.data_files {
        let len = std::fs::metadata(cfg.datadir.join(name)).map_err(io)?.len();
        let s = match &space {
            Some(s) => s,
            None => {
                let d = Datafile::open_read_only(&cfg.datadir.join(name)).map_err(|_| dberr_t::DB_CORRUPTION)?;
                if d.space_id != TRX_SYS_SPACE || d.page_size.logical != srv_page_size() {
                    return Err(dberr_t::DB_ERROR);
                }
                space.insert(
                    fil_space_create("innodb_system", TRX_SYS_SPACE, d.flags, FIL_TYPE_TABLESPACE)
                        .ok_or(dberr_t::DB_ERROR)?,
                )
            }
        };
        fil_node_create(s, name, (len / srv_page_size() as u64) as page_no_t);
    }
    let copies = if cfg.doublewrite {
        Pages::load(&cfg.datadir)?
    } else {
        Pages::default()
    };
    let space = space.ok_or(dberr_t::DB_ERROR)?;
    copies.recover(&space)?;
    fil_space_read_header(&space)?;
    fil_system().scan().map_err(io)?;
    let dblwr = if cfg.doublewrite {
        dblwr_t::open(&cfg.datadir)?
    } else {
        dblwr_t::disabled()
    };
    let pool = buf_pool_init(cfg.buffer_pool_size, dblwr, log_write_up_to)?;
    let recovery = recv_recovery_from_checkpoint_start(&cfg.datadir, &copies, cfg.redo_log_capacity)?;
    Ok(srv_t {
        cleaner: Some(buf_flush_page_cleaner::start(pool).map_err(io)?),
        checkpointer: Some(log_checkpointer::start().map_err(io)?),
        recovery,
    })
}

impl srv_t {
    /// `srv_shutdown`: everything goes to its place, so that the next start has nothing to do.
    pub fn shutdown(mut self) -> DbResult<()> {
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
        self.checkpointer = None;
        self.cleaner = None;
    }

    /// Stops without writing anything: what a crash leaves. For tests.
    pub fn crash(mut self) {
        self.stop_threads();
        buf_pool_discard();
        log_sys_close();
        fil_close_all_files();
    }
}
