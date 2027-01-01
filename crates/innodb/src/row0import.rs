// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0import.cc, storage/innobase/fil/fil0fil.cc (fil_tablespace_iterate).
//! `ALTER TABLE … IMPORT TABLESPACE`: every page of a file from another server gets the numbers that this one has for the table, its
//! indexes and its transactions. With a file `.cfg` beside it the table is compared first; without one the roots of the indexes are
//! looked for in the pages.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::buf0buf::buf_pool;
use crate::buf0checksum::*;
use crate::data0data::BTR_EXTERN_FIELD_REF_SIZE;
use crate::db0err::*;
use crate::dict0crea::dict_tf_to_fsp_flags;
use crate::dict0mem::*;
use crate::dict0sdi::DICT_SDI_INDEX_ID;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::lob0lob::*;
use crate::log0log::log_sys;
use crate::mach0data::*;
use crate::mtr0log::mlog_t;
use crate::mtr0mtr::*;
use crate::os0file::os_file_error;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::row0quiesce::*;
use crate::row0upd::*;
use crate::trx0sys::trx_sys;
use crate::trx0undo::*;
use crate::univ::*;

/// What the import tells besides its end: texts of `ER_TABLE_SCHEMA_MISMATCH`
pub type Messages = Vec<String>;

/// `row_index_t`
#[derive(Debug, Default)]
struct row_index_t {
    id: index_id_t,
    page_no: page_no_t,
    n_nullable: u32,
    name: String,
    /// Name, length of the prefix, fixed length, whether it ascends
    fields: Vec<(String, u32, u32, bool)>,
}

#[derive(Debug, Default)]
struct cfg_col_t {
    prtype: u32,
    mtype: u32,
    len: u32,
    mbminmaxlen: u32,
    ord_part: u32,
    max_prefix: u32,
    name: String,
    is_dropped: bool,
}

/// `row_import`
#[derive(Debug, Default)]
struct row_import {
    version: u32,
    autoinc: u64,
    page_size: u32,
    flags: u32,
    cols: Vec<cfg_col_t>,
    counts: [u32; 5],
    space_flags: u32,
    compression: u8,
    indexes: Vec<row_index_t>,
}

/// What became of the import: the next AUTO_INCREMENT (0: not known) and the root of each index
#[derive(Debug)]
pub struct imported_t {
    pub autoinc: u64,
    pub roots: Vec<(index_id_t, page_no_t)>,
}

struct CfgReader<'a>(&'a [u8]);

impl<'a> CfgReader<'a> {
    fn bytes(&mut self, n: usize) -> DbResult<&'a [u8]> {
        if n > self.0.len() {
            return Err(dberr_t::DB_IO_ERROR);
        }
        let (b, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(b)
    }

    fn n(&mut self) -> DbResult<u32> {
        self.bytes(4).map(|b| mach_read_from_4(b, 0))
    }

