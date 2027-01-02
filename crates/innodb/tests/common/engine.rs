//! An engine on a data directory of its own, with little more in it than a system tablespace.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use innodb::buf0buf::*;
use innodb::fil0fil::*;
use innodb::fil0types::*;
use innodb::fsp0fsp::*;
use innodb::fsp0types::*;
use innodb::mtr0mtr::*;
use innodb::srv0start::*;
use innodb::sync0rw::*;
use innodb::univ::*;

pub struct TestDir {
    pub path: PathBuf,
    pub cfg: srv_config_t,
    keep: bool,
}

impl TestDir {
    pub fn new(name: &str, page_size: usize) -> Self {
        srv_page_size_set(page_size);
        // Cargo gives tests a directory, but none to the examples that include this file.
        let base = option_env!("CARGO_TARGET_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
        // Runs with other seeds may go on at the same time.
        let seed = std::env::var("INNODB_TEST_SEED").unwrap_or_default();
        let path = base.join(format!("innodb-{name}{seed}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        let mut dir = Self::existing(path, page_size);
        dir.keep = false;
        dir
    }

    /// One that another process made, and removes
    pub fn existing(path: PathBuf, page_size: usize) -> Self {
        srv_page_size_set(page_size);
        let mut cfg = srv_config_t::new(&path);
        cfg.buffer_pool_size = 32 << 20;
        cfg.redo_log_capacity = 16 << 20;
        cfg.rollback_segments = 2;
        cfg.purge = false;
        TestDir { path, cfg, keep: true }
    }

    pub fn start(&self) -> srv_t {
        srv_start(&self.cfg).unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

pub fn pool() -> &'static buf_pool_t {
    buf_pool()
}

pub fn create_space(id: space_id_t, path: &str) -> Arc<fil_space_t> {
    let flags = fsp_flags_init(
        page_size_t::uncompressed(srv_page_size()),
        true,
        false,
        false,
        false,
        false,
    );
    create_space_of(id, path, flags)
}

pub fn create_space_of(id: space_id_t, path: &str, flags: u32) -> Arc<fil_space_t> {
    let name = fil_path_to_space_name(path);
    let typ = FIL_TYPE_TABLESPACE;
    let space = fil_create_tablespace(id, &name, path, flags, FIL_IBD_FILE_INITIAL_SIZE, typ).unwrap();
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, id, FIL_IBD_FILE_INITIAL_SIZE).unwrap();
    space
}

/// The pages of the tablespace in the pool or in the file, without what is only set when a page is written. Pages that
/// were never given out are left out.
pub fn all_pages(space: space_id_t) -> BTreeMap<page_no_t, Vec<u8>> {
    let page = |n| {
        let g = buf_pool().page_get(page_id_t::new(space, n), RW_S_LATCH).unwrap();
        let mut p = g.data().to_vec();
        p[FIL_PAGE_SPACE_OR_CHKSUM..4].fill(0);
        p[FIL_PAGE_LSN..FIL_PAGE_LSN + 8].fill(0);
        let end = p.len() - FIL_PAGE_END_LSN_OLD_CHKSUM;
        p[end..].fill(0);
        (n, p)
    };
    (0..fil_space_get(space).unwrap().size()).map(page).collect()
}
