// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0quiesce.cc, storage/innobase/include/row0quiesce.h.
//! `FLUSH TABLES … FOR EXPORT`: the pages of a tablespace go to its file, and a file `.cfg` beside it describes the table, for
//! `IMPORT TABLESPACE` in another server.

use crate::buf0buf::buf_pool;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::dict0sdi::dict_sdi_get_table;
use crate::fil0fil::*;
use crate::log0log::log_sys;
use crate::os0file::os_file_error;
use crate::univ::*;

pub const IB_EXPORT_CFG_VERSION_V1: u32 = 1;
pub const IB_EXPORT_CFG_VERSION_V2: u32 = 2;
pub const IB_EXPORT_CFG_VERSION_V3: u32 = 3;
pub const IB_EXPORT_CFG_VERSION_V4: u32 = 4;
pub const IB_EXPORT_CFG_VERSION_V5: u32 = 5;
pub const IB_EXPORT_CFG_VERSION_V6: u32 = 6;
pub const IB_EXPORT_CFG_VERSION_V7: u32 = 7;
pub const IB_EXPORT_CFG_VERSION_V8: u32 = 8;

/// `DATA_MBMINMAXLEN`
pub(crate) fn mbminmaxlen(t: &dtype_t) -> u32 {
    u32::from(t.mbmaxlen) * 5 + u32::from(t.mbminlen)
}

/// The file `.cfg` of a tablespace: `dd_get_meta_data_filename`
pub fn cfg_path(ibd: &str) -> String {
    format!("{}.cfg", ibd.strip_suffix(".ibd").unwrap_or(ibd))
}

#[derive(Default)]
struct Cfg(Vec<u8>);

impl Cfg {
    fn n(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    fn text(&mut self, s: &str) {
        self.n(s.len() as u32 + 1);
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
    }

    /// `row_quiesce_write_header`
    fn header(&mut self, table: &dict_table_t, hostname: &str, space_flags: u32) {
        self.n(IB_EXPORT_CFG_VERSION_V8);
        self.text(hostname);
        self.text(&table.name);
        let autoinc = *table.state.autoinc.enter();
        self.0.extend_from_slice(&autoinc.to_be_bytes());
        self.n(srv_page_size() as u32);
        self.n(table.flags);
        self.n(table.cols.len() as u32);
        self.n(table.first_index().n_instant_nullable as u32);
        let dropped = table.cols.iter().filter(|c| c.is_instant_dropped()).count();
        self.n(table.initial_col_count as u32);
        self.n(table.current_col_count as u32);
        self.n(table.total_col_count as u32);
        self.n(dropped as u32);
        self.n(u32::from(table.current_row_version));
        self.n(space_flags);
        // No page compression
        self.0.push(0);
    }

    /// `row_quiesce_write_table`. `dropped` gives what the dictionary has of a column that was dropped instantly
    /// (`row_quiesce_write_dropped_col_metadata`).
    fn table(&mut self, table: &dict_table_t, dropped: &dyn Fn(&str) -> Vec<u8>) {
        for (i, col) in table.cols.iter().enumerate() {
            self.n(col.typ.prtype);
            self.n(col.typ.mtype.into());
            self.n(col.typ.len);
            self.n(mbminmaxlen(&col.typ));
            self.n(i as u32);
            self.n(col.ord_part.into());
            self.n(col.max_prefix);
            self.text(&col.name);
            let version = |v: row_version_t| v.to_be_bytes();
            self.0.extend_from_slice(&version(col.version_added));
            self.0.extend_from_slice(&version(col.version_dropped));
            self.n(col.phy_pos.unwrap_or(u32::MAX));
            if col.is_instant_dropped() {
                self.0.extend(dropped(&col.name));
            }
            match &col.instant_default {
                None => self.0.push(0),
                Some(None) => self.0.extend([1, 1]),
                Some(Some(v)) => {
                    self.0.extend([1, 0]);
                    self.n(v.len() as u32);
                    self.0.extend_from_slice(v);
                }
            }
        }
    }

    /// `row_quiesce_write_one_index`, `row_quiesce_write_index_fields`
    fn index(&mut self, index: &dict_index_t) {
        self.0.extend_from_slice(&index.id.to_be_bytes());
        let uniq = index.n_uniq as u32;
        for v in [
            index.space,
            index.page,
            index.typ,
            index.trx_id_offset as u32,
            index.n_user_defined_cols as u32,
            uniq,
            index.n_nullable as u32,
            index.n_fields as u32,
        ] {
            self.n(v);
        }
        self.text(&index.name);
        for field in &index.fields[..index.n_fields] {
            self.n(field.prefix_len);
            self.n(field.fixed_len);
            self.n(field.is_ascending.into());
            self.text(&field.col.name);
        }
    }
}

/// `row_quiesce_table_start`: every page is in the file, and the file `.cfg` is written. Nobody changes the table meanwhile, and
/// purge stands still ([`crate::trx0purge::trx_purge_t::stop`]).
pub fn row_quiesce_table_start(
    table: &dict_table_t,
    hostname: &str,
    dropped: &dyn Fn(&str) -> Vec<u8>,
) -> DbResult<()> {
    buf_pool().flush_sync(log_sys().get_lsn() + 1);
    fil_flush(table.space);
    let space = fil_space_acquire(table.space)?;
    let mut cfg = Cfg::default();
    cfg.header(table, hostname, space.flags());
    cfg.table(table, dropped);
    let sdi = dict_sdi_get_table(table.space)?;
    cfg.n((table.indexes.len() + usize::from(sdi.is_some())) as u32);
    if let Some(sdi) = &sdi {
        cfg.index(sdi.first_index());
    }
    table.indexes.iter().for_each(|i| cfg.index(i));
    let path = fil_system().path(&cfg_path(&space.path()));
    std::fs::write(path, cfg.0).map_err(|e| os_file_error(&e))
}

/// `row_quiesce_table_complete`
pub fn row_quiesce_table_complete(table: &dict_table_t) {
    if let Some(space) = fil_space_get(table.space) {
        let _ = std::fs::remove_file(fil_system().path(&cfg_path(&space.path())));
    }
}