    fn text(&mut self) -> DbResult<String> {
        let n = self.n()? as usize;
        if n == 0 || n > 1024 {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let b = self.bytes(n)?;
        Ok(String::from_utf8_lossy(&b[..n - 1]).into_owned())
    }

    /// `row_import_read_meta_data` and what it calls
    fn cfg(&mut self) -> DbResult<row_import> {
        let mut cfg = row_import {
            version: self.n()?,
            ..Default::default()
        };
        if !(IB_EXPORT_CFG_VERSION_V1..=IB_EXPORT_CFG_VERSION_V8).contains(&cfg.version) {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        let _hostname = self.text()?;
        let _table = self.text()?;
        cfg.autoinc = mach_read_from_8(self.bytes(8)?, 0);
        cfg.page_size = self.n()?;
        cfg.flags = self.n()?;
        let n_cols = self.n()?;
        if cfg.version >= IB_EXPORT_CFG_VERSION_V5 {
            self.n()?;
        }
        if cfg.version >= IB_EXPORT_CFG_VERSION_V7 {
            for count in &mut cfg.counts {
                *count = self.n()?;
            }
        }
        if cfg.version >= IB_EXPORT_CFG_VERSION_V2 {
            cfg.space_flags = self.n()?;
        }
        if cfg.version >= IB_EXPORT_CFG_VERSION_V6 {
            cfg.compression = self.bytes(1)?[0];
        }
        for _ in 0..n_cols {
            let col = self.column(cfg.version)?;
            cfg.cols.push(col);
        }
        for _ in 0..self.n()? {
            let id = mach_read_from_8(self.bytes(8)?, 0);
            let mut n = [0; 8];
            for v in &mut n {
                *v = self.n()?;
            }
            let mut index = row_index_t {
                id,
                page_no: n[1],
                n_nullable: n[6],
                name: self.text()?,
                fields: Vec::new(),
            };
            for _ in 0..n[7] {
                let (prefix, fixed) = (self.n()?, self.n()?);
                let is_ascending = cfg.version < IB_EXPORT_CFG_VERSION_V4 || self.n()? != 0;
                index.fields.push((self.text()?, prefix, fixed, is_ascending));
            }
            cfg.indexes.push(index);
        }
        Ok(cfg)
    }

    /// `row_import_read_columns`
    fn column(&mut self, version: u32) -> DbResult<cfg_col_t> {
        let mut col = cfg_col_t {
            prtype: self.n()?,
            mtype: self.n()?,
            len: self.n()?,
            mbminmaxlen: self.n()?,
            ..Default::default()
        };
        self.n()?;
        (col.ord_part, col.max_prefix, col.name) = (self.n()?, self.n()?, self.text()?);
        if version >= IB_EXPORT_CFG_VERSION_V7 {
            let (_added, dropped) = (self.bytes(2)?, self.bytes(2)?);
            col.is_dropped = mach_read_from_2(dropped, 0) as row_version_t != INVALID_ROW_VERSION;
            self.n()?;
        }
        if version >= IB_EXPORT_CFG_VERSION_V3 && col.is_dropped {
            // `row_import_read_dropped_col_metadata`
            let fixed = self.bytes(22)?;
            // `enum_column_types::ENUM`, `SET`
            if matches!(mach_read_from_4(fixed, 6), 20 | 21) {
                for _ in 0..self.n()? {
                    self.text()?;
                }
            }
        }
        if version >= IB_EXPORT_CFG_VERSION_V5 && self.bytes(1)?[0] != 0 && self.bytes(1)?[0] == 0 {
            let n = self.n()? as usize;
            self.bytes(n)?;
        }
        Ok(col)
    }
}

/// `dict_tf_to_row_format_string`
fn row_format_string(flags: u32) -> &'static str {
    match (flags & DICT_TF_COMPACT, flags >> DICT_TF_POS_ATOMIC_BLOBS & 1) {
        (0, _) => "ROW_TYPE_REDUNDANT",
        (_, 0) => "ROW_TYPE_COMPACT",
        _ if flags >> DICT_TF_POS_ZIP_SSIZE & 15 != 0 => "ROW_TYPE_COMPRESSED",
        _ => "ROW_TYPE_DYNAMIC",
    }
}

fn location_mismatch(source: bool, target: bool) -> String {
    format!(
        "Table location flags do not match. The source table {} a DATA DIRECTORY but the destination table {}.",
        if source { "uses" } else { "does not use" },
        if target { "does" } else { "does not" }
    )
}

impl row_import {
    /// `match_index_columns`
    fn match_index_columns(&self, index: &dict_index_t, out: &mut Messages) -> bool {
        let Some(cfg) = self.indexes.iter().find(|i| i.name == index.name) else {
            out.push(format!("Index {} not found in tablespace meta-data file.", index.name));
            return false;
        };
        if cfg.fields.len() != index.n_fields {
            out.push(format!(
                "Index field count {} doesn't match tablespace metadata file value {}",
                index.n_fields,
                cfg.fields.len()
            ));
            return false;
        }
        if cfg.n_nullable as usize != index.n_nullable {
            out.push(format!(
                "Index {}'s nullability of {} doesn't match tablespace metadata file value of {}",
                index.name, index.n_nullable, cfg.n_nullable
            ));
            return false;
        }
        let before = out.len();
        for (i, (field, (name, prefix, fixed, is_ascending))) in index.fields.iter().zip(&cfg.fields).enumerate() {
            let own = &field.col.name;
            if **own != **name {
                out.push(format!(
                    "Index field name {own} doesn't match tablespace metadata field name {name} for field position {i}"
                ));
            }
            for (what, ours, theirs) in [
                ("prefix", field.prefix_len, *prefix),
                ("fixed", field.fixed_len, *fixed),
            ] {
                if ours != theirs {
                    out.push(format!(
                        "Index {} field {own} {what} len {ours} doesn't match metadata file value {theirs}",
                        index.name
                    ));
                }
            }
            if *is_ascending != field.is_ascending {
                let word = |asc| if asc { "ascending" } else { "descending" };
                out.push(format!(
                    "Index {} field {own} is {} which does not match metadata file which is {}",
                    index.name,
                    word(field.is_ascending),
                    word(*is_ascending)
                ));
            }
        }
        out.len() == before
    }

    /// `match_table_columns`
    fn match_table_columns(&self, table: &dict_table_t, out: &mut Messages) -> bool {
        let before = out.len();
        let has_versions = self.version >= IB_EXPORT_CFG_VERSION_V7 && self.counts[4] > 0;
        if self.version >= IB_EXPORT_CFG_VERSION_V7 && table.current_row_version > 0 {
            let counts = [table.initial_col_count, table.current_col_count, table.total_col_count];
            let wrong = match () {
                () if !has_versions => {
                    "The .cfg file indicates no INSTANT column in the source table whereas the metadata in data dictionary says there \
                     are instant columns in the target table"
                }
                () if u32::from(table.current_row_version) != self.counts[4] => {
                    "Table has instant column but current row version didn't match."
                }
                () if counts.iter().zip(&self.counts).any(|(a, b)| *a as u32 != *b) => {
                    "Table has instant column but column counts didn't match."
                }
                () => "",
            };
            if !wrong.is_empty() {
                out.push(wrong.into());
                return false;
            }
        }
        for (i, col) in table.cols[..table.n_cols].iter().enumerate() {
            let name = &col.name;
            let Some(at) = self.cols.iter().position(|c| *c.name == **name) else {
                out.push(format!("Column {name} not found in tablespace."));
                continue;
            };
            if at != i {
                out.push(format!(
                    "Column {name} ordinal value mismatch, it's at {i} in the table and {at} in the tablespace meta-data file"
                ));
                continue;
            }
            let c = &self.cols[at];
            for (differs, what) in [
                (c.prtype != col.typ.prtype, "precise type"),
                (c.mtype != u32::from(col.typ.mtype), "main type"),
                (c.len != col.typ.len, "length"),
                (c.mbminmaxlen != mbminmaxlen(&col.typ), "multi-byte len"),
                (c.ord_part != u32::from(col.ord_part), "ordering"),
                (c.max_prefix != col.max_prefix, "max prefix"),
            ] {
                if differs {
                    out.push(format!("Column {name} {what} mismatch."));
                }
            }
        }
        out.len() == before
    }

    /// `match_schema`
    fn match_schema(&self, table: &dict_table_t, out: &mut Messages) -> bool {
        let n_dropped = self.cols.iter().filter(|c| c.is_dropped).count();
        let has_data_dir = |flags: u32| flags >> DICT_TF_POS_DATA_DIR & 1 != 0;
        let has_sdi = self.indexes.iter().any(|i| i.id == DICT_SDI_INDEX_ID);
        if self.flags != table.flags {
            let (ours, theirs) = (row_format_string(table.flags), row_format_string(self.flags));
            out.push(if ours != theirs {
                format!("Table flags don't match, server table has {ours} and the meta-data file has {theirs}")
            } else if has_data_dir(self.flags) != has_data_dir(table.flags) {
                location_mismatch(has_data_dir(self.flags), has_data_dir(table.flags))
            } else {
                "Table flags don't match".into()
            });
            return false;
        }
        if table.n_cols != self.cols.len() - n_dropped {
            out.push(format!(
                "Number of columns don't match, table has {} columns but the tablespace meta-data file has {} columns",
                table.n_cols,
                self.cols.len() - n_dropped
            ));
            return false;
        }
        if table.indexes.len() + usize::from(has_sdi) != self.indexes.len() {
            out.push(format!(
                "Number of indexes don't match, table has {} indexes but the tablespace meta-data file has {} indexes",
                table.indexes.len(),
                self.indexes.len()
            ));
            return false;
        }
        if self.compression != 0 {
            out.push("Compression option does not match".into());
            return false;
        }
        if !self.match_table_columns(table, out) {
            return false;
        }
        let before = out.len();
        for index in &table.indexes {
            self.match_index_columns(index, out);
        }
        out.len() == before
    }
}

/// The file that is imported, with one page of it in memory
struct Pages<'a> {
    file: File,
    size: page_no_t,
    page: Vec<u8>,
    path: &'a str,
}

impl Pages<'_> {
    fn open(path: &str) -> DbResult<Pages<'_>> {
        let file = OpenOptions::new().read(true).write(true).open(fil_system().path(path));
        let file = file.map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => dberr_t::DB_TABLESPACE_NOT_FOUND,
            _ => os_file_error(&e),
        })?;
        let len = file.metadata().map_err(|e| os_file_error(&e))?.len();
        let size = srv_page_size();
        Ok(Pages {
            file,
            size: (len / size as u64) as page_no_t,
            page: vec![0; size],
            path,
        })
    }

    /// `PageConverter::validate`: false for a page that nobody has used.
    fn read(&mut self, no: page_no_t) -> DbResult<bool> {
        let at = u64::from(no) * self.page.len() as u64;
        self.file
            .read_exact_at(&mut self.page, at)
            .map_err(|e| os_file_error(&e))?;
        if self.page.iter().all(|b| *b == 0) {
            return Ok(false);
        }
        if buf_page_is_corrupted(&self.page, srv_checksum_algorithm_t::CRC32) || page_get_page_no(&self.page) != no {
            return Err(dberr_t::DB_CORRUPTION);
        }
        Ok(true)
    }

    fn write(&mut self, no: page_no_t, lsn: lsn_t) -> DbResult<()> {
        buf_flush_init_for_writing(&mut self.page, lsn, srv_checksum_algorithm_t::CRC32, false);
        let at = u64::from(no) * self.page.len() as u64;
        self.file.write_all_at(&self.page, at).map_err(|e| os_file_error(&e))
    }

    /// `FetchIndexRootPages`, `build_row_import`, `set_root_by_heuristic`: the first page of every tree is its root, and the trees
    /// stand in the order of the indexes.
    fn find_roots(&mut self, table: &dict_table_t, out: &mut Messages) -> DbResult<row_import> {
        let mut cfg = row_import::default();
        let source = Datafile::open_read_only(&fil_system().path(self.path)).map_err(|e| os_file_error(&e))?;
        for no in 0..self.size {
            if !self.read(no)? {
                continue;
            }
            if no == 0 {
                cfg.space_flags = fsp_header_get_flags(&self.page);
                let data_dir = |flags| flags & FSP_FLAGS_MASK_DATA_DIR != 0;
                let ours = dict_tf_to_fsp_flags(table.flags);
                if data_dir(cfg.space_flags) != data_dir(ours) {
                    out.push(location_mismatch(data_dir(cfg.space_flags), data_dir(ours)));
                    return Err(dberr_t::DB_ERROR);
                }
                continue;
            }
            let is_tree = matches!(
                fil_page_get_type(&self.page),
                FIL_PAGE_INDEX | FIL_PAGE_RTREE | FIL_PAGE_SDI
            );
            let id = mach_read_from_8(&self.page, PAGE_HEADER + PAGE_INDEX_ID);
            let alone = mach_read_from_4(&self.page, FIL_PAGE_PREV) == FIL_NULL
                && mach_read_from_4(&self.page, FIL_PAGE_NEXT) == FIL_NULL;
            if !is_tree || !alone || cfg.indexes.iter().any(|i| i.id == id) {
                continue;
            }
            if fseg_page_is_free(&source, page_get_space_id(&self.page), no)? {
                continue;
            }
            cfg.indexes.push(row_index_t {
                id,
                page_no: no,
                ..Default::default()
            });
        }
        let trees = cfg.indexes.iter_mut().filter(|i| i.id != DICT_SDI_INDEX_ID);
        let mut n = 0;
        for (tree, index) in trees.zip(&table.indexes) {
            tree.name.clone_from(&index.name);
            n += 1;
        }
        match n == table.indexes.len() {
            true => Ok(cfg),
            false => Err(dberr_t::DB_CORRUPTION),
        }
    }
}

/// `PageConverter`
struct PageConverter<'a> {
    table: &'a dict_table_t,
    cfg: &'a row_import,
    trx_id: trx_id_t,
    offsets: Offsets,
    /// Records that are marked deleted are left: see [`purge_index`].
    has_deleted: bool,
}

impl PageConverter<'_> {
    /// `update_page`
    fn update_page(&mut self, page: &mut [u8]) -> DbResult<()> {
        let (space, trx_id) = (self.table.space, self.trx_id);
        mach_write_to_4(page, FIL_PAGE_SPACE_ID, space);
        match fil_page_get_type(page) {
            FIL_PAGE_TYPE_FSP_HDR => {
                mach_write_to_4(page, FSP_HEADER_OFFSET + FSP_SPACE_ID, space);
            }
            FIL_PAGE_INDEX | FIL_PAGE_RTREE => self.update_index_page(page)?,
            FIL_PAGE_TYPE_LOB_FIRST => {
                use crate::lob0lob::first_page::*;
                mach_write_to_6(page, OFFSET_TRX_ID, trx_id);
                mach_write_to_6(page, OFFSET_LAST_TRX_ID, trx_id);
                mach_write_to_4(page, OFFSET_LAST_UNDO_NO, 0);
                (0..NODE_COUNT).for_each(|i| self.import_entry(page, LOB_PAGE_DATA + i * index_entry::SIZE));
            }
            FIL_PAGE_TYPE_LOB_INDEX => {
                // `node_page_t::import`
                let (begin, end) = (FIL_PAGE_DATA + 1, page.len() - FIL_PAGE_DATA_END);
                let n = (end - begin) / index_entry::SIZE;
                (0..n).for_each(|i| self.import_entry(page, begin + i * index_entry::SIZE));
            }
            FIL_PAGE_TYPE_LOB_DATA => mach_write_to_6(page, data_page::OFFSET_TRX_ID, trx_id),
            _ => (),
        }
        Ok(())
    }

    fn import_entry(&self, page: &mut [u8], at: usize) {
        mach_write_to_6(page, at + index_entry::OFFSET_TRXID, self.trx_id);
        mach_write_to_6(page, at + index_entry::OFFSET_TRXID_MODIFIER, self.trx_id);
        mach_write_to_4(page, at + index_entry::OFFSET_TRX_UNDO_NO, 0);
        mach_write_to_4(page, at + index_entry::OFFSET_TRX_UNDO_NO_MODIFIER, 0);
    }

    /// `update_index_page`, `update_records`
    fn update_index_page(&mut self, page: &mut [u8]) -> DbResult<()> {
        let id = mach_read_from_8(page, PAGE_HEADER + PAGE_INDEX_ID);
        let Some(source) = self.cfg.indexes.iter().find(|i| i.id == id) else {
            // A page of an index that was dropped and is free again
            return Ok(());
        };
        let table = self.table;
        let index = table.indexes.iter().find(|i| i.name == source.name);
        let index = index.ok_or(dberr_t::DB_CORRUPTION)?;
        let mut none = mlog_t::none();
        btr_page_set_index_id(page, index.id, &mut none);
        if page_is_comp(page) != table.is_comp() {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let is_leaf = page_is_leaf(page);
        let max = if is_leaf && !index.is_clustered() {
            self.trx_id
        } else {
            0
        };
        page_set_max_trx_id(page, max, &mut none);
        if !is_leaf {
            return Ok(());
        }
        let comp = page_is_comp(page);
        let mut rec = page_rec_get_next(page, page_get_infimum_offset(page));
        let mut n = 0;
        while !page_rec_is_supremum(rec) {
            n += 1;
            if n > page_get_n_recs(page) {
                return Err(dberr_t::DB_CORRUPTION);
            }
            if index.is_clustered() {
                rec_get_offsets(page, rec, index, &mut self.offsets, ULINT_UNDEFINED);
                self.adjust_blob_refs(page, rec, index)?;
                // As if the rows had been inserted by the transaction that imports them
                let roll_ptr = trx_undo_build_roll_ptr(RollPtr {
                    is_insert: true,
                    undo_space_num: 0,
                    page_no: 0,
                    offset: 0,
                });
                row_upd_rec_sys_fields(page, rec, index, &self.offsets, self.trx_id, roll_ptr);
            }
            self.has_deleted |= rec_get_deleted_flag(page, rec, comp);
            rec = page_rec_get_next(page, rec);
        }
        Ok(())
    }

    /// `adjust_cluster_index_blob_ref`
    fn adjust_blob_refs(&self, page: &mut [u8], rec: usize, index: &dict_index_t) -> DbResult<()> {
        for i in 0..index.fields.len().min(self.offsets.n_fields()) {
            if !self.offsets.nth_extern(index, i) {
                continue;
            }
            let (at, len) = match rec_get_nth_field(page, rec, &self.offsets, index, i) {
                Some(v) => (v.as_ptr() as usize - page.as_ptr() as usize, v.len()),
                None => continue,
            };
            if len < BTR_EXTERN_FIELD_REF_SIZE {
                return Err(dberr_t::DB_CORRUPTION);
            }
            let r = at + len - BTR_EXTERN_FIELD_REF_SIZE;
            mach_write_to_4(page, r + BTR_EXTERN_SPACE_ID, self.table.space);
        }
        Ok(())
    }
}

/// `IndexPurge::garbage_collect`: records that were marked deleted in the other server go, since no transaction of this one will.
fn purge_index(index: &dict_index_t) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, true, index, BTR_MODIFY_LEAF)?;
    loop {
        if !pcur.move_to_next_user_rec(&mut mtr, index)? {
            return Ok(());
        }
        if !rec_get_deleted_flag(mtr.page(pcur.block()), pcur.rec(), index.table.is_comp()) {
            continue;
        }
        // `purge_pessimistic_delete`
        pcur.store_position(&mtr, index);
        mtr.restart();
        if pcur.restore_position(&mut mtr, index, BTR_MODIFY_TREE)? {
            btr_cur_pessimistic_delete(&mut mtr, false, index, &mut pcur.btr_cur, 0, true)?;
        }
        mtr.restart();
        pcur.restore_position(&mut mtr, index, BTR_MODIFY_LEAF)?;
        if pcur.is_on_user_rec() && pcur.rel_pos != BTR_PCUR_AFTER {
            // The record after the one that went has not been looked at.
            pcur.move_to_prev(&mut mtr, index)?;
        }
    }
}

/// `row_import_for_mysql`: the file at `path` becomes that of the table, whose indexes have no trees yet. `row_id_used`: the table has
/// a hidden number for each row. Returns what the dictionary has to know; `cfg_missing` whether there was no file `.cfg`.
pub fn row_import_for_mysql(
    table: &dict_table_t,
    path: &str,
    cfg_missing: &mut bool,
    converts: &mut bool,
    out: &mut Messages,
) -> DbResult<imported_t> {
    let cfg_file = std::fs::read(fil_system().path(&cfg_path(path)));
    let mut pages = None;
    let cfg = match cfg_file {
        Ok(bytes) => {
            let cfg = CfgReader(&bytes).cfg()?;
            if cfg.page_size as usize != srv_page_size() {
                out.push(format!(
                    "Tablespace to be imported has a different page size than this server. Server page size is {}, whereas tablespace \
                     page size is {}",
                    srv_page_size(),
                    cfg.page_size
                ));
                return Err(dberr_t::DB_ERROR);
            }
            if !cfg.match_schema(table, out) {
                return Err(dberr_t::DB_ERROR);
            }
            if cfg.version >= IB_EXPORT_CFG_VERSION_V7 && cfg.counts[4] != u32::from(table.current_row_version) {
                // shortcut: a source with row versions needs a table with the same ones; `add_instant_dropped_columns` when wanted.
                return Err(dberr_t::DB_UNSUPPORTED);
            }
            cfg
        }
        Err(_) => {
            *cfg_missing = true;
            pages.insert(Pages::open(path)?).find_roots(table, out)?
        }
    };
    *converts = true;
    let mut pages = pages.map_or_else(|| Pages::open(path), Ok)?;
    let (trx_id, lsn) = (trx_sys().next_trx_id(), log_sys().get_lsn());
    let mut converter = PageConverter {
        table,
        cfg: &cfg,
        trx_id: 0,
        offsets: Offsets::new(),
        has_deleted: false,
    };
    converter.trx_id = trx_id.saturating_sub(1);
    // `fil_tablespace_iterate`
    for no in 0..pages.size {
        if pages.read(no)? {
            converter.update_page(&mut pages.page)?;
            pages.write(no, lsn)?;
        }
    }
    let has_deleted = converter.has_deleted;
    pages.file.sync_all().map_err(|e| os_file_error(&e))?;
    drop(pages);
    fil_ibd_open(table.space, &fil_path_to_space_name(path), path)?;
    let mut roots = Vec::with_capacity(table.indexes.len());
    for index in &table.indexes {
        let source = cfg.indexes.iter().find(|i| i.name == index.name);
        roots.push((index.id, source.ok_or(dberr_t::DB_CORRUPTION)?.page_no));
    }
    // `btr_root_adjust_on_import`
    for (id, page_no) in &roots {
        let found = (&buf_pool()).with_page(page_id_t::new(table.space, *page_no), |p| {
            matches!(fil_page_get_type(p), FIL_PAGE_INDEX | FIL_PAGE_RTREE)
                && mach_read_from_8(p, PAGE_HEADER + PAGE_INDEX_ID) == *id
        })?;
        if !found {
            return Err(dberr_t::DB_CORRUPTION);
        }
    }
    if has_deleted {
        let rooted = with_roots(table, &roots);
        rooted.indexes.iter().try_for_each(|i| purge_index(i))?;
    }
    Ok(imported_t {
        autoinc: cfg.autoinc,
        roots,
    })
}

/// The table with the trees that the file has
fn with_roots(table: &dict_table_t, roots: &[(index_id_t, page_no_t)]) -> dict_table_t {
    let mut table = table.clone();
    let mut clust: Option<Arc<dict_index_t>> = None;
    for index in &mut table.indexes {
        let mut new = dict_index_t::clone(index);
        new.page = roots.iter().find(|r| r.0 == index.id).map_or(FIL_NULL, |r| r.1);
        if new.clust.is_some() {
            new.clust.clone_from(&clust);
        }
        *index = Arc::new(new);
        clust.get_or_insert_with(|| index.clone());
    }
    table
}

/// `row_import_set_sys_max_row_id`: a table without a key of its own has the numbers of another server.
pub fn row_import_set_sys_max_row_id(table: &dict_table_t) -> DbResult<()> {
    let index = table.first_index();
    if index.is_unique() {
        return Ok(());
    }
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, false, index, BTR_SEARCH_LEAF)?;
    if pcur.move_to_prev_user_rec(&mut mtr, index)? {
        let mut offsets = Offsets::new();
        let (page, rec) = (mtr.page(pcur.block()), pcur.rec());
        rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
        if let Some(v) = rec_get_nth_field(page, rec, &offsets, index, 0) {
            crate::dict0boot::dict_sys_row_id_used(mach_read_from_6(v, 0));
        }
    }
    Ok(())
}
