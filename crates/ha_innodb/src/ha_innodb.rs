// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc, storage/innobase/handler/ha_innodb.h.

//! `ha_innobase`: one opening of a table.

use crate::create_info::{KBS_MAX, is_shared_tablespace};
use crate::hton::*;
use crate::intrinsic;
use dd::Table as DdTable;
use error_log::{ERROR_LEVEL, log_err};
use errors::{
    ER_CANT_GET_STAT, ER_IB_MSG_978, ER_IB_MSG_985, ER_INNODB_READ_ONLY, ER_LOG_PRINTF_MSG, ER_NOT_KEYFILE,
    ER_READ_ONLY_MODE, HaError,
};
use gis::Mbr;
use gis::rtree_support::write_mbr;
use handler::*;
use innodb::btr0btr::btr_validate_index;
use innodb::btr0cur::btr_estimate_n_rows_in_range;
use innodb::data0data::*;
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::dict_index_calc_min_rec_len;
use innodb::dict0mem::*;
use innodb::dict0persist::dict_table_autoinc_loaded;
use innodb::dict0stats::*;
use innodb::fil0fil::fil_space_acquire;
use innodb::fsp0fsp::fsp_get_available_space_in_free_extents;
use innodb::fsp0types::DICT_SPACE_ID;
use innodb::fts0fts::*;
use innodb::fts0opt::fts_optimize_table;
use innodb::fts0que::*;
use innodb::fts0sql::fts_read_doc_id;
use innodb::gis0rtree::rtr_estimate_n_rows_in_range;
use innodb::lob0lob::btr_copy_externally_stored_field;
use innodb::lock0lock::*;
use innodb::page0cur::*;
use innodb::page0page::page_get_free_space_of_empty;
use innodb::rem0rec::*;
use innodb::row0ins::*;
use innodb::row0mysql::*;
use innodb::row0row::{row_compute_v_cols, row_init};
use innodb::row0sel::*;
use innodb::row0upd::*;
use innodb::srv0srv::*;
use innodb::trx0trx::*;
use session::{GLOBAL, KilledState, Reported, Severity, Sqlcom, Thd};
use std::any::Any;
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use strings::CharsetInfo;

/// `mysql_row_templ_t`: a column of the server's row and where it is in a record
#[derive(Clone, Copy)]
pub(crate) struct Column {
    /// Number of the field in the share, and of the column in InnoDB's table, where virtual ones are counted by themselves
    pub(crate) field: usize,
    pub(crate) col: usize,
    pub(crate) templ: mysql_row_templ_t,
    pub(crate) blob: usize,
    /// A virtual column has none.
    clust_pos: Option<usize>,
    /// In the index that is read
    index_pos: Option<usize>,
    /// `icp_rec_field_no`: there, too, but the index may have the beginning of the value only.
    icp_pos: Option<usize>,
}

/// `calculate_delete_length_stat`: the free space in the file of the table
fn calculate_delete_length_stat(table: &dict_table_t, thd: &mut Thd) -> u64 {
    if let Ok(space) = fil_space_acquire(table.space) {
        return fsp_get_available_space_in_free_extents(&space) * 1024;
    }
    // `ut_get_name`
    let name = format!("`{}`", table.name.replacen('/', "`.`", 1));
    let text = format!(
        "InnoDB: Trying to get the free space for table {name} but its tablespace has been discarded or the .ibd file is \
         missing. Setting the free space to zero. (errno: 0 - Success)"
    );
    thd.push_warning_text(Severity::Warning, ER_CANT_GET_STAT, text.into_bytes());
    0
}

pub struct HaInnobase {
    share: Option<Arc<TableShare>>,
    table: Option<Arc<dict_table_t>>,
    /// All columns that InnoDB stores
    columns: Vec<Column>,
    /// The virtual ones that an index has
    v_columns: Vec<Column>,
    /// Those that the statement reads
    template: Vec<Column>,
    /// Whether `template` is right for the index and the column sets of the statement
    built: bool,
    /// The clustered index is `GEN_CLUST_INDEX`: rows are found by `DB_ROW_ID`.
    pub(crate) clust_index_was_generated: bool,
    /// The index of InnoDB for each key of the server
    key_map: Vec<usize>,
    prebuilt: row_prebuilt_t,
    ins: ins_node_t,
    upd: upd_node_t,
    old_row: dtuple_t,
    pub(crate) row_id: [u8; DATA_ROW_ID_LEN],
    trx: Option<Arc<trx_shared_t>>,
    /// `trx_t::allow_semi_consistent`
    allow_semi_consistent: bool,
    /// `m_stored_select_lock_type`: what `store_lock` was told
    stored_select_lock_type: u32,
    last_match_mode: row_sel_match_mode_t,
    start_of_scan: bool,
    stats: HaStatistics,
    errkey: Option<u32>,
    allow_duplicates: bool,
    autoinc_last_value: u64,
}

/// The system variables that the statistics go by
fn use_stats_variables() {
    srv_stats_persistent.store(GLOBAL.innodb_stats_persistent.get(), Relaxed);
    srv_stats_include_delete_marked.store(GLOBAL.innodb_stats_include_delete_marked.get(), Relaxed);
    srv_stats_auto_recalc.store(GLOBAL.innodb_stats_auto_recalc.get(), Relaxed);
    srv_stats_persistent_sample_pages.store(GLOBAL.innodb_stats_persistent_sample_pages.get(), Relaxed);
    srv_stats_transient_sample_pages.store(GLOBAL.innodb_stats_transient_sample_pages.get(), Relaxed);
}

impl Default for HaInnobase {
    fn default() -> Self {
        HaInnobase {
            share: None,
            table: None,
            columns: Vec::new(),
            v_columns: Vec::new(),
            template: Vec::new(),
            built: false,
            clust_index_was_generated: false,
            key_map: Vec::new(),
            prebuilt: row_prebuilt_t::default(),
            ins: ins_node_t::default(),
            upd: upd_node_t::default(),
            old_row: dtuple_t::default(),
            row_id: [0; DATA_ROW_ID_LEN],
            trx: None,
            allow_semi_consistent: false,
            stored_select_lock_type: LOCK_NONE,
            last_match_mode: ROW_SEL_ANY,
            start_of_scan: false,
            stats: HaStatistics::default(),
            errkey: None,
            allow_duplicates: false,
            autoinc_last_value: 0,
        }
    }
}

/// `ib_warn_row_too_big`. `flags` are those of the table.
pub(crate) fn row_too_big(flags: u32) -> String {
    let prefix = flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 == 0;
    let page_size = innodb::univ::srv_page_size();
    let most = if page_size == 0x10000 {
        REC_MAX_DATA_SIZE - 1
    } else {
        page_get_free_space_of_empty(page_size, flags & DICT_TF_COMPACT != 0) / 2
    };
    let (how, bytes) = if prefix {
        ("or using ROW_FORMAT=DYNAMIC or ROW_FORMAT=COMPRESSED ", 768)
    } else {
        ("", 0)
    };
    format!(
        "Row size too large (> {most}). Changing some columns to TEXT or BLOB {how}may help. In current row format, \
         BLOB prefix of {bytes} bytes is stored inline."
    )
}

/// `convert_error_code_to_mysql`, where there is no session to tell more
pub(crate) fn convert_error(e: dberr_t) -> HaError {
    use dberr_t::*;
    match e {
        DB_FOREIGN_EXCEED_MAX_CASCADE => HaError::FK_DEPTH_EXCEEDED,
        DB_CANT_CREATE_GEOMETRY_OBJECT => HaError::NULL_IN_SPATIAL,
        DB_DUPLICATE_KEY => HaError::FOUND_DUPP_KEY,
        DB_READ_ONLY if srv_force_recovery() > 0 => HaError::INNODB_FORCED_RECOVERY,
        DB_READ_ONLY => HaError::TABLE_READONLY,
        DB_FOREIGN_DUPLICATE_KEY => HaError::FOREIGN_DUPLICATE_KEY,
        DB_MISSING_HISTORY => HaError::TABLE_DEF_CHANGED,
        DB_RECORD_NOT_FOUND => HaError::NO_ACTIVE_RECORD,
        DB_FORCED_ABORT | DB_DEADLOCK => HaError::LOCK_DEADLOCK,
        DB_LOCK_WAIT_TIMEOUT => HaError::LOCK_WAIT_TIMEOUT,
        DB_NO_REFERENCED_ROW => HaError::NO_REFERENCED_ROW,
        DB_ROW_IS_REFERENCED | DB_CANNOT_DROP_CONSTRAINT => HaError::ROW_IS_REFERENCED,
        DB_NO_FK_ON_S_BASE_COL | DB_CANNOT_ADD_CONSTRAINT | DB_CHILD_NO_INDEX | DB_PARENT_NO_INDEX => {
            HaError::CANNOT_ADD_FOREIGN
        }
        DB_CORRUPTION => HaError::CRASHED,
        DB_OUT_OF_FILE_SPACE => HaError::RECORD_FILE_FULL,
        DB_OUT_OF_DISK_SPACE => HaError::DISK_FULL_NOWAIT,
        DB_TEMP_FILE_WRITE_FAIL => HaError::TEMP_FILE_WRITE_FAILURE,
        DB_TABLE_IN_FK_CHECK => HaError::TABLE_IN_FK_CHECK,
        DB_TABLE_IS_BEING_USED => HaError::WRONG_COMMAND,
        DB_TABLE_NOT_FOUND => HaError::NO_SUCH_TABLE,
        DB_TABLESPACE_NOT_FOUND | DB_TABLESPACE_DELETED => HaError::TABLESPACE_MISSING,
        DB_TOO_BIG_RECORD => HaError::TOO_BIG_ROW,
        DB_TOO_BIG_INDEX_COL => HaError::INDEX_COL_TOO_LONG,
        DB_NO_SAVEPOINT => HaError::NO_SAVEPOINT,
        DB_LOCK_TABLE_FULL => HaError::LOCK_TABLE_FULL,
        DB_FTS_INVALID_DOCID => HaError::FTS_INVALID_DOCID,
        DB_FTS_EXCEED_RESULT_CACHE_LIMIT => HaError::FTS_EXCEED_RESULT_CACHE_LIMIT,
        DB_TOO_MANY_CONCURRENT_TRXS => HaError::TOO_MANY_CONCURRENT_TRXS,
        DB_UNSUPPORTED | DB_IO_NO_PUNCH_HOLE | DB_IO_NO_PUNCH_HOLE_FS | DB_IO_NO_PUNCH_HOLE_TABLESPACE => {
            HaError::UNSUPPORTED
        }
        DB_INDEX_CORRUPT => HaError::INDEX_CORRUPT,
        DB_UNDO_RECORD_TOO_BIG => HaError::UNDO_REC_TOO_BIG,
        DB_OUT_OF_MEMORY => HaError::OUT_OF_MEM,
        DB_TABLESPACE_EXISTS => HaError::TABLESPACE_EXISTS,
        DB_IDENTIFIER_TOO_LONG | DB_BTREE_LEVEL_LIMIT_EXCEEDED => HaError::INTERNAL_ERROR,
        DB_TOO_LONG_PATH => HaError::TOO_LONG_PATH,
        DB_TABLE_CORRUPT => HaError::TABLE_CORRUPT,
        DB_FTS_TOO_MANY_WORDS_IN_PHRASE => HaError::FTS_TOO_MANY_WORDS_IN_PHRASE,
        DB_WRONG_FILE_NAME => HaError::WRONG_FILE_NAME,
        DB_COMPUTE_VALUE_FAILED => HaError::COMPUTE_FAILED,
        DB_LOCK_NOWAIT => HaError::NO_WAIT_LOCK,
        DB_NO_SESSION_TEMP => HaError::NO_SESSION_TEMP,
        DB_FTS_TOO_MANY_NESTED_EXP => HaError::FTS_TOO_MANY_NESTED_EXP,
        _ => HaError::GENERIC,
    }
}

/// `convert_error_code_to_mysql`. `flags` are those of the table.
pub(crate) fn convert_error_code_to_mysql(e: dberr_t, flags: u32, thd: &mut Thd) -> HaError {
    use dberr_t::*;
    match e {
        // `thd_set_kill_status`
        DB_INTERRUPTED => drop(thd.check_killed()),
        DB_FORCED_ABORT | DB_DEADLOCK | DB_LOCK_TABLE_FULL => mark_transaction_to_rollback(thd, true),
        DB_LOCK_WAIT_TIMEOUT => mark_transaction_to_rollback(thd, row_rollback_on_timeout.load(Relaxed)),
        DB_LOCK_NOWAIT => _ = thd.my_error(errors::ER_LOCK_NOWAIT, &[]),
        DB_TOO_BIG_INDEX_COL => {
            let most: u32 = if flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 != 0 {
                3072
            } else {
                767
            };
            _ = thd.my_error(errors::ER_INDEX_COLUMN_TOO_LONG, &[most.into()]);
        }
        DB_TOO_BIG_RECORD => _ = thd.my_message(errors::ER_TOO_BIG_ROWSIZE, row_too_big(flags).into_bytes()),
        _ => (),
    }
    convert_error(e)
}

/// Where rows that are read go: the server's record
struct ToRecord<'a, 'c> {
    thd: &'a mut Thd,
    buf: &'a mut Record,
    template: &'a [Column],
    defaults: &'a [u8],
    row_id: &'a mut [u8; DATA_ROW_ID_LEN],
    /// Of a table with FULLTEXT indexes: the column with the number of the document, and that of the row
    doc_col: Option<usize>,
    fts_doc_id: u64,
    /// The columns of the index, and the condition on them
    cond: Option<&'a mut (dyn FnMut(&mut Thd, &Record) -> Result<IcpResult, session::Reported> + 'c)>,
    end_range: Option<(&'a EndRange, &'a Arc<TableShare>, &'a Key)>,
    blob: Vec<u8>,
}

impl ToRecord<'_, '_> {
    /// `row_sel_store_mysql_field`
    fn put(
        &mut self,
        c: &Column,
        pos: usize,
        index: &dict_index_t,
        p: &[u8],
        rec: usize,
        offsets: &Offsets,
    ) -> DbResult<()> {
        let (t, buf) = (&c.templ, &mut *self.buf);
        let at = t.mysql_col_offset..t.mysql_col_offset + t.mysql_col_len;
        let Some(mut v) = rec_get_nth_field(p, rec, offsets, index, pos) else {
            // The server takes the value of a field that is NULL to be the default.
            buf.buf[t.mysql_null_byte_offset] |= t.mysql_null_bit_mask;
            buf.buf[at.clone()].copy_from_slice(&self.defaults[at]);
            return Ok(());
        };
        if t.mysql_null_bit_mask != 0 {
            buf.buf[t.mysql_null_byte_offset] &= !t.mysql_null_bit_mask;
        }
        if offsets.nth_extern(index, pos) {
            self.blob.clear();
            btr_copy_externally_stored_field(&innodb::buf0buf::buf_pool(), v, &mut self.blob)?;
            v = &self.blob;
        }
        if !row_sel_field_store_in_mysql_format(&mut buf.buf[at], t, v) {
            buf.blobs[c.blob].clear();
            buf.blobs[c.blob].extend_from_slice(v);
        }
        Ok(())
    }
}

impl RowSink for ToRecord<'_, '_> {
    /// `row_search_idx_cond_check`
    fn check_cond(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<icp_result> {
        for c in self.template {
            if let Some(pos) = c.icp_pos {
                self.put(c, pos, index, p, rec, offsets)?;
            }
        }
        // `innobase_index_cond`
        if let Some((end, share, key)) = self.end_range {
            let c = end.compare(self.thd.variables.sql_mode, self.buf, share, key);
            if (if end.descending { c.reverse() } else { c }).is_gt() {
                return Ok(ICP_OUT_OF_RANGE);
            }
        }
        let Some(cond) = &mut self.cond else {
            return Ok(ICP_MATCH);
        };
        match cond(self.thd, self.buf) {
            Ok(IcpResult::Match) => Ok(ICP_MATCH),
            Ok(IcpResult::NoMatch) => Ok(ICP_NO_MATCH),
            Ok(IcpResult::OutOfRange) => Ok(ICP_OUT_OF_RANGE),
            Err(_) => Err(dberr_t::DB_ERROR),
        }
    }

    /// `row_sel_store_mysql_rec`
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()> {
        for c in self.template {
            let pos = if index.is_clustered() { c.clust_pos } else { c.index_pos };
            if let Some(pos) = pos {
                self.put(c, pos, index, p, rec, offsets)?;
            }
        }
        if !index.clust_index().is_unique() {
            let row_id = index.table.sys_col_no(DATA_ROW_ID);
            if let Some(pos) = index.get_col_pos(row_id, false, false)
                && let Some(v) = rec_get_nth_field(p, rec, offsets, index, pos)
            {
                self.row_id.copy_from_slice(v);
            }
        }
        // `fts_get_doc_id_from_rec`
        if let Some(pos) = self.doc_col.and_then(|c| index.get_col_pos(c, false, false)) {
            self.fts_doc_id = rec_get_nth_field(p, rec, offsets, index, pos).map_or(0, fts_read_doc_id);
        }
        Ok(())
    }
}

/// `ib_senderrf` of a statement that the server cannot do in read-only mode
pub(crate) fn warn_read_only_mode(thd: &mut Thd) {
    thd.push_warning_text(
        Severity::Warning,
        ER_READ_ONLY_MODE,
        "InnoDB: Running in read-only mode".into(),
    );
}

/// What `store_lock` and `external_lock` warn of; `locks_writing` tells them apart where a CREATE TABLE only reads.
pub(crate) fn changes_in_read_only_mode(thd: &Thd, locks_writing: bool) -> bool {
    use Sqlcom::*;
    srv_read_only_mode()
        && match thd.sql_command {
            Update | Insert | Replace | DropTable | AlterTable | Optimize | CreateIndex | DropIndex | Delete => true,
            CreateTable => locks_writing,
            _ => false,
        }
}

/// The check of `external_lock`
pub(crate) fn refuse_in_read_only_mode(thd: &mut Thd, lock: ExternalLock) -> HaResult<()> {
    if !changes_in_read_only_mode(thd, lock == ExternalLock::Write) {
        return Ok(());
    }
    if thd.sql_command != Sqlcom::CreateTable {
        warn_read_only_mode(thd);
        return Err(HaError::TABLE_READONLY);
    }
    let text = "InnoDB: InnoDB is in read only mode.";
    thd.push_warning_text(Severity::Warning, ER_INNODB_READ_ONLY, text.into());
    Err(HaError::INNODB_READ_ONLY)
}

/// `convert_search_mode_to_innobase`
fn convert_search_mode(flag: RkeyFunction) -> Option<page_cur_mode_t> {
    use RkeyFunction::*;
    match flag {
        ReadKeyExact | ReadKeyOrNext | ReadPrefix => Some(PAGE_CUR_GE),
        ReadKeyOrPrev | ReadPrefixLast | ReadPrefixLastOrPrev => Some(PAGE_CUR_LE),
        ReadAfterKey => Some(PAGE_CUR_G),
        ReadBeforeKey => Some(PAGE_CUR_L),
        MbrContain => Some(PAGE_CUR_CONTAIN),
        MbrIntersect => Some(PAGE_CUR_INTERSECT),
        MbrWithin => Some(PAGE_CUR_WITHIN),
        MbrDisjoint => Some(PAGE_CUR_DISJOINT),
        MbrEqual => Some(PAGE_CUR_MBR_EQUAL),
        NearestNeighbor => None,
    }
}

/// `row_sel_convert_mysql_key_to_innobase`: a search key of the server for the first fields of an index
fn convert_key(tuple: &mut dtuple_t, index: &dict_index_t, mut key: &[u8]) {
    let comp = index.table.is_comp();
    tuple.reset(0);
    if index.is_spatial() {
        // The key is the rectangle alone.
        if !key.is_empty() {
            tuple.push(index.get_col(0).typ, Some(key));
        }
        return;
    }
    let mut i = 0;
    while !key.is_empty() && i < index.n_fields {
        let (f, typ) = (index.get_field(i), index.get_col(i).typ);
        tuple.push(typ, None);
        let null_byte = typ.is_nullable() as usize;
        let mut is_null = false;
        if null_byte == 1 {
            is_null = key[0] != 0;
            key = &key[1..];
        }
        let var = typ.prtype & DATA_MYSQL_TYPE_MASK == DATA_MYSQL_TRUE_VARCHAR && typ.mtype != DATA_INT;
        let large = DATA_LARGE_MTYPE(typ.mtype) || DATA_GEOMETRY_MTYPE(typ.mtype);
        let len = if f.prefix_len != 0 { f.prefix_len } else { typ.len } as usize;
        let field = &key[..key.len().min(len + if var || large { 2 } else { 0 })];
        key = &key[field.len()..];
        if !is_null {
            if large {
                let n = u16::from_le_bytes([field[0], field[1]]) as usize;
                tuple.set_field(i, Some(&field[2..2 + n.min(field.len() - 2)]));
            } else {
                row_mysql_store_col_in_innobase_format(tuple, i, false, field, None, comp);
            }
        }
        i += 1;
    }
}

/// What a scan of an index is asked for
struct Fetch {
    mode: page_cur_mode_t,
    match_mode: row_sel_match_mode_t,
    direction: row_sel_direction_t,
}

fn templ_of(f: &Field, typ: &dtype_t) -> mysql_row_templ_t {
    mysql_row_templ_t {
        mysql_col_offset: f.offset as usize,
        mysql_col_len: f.pack_length() as usize,
        mysql_null_byte_offset: f.null_offset as usize,
        mysql_null_bit_mask: f.null_bit,
        typ: typ.mtype,
        mysql_type: typ.prtype & DATA_MYSQL_TYPE_MASK,
        mysql_length_bytes: f.length_bytes(),
        mbminlen: typ.mbminlen,
        mbmaxlen: typ.mbmaxlen,
        is_unsigned: typ.prtype & DATA_UNSIGNED != 0,
        is_virtual: false,
    }
}

/// `row_sel_field_store_in_mysql_format` for field `n` of an entry of an index
pub(crate) fn store_entry_field(f: &Field, row: &mut Record, entry: &dtuple_t, n: usize) {
    let t = templ_of(f, &entry.fields[n].typ);
    let at = t.mysql_col_offset..t.mysql_col_offset + t.mysql_col_len;
    let Some(v) = entry.field(n) else {
        row.buf[t.mysql_null_byte_offset] |= t.mysql_null_bit_mask;
        return;
    };
    row.buf[t.mysql_null_byte_offset] &= !t.mysql_null_bit_mask;
    if !row_sel_field_store_in_mysql_format(&mut row.buf[at], &t, v) {
        let blob = &mut row.blobs[f.blob_index as usize];
        blob.clear();
        blob.extend_from_slice(v);
    }
}

impl HaInnobase {
    pub(crate) fn table(&self) -> HaResult<&Arc<dict_table_t>> {
        self.table.as_ref().ok_or(HaError::NO_SUCH_TABLE)
    }

    /// Another opening of an intrinsic table may have emptied it, which gave it new trees.
    fn follow_intrinsic(&mut self, cx: &mut HaContext) -> HaResult<()> {
        if self.table()?.is_intrinsic() {
            self.table = intrinsic::find(cx.thd, &cx.share.normalized_path);
        }
        Ok(())
    }

    /// All columns that InnoDB stores, for `build_template`
    pub(crate) fn describe_columns(share: &TableShare, table: &dict_table_t) -> HaResult<Vec<Column>> {
        let clust = table.first_index();
        let mut out: Vec<Column> = Self::describe_stored_columns(share, table).collect();
        if out.len() != share.fields.iter().filter(|f| f.stored_in_db()).count() {
            return Err(HaError::TABLE_DEF_CHANGED);
        }
        for c in &mut out {
            c.clust_pos = Some(clust.get_col_pos(c.col, false, false).ok_or(HaError::CRASHED)?);
        }
        Ok(out)
    }

    pub(crate) fn describe_stored_columns(share: &TableShare, table: &dict_table_def) -> impl Iterator<Item = Column> {
        let stored = share.fields.iter().enumerate().filter(|(_, f)| f.stored_in_db());
        let of = stored.zip(&table.cols[..table.n_user_cols()]).enumerate();
        of.map(|(col, ((field, f), c))| Column {
            field,
            col,
            templ: templ_of(f, &c.typ),
            blob: f.blob_index as usize,
            clust_pos: None,
            index_pos: None,
            icp_pos: None,
        })
    }

    /// The virtual columns that an index has
    pub(crate) fn describe_v_columns(share: &TableShare, table: &dict_table_def) -> Vec<Column> {
        let fields = share.fields.iter().enumerate().filter(|(_, f)| f.is_virtual_gcol());
        let all = fields.zip(&table.v_cols).enumerate().filter(|(_, (_, c))| c.ord_part);
        let column = |(col, ((field, f), c)): (usize, ((usize, &Field), &dict_col_t))| Column {
            field,
            col,
            templ: templ_of(f, &c.typ),
            blob: f.blob_index as usize,
            clust_pos: None,
            index_pos: None,
            icp_pos: None,
        };
        all.map(column).collect()
    }

    /// `build_template`: which columns to read, and whether the index has them all
    fn build_template(&mut self, cx: &HaContext) -> HaResult<()> {
        let table = self.table()?.clone();
        let index = &table.indexes[self.prebuilt.index];
        let whole_row = self.prebuilt.select_lock_type == LOCK_X;
        let in_key = |c: usize| index.fields[..index.n_uniq].iter().any(|f| f.col.ind as usize == c);
        self.template.clear();
        self.prebuilt.need_to_access_clustered = index.is_clustered() || index.is_spatial() || whole_row;
        for c in &self.columns {
            let wanted = cx.read_set.is_set(c.field as u32) || cx.write_set.is_set(c.field as u32);
            let index_pos = index.get_col_pos(c.col, false, false);
            let icp_pos = index_pos.or_else(|| index.get_col_pos(c.col, true, false));
            // `build_template_needs_field`: what only a virtual column is computed from is not wanted when the index has that.
            // A column of which the index has the beginning is read from the row.
            if cx.key_read && !whole_row && icp_pos.is_none() {
                continue;
            }
            // The columns of the index are wanted for its condition and for the end of the range.
            if !(whole_row || wanted || cx.index_cond.is_some() && in_key(c.col)) {
                continue;
            }
            self.prebuilt.need_to_access_clustered |= index_pos.is_none() && wanted;
            self.template.push(Column {
                index_pos,
                icp_pos,
                ..*c
            });
        }
        // The server computes a virtual column, unless it reads the index alone.
        for c in &self.v_columns {
            let index_pos = index.get_col_pos(c.col, false, true);
            if index_pos.is_some() {
                self.template.push(Column {
                    index_pos,
                    icp_pos: index_pos,
                    ..*c
                });
            }
        }
        self.built = true;
        Ok(())
    }

    /// What `write_row`, `update_row` and `delete_row` check first
    fn check_writable(&self, cx: &mut HaContext) -> HaResult<()> {
        if high_level_read_only() && !self.table()?.is_intrinsic() {
            warn_read_only_mode(cx.thd);
            return Err(HaError::TABLE_READONLY);
        }
        Ok(())
    }

    fn change_active_index(&mut self, index: usize) {
        self.prebuilt.index = index;
        self.prebuilt.clear_scan();
        self.built = false;
    }

    fn fetch(&mut self, cx: &mut HaContext, buf: &mut Record, f: Fetch) -> DbResult<()> {
        let active = cx.share.keys.get(cx.state.active_index as usize);
        if active.is_some_and(|k| k.flags & HA_FULLTEXT != 0) {
            return Err(dberr_t::DB_END_OF_INDEX);
        }
        if !self.built {
            self.build_template(cx).map_err(|_| dberr_t::DB_ERROR)?;
        }
        let table = self.table.clone().ok_or(dberr_t::DB_ERROR)?;
        self.prebuilt.idx_cond = cx.index_cond.is_some();
        let end_range = cx.state.end_range.as_ref().zip(active);
        let timeout = cx.thd.variables.innodb_lock_wait_timeout;
        thd_to_trx(cx.thd);
        let mut own = cx.thd.slot::<innodb_session_t>().trx.take().expect("just made");
        let trx = &mut *own;
        // `row_merge_is_index_usable`
        let made_by = table.indexes[self.prebuilt.index].state.trx_id.load(Relaxed);
        if trx
            .read_view
            .as_ref()
            .is_some_and(|v| made_by != 0 && !trx.sees(v, made_by))
        {
            cx.thd.slot::<innodb_session_t>().trx = Some(own);
            return Err(dberr_t::DB_MISSING_HISTORY);
        }
        trx.lock_wait_timeout = std::time::Duration::from_secs(timeout);
        let mut sink = ToRecord {
            thd: cx.thd,
            buf,
            template: &self.template,
            defaults: &cx.share.default_values.buf,
            row_id: &mut self.row_id,
            doc_col: table.doc_col.filter(|_| table.has_fts_index()),
            fts_doc_id: self.prebuilt.fts_doc_id,
            cond: cx.index_cond.as_deref_mut(),
            end_range: end_range.map(|(e, k)| (e, cx.share, k)),
            blob: Vec::new(),
        };
        let p = &mut self.prebuilt;
        let mut r = p.row_search_mvcc(&table, trx, f.mode, f.match_mode, f.direction, &mut sink);
        p.fts_doc_id = sink.fts_doc_id;
        if r == Err(dberr_t::DB_DEADLOCK) {
            r = trx.rollback().and(r);
        }
        cx.thd.slot::<innodb_session_t>().trx = Some(own);
        r
    }

    /// `ha_innobase::general_fetch`
    fn general_fetch(
        &mut self,
        cx: &mut HaContext,
        buf: &mut Record,
        direction: row_sel_direction_t,
        match_mode: row_sel_match_mode_t,
    ) -> HaResult<()> {
        let f = Fetch {
            mode: PAGE_CUR_GE,
            match_mode,
            direction,
        };
        self.fetch(cx, buf, f)
            .map_err(|e| self.read_error(cx, e, HaError::END_OF_FILE))
    }

    /// The first row of a partition is no `Handler_read_rnd_next`, that of a table is.
    pub(crate) fn rnd_next_in_part(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        if std::mem::take(&mut self.start_of_scan) {
            return self.index_first(cx, buf);
        }
        cx.status().ha_read_rnd_next_count.add(1);
        self.general_fetch(cx, buf, ROW_SEL_NEXT, ROW_SEL_ANY)
    }

    /// What `records_in_range` finds in one table or partition; `None`: it cannot be told.
    pub(crate) fn estimate_n_rows(&self, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> Option<u64> {
        let table = self.table.as_ref()?;
        let index = table.indexes.get(*self.key_map.get(idx as usize)?)?;
        let side = |k: Option<KeyRange>, default| {
            let mut t = dtuple_t::default();
            let Some(k) = k else { return (t, default) };
            convert_key(&mut t, index, k.key);
            (t, convert_search_mode(k.flag).unwrap_or(default))
        };
        let (min, max) = (side(min, PAGE_CUR_G), side(max, PAGE_CUR_G));
        if index.is_spatial() {
            return rtr_estimate_n_rows_in_range(index, &min.0, min.1, table.state.n_rows())
                .ok()
                .flatten();
        }
        // The end of a range is given as the first key behind it.
        btr_estimate_n_rows_in_range(index, (&min.0, min.1), (&max.0, max.1), table.state.n_rows()).ok()
    }

    /// Where the scan that begins now leaves the rows behind it alone
    fn set_stop_tuple(&mut self, cx: &HaContext, index: &dict_index_t) {
        let p = &mut self.prebuilt;
        match &cx.state.end_range {
            Some(e) if !e.descending => {
                convert_key(&mut p.stop_tuple, index, &e.key);
                p.stop_before_key = e.on_equal == Some(Ordering::Greater);
            }
            _ => p.stop_tuple.reset(0),
        }
    }

    fn read_error(&mut self, cx: &mut HaContext, e: dberr_t, none: HaError) -> HaError {
        match e {
            dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX => none,
            e => self.failed(cx.thd, e),
        }
    }

    fn failed(&mut self, thd: &mut Thd, e: dberr_t) -> HaError {
        let flags = self.table.as_ref().map_or(0, |t| t.flags);
        let error = convert_error_code_to_mysql(e, flags, thd);
        if error == HaError::FTS_INVALID_DOCID {
            thd.my_message(error.0 as u32, error.text().into());
        }
        error
    }

    /// The row in the form of InnoDB, column by column
    pub(crate) fn row_to_tuple(columns: &[Column], comp: bool, record: &Record, row: &mut dtuple_t) {
        for c in columns {
            let t = &c.templ;
            if t.mysql_null_bit_mask != 0 && record.buf[t.mysql_null_byte_offset] & t.mysql_null_bit_mask != 0 {
                row.set_field(c.col, None);
                continue;
            }
            let v = &record.buf[t.mysql_col_offset..t.mysql_col_offset + t.mysql_col_len];
            let blob = record.blobs.get(c.blob).map(|b| &b[..]);
            row_mysql_store_col_in_innobase_format(row, c.col, true, v, blob, comp);
        }
    }

    /// The virtual columns of a row that the server has computed. With `cut` no more of them than an index has.
    pub(crate) fn v_to_tuple(
        columns: &[Column],
        table: &dict_table_def,
        record: &Record,
        row: &mut dtuple_t,
        cut: bool,
    ) {
        let mut one = dtuple_t::default();
        for c in columns {
            let (t, col) = (&c.templ, &table.v_cols[c.col]);
            if t.mysql_null_bit_mask != 0 && record.buf[t.mysql_null_byte_offset] & t.mysql_null_bit_mask != 0 {
                row.set_v_field(c.col, col.typ, None);
                continue;
            }
            one.reset(0);
            one.push(col.typ, None);
            let v = &record.buf[t.mysql_col_offset..t.mysql_col_offset + t.mysql_col_len];
            let blob = record.blobs.get(c.blob).map(|b| &b[..]);
            row_mysql_store_col_in_innobase_format(&mut one, 0, true, v, blob, table.is_comp());
            let mut v = one.field(0);
            if let (true, Some(whole)) = (cut && col.max_prefix != 0, v) {
                v = Some(&whole[..dtype_get_at_most_n_mbchars(&col.typ, col.max_prefix as usize, whole)]);
            }
            row.set_v_field(c.col, col.typ, v);
        }
    }

    /// The virtual columns of the row that is changed or deleted, if the statement has read them
    fn old_v_row(&mut self, cx: &HaContext, table: &dict_table_def, old: &Record) {
        if self.v_columns.iter().all(|c| cx.read_set.is_set(c.field as u32)) {
            let row = &mut self.upd.update.old_vrow;
            row.init_v(table.v_cols.len());
            Self::v_to_tuple(&self.v_columns, table, old, row, false);
        }
    }

    /// Runs a change with the transaction of the session.
    fn change(
        &mut self,
        cx: &mut HaContext,
        f: impl FnOnce(&mut Self, &dict_table_t, &mut trx_t) -> DbResult<()>,
    ) -> HaResult<()> {
        let table = self.table()?.clone();
        self.errkey = None;
        let timeout = cx.thd.variables.innodb_lock_wait_timeout;
        let trx = thd_to_trx(cx.thd);
        trx.lock_wait_timeout = std::time::Duration::from_secs(timeout);
        trx.allow_duplicates = self.allow_duplicates;
        let r = f(self, &table, trx);
        let error_index = trx.error_index.take();
        r.map_err(|e| {
            if e == dberr_t::DB_DUPLICATE_KEY {
                let i = table.indexes.iter().position(|i| Some(i.id) == error_index);
                self.errkey = i
                    .and_then(|i| self.key_map.iter().position(|k| *k == i))
                    .map(|k| k as u32);
            }
            self.failed(cx.thd, e)
        })
    }

    /// The largest value of the AUTO_INCREMENT column: `get_int_col_max_value`
    /// The rest of `open`: the same for a table and a partition
    pub(crate) fn open_dict(&mut self, cx: &mut HaContext, table: Arc<dict_table_t>) -> HaResult<()> {
        self.clust_index_was_generated = !table.first_index().is_unique();
        self.columns = Self::describe_columns(cx.share, &table)?;
        self.v_columns = Self::describe_v_columns(cx.share, &table);
        let find = |k: &Key| table.indexes.iter().position(|i| i.name.eq_ignore_ascii_case(&k.name));
        self.key_map = cx.share.keys.iter().map(|k| find(k).unwrap_or(usize::MAX)).collect();
        self.share = Some(cx.share.clone());
        self.table = Some(table);
        self.stats.block_size = innodb::univ::srv_page_size() as u32;
        self.initialize_autoinc(cx)?;
        // Who looks an object of the dictionary up plans nothing; a query asks for what it needs itself.
        if cx.share.category == TableCategory::Dictionary {
            return Ok(());
        }
        self.info(cx, HA_STATUS_VARIABLE | HA_STATUS_CONST | HA_STATUS_NO_LOCK)
    }

    /// `estimate_rows_upper_bound`
    pub(crate) fn estimate_rows_upper_bound(&self) -> u64 {
        let Some(table) = &self.table else {
            return 0;
        };
        let leaves = table.state.stats.read().indexes.first().map_or(0, |i| i.n_leaf_pages);
        let length = u64::from(leaves) * innodb::univ::srv_page_size() as u64;
        2 * length / dict_index_calc_min_rec_len(table.first_index()) as u64
    }

    /// `read_time` of a table of that many pages that has at most `total` rows
    pub(crate) fn read_time_of(&self, idx: u32, ranges: u32, rows: u64, scan_time: f64, total: u64) -> f64 {
        if self.key_map.get(idx as usize) != Some(&0) {
            return (ranges as u64 + rows) as f64;
        }
        if rows <= 2 {
            return rows as f64;
        }
        if total < rows {
            scan_time
        } else {
            ranges as f64 + rows as f64 / total as f64 * scan_time
        }
    }

    pub(crate) fn autoinc(&self) -> Option<u64> {
        self.table.as_ref().map(|t| *t.state.autoinc.enter())
    }

    fn autoinc_max(f: &Field) -> u64 {
        autoinc_max(f)
    }

    /// `innobase_set_max_autoinc`: the next number comes after `value`.
    pub(crate) fn set_max_autoinc(&self, thd: &Thd, value: u64, max: u64) -> HaResult<()> {
        let v = &thd.variables;
        let next = innobase_next_autoinc(value, 1, v.auto_increment_increment, v.auto_increment_offset, max);
        let mut autoinc = self.table()?.state.autoinc.enter();
        *autoinc = next.max(*autoinc);
        Ok(())
    }

    /// `innobase_initialize_autoinc`: behind the greatest value in the table
    fn initialize_autoinc(&mut self, cx: &mut HaContext) -> HaResult<()> {
        let share = cx.share.clone();
        let Some(n) = share.found_next_number_field else {
            return Ok(());
        };
        let table = self.table()?.clone();
        let mut autoinc = table.state.autoinc.enter();
        if *autoinc != 0 || srv_force_recovery() >= SRV_FORCE_NO_IBUF_MERGE {
            return Ok(());
        }
        let col = self
            .columns
            .iter()
            .find(|c| c.field == n as usize)
            .ok_or(HaError::CRASHED)?
            .col;
        let max = row_search_max_autoinc(&table, col).map_err(convert_error)?;
        let options = share.dd_table.as_ref().and_then(|d| d.downcast_ref::<DdTable>());
        let said = options
            .and_then(|t| t.se_private_data.get::<u64>("autoinc"))
            .unwrap_or(0);
        *autoinc = max.max(dict_table_autoinc_loaded(&table, said)).saturating_add(1);
        Ok(())
    }
}

/// `ulonglong Field::get_max_int_value()`: the greatest number of a column
pub(crate) fn autoinc_max(f: &Field) -> u64 {
    let bits = 8 * f.pack_length();
    match (f.real_type(), f.is_unsigned()) {
        (FieldType::Float, _) => 0x100_0000,
        (FieldType::Double, _) => 0x20_0000_0000_0000,
        (_, true) => u64::MAX >> (64 - bits),
        (_, false) => (u64::MAX >> (64 - bits)) >> 1,
    }
}

/// `innobase_next_autoinc`: the first number that `need` numbers after `current` leave
fn innobase_next_autoinc(current: u64, need: u64, step: u64, offset: u64, max_value: u64) -> u64 {
    let step = step.max(1) as u128;
    // An offset greater than the step counts for nothing.
    let offset = if offset as u128 > step { 0 } else { offset } as u128;
    if max_value <= current {
        return max_value;
    }
    let block = need as u128 * step;
    let base = if offset > 1 {
        let current = current as u128;
        if current > offset {
            (current - offset) / step
        } else {
            (offset - current) / step
        }
    } else {
        current as u128 / step
    };
    let next = base * step
        + block
        + if offset > 1 {
            offset
        } else if step == 1 {
            0
        } else {
            offset
        };
    next.min(max_value as u128).min(u64::MAX as u128) as u64
}

const TABLE_FLAGS: TableFlags = HA_NULL_IN_KEY
    | HA_CAN_FULLTEXT
    | HA_CAN_FULLTEXT_EXT
    | HA_CAN_FULLTEXT_HINTS
    | HA_CAN_GEOMETRY
    | HA_CAN_INDEX_BLOBS
    | HA_CAN_SQL_HANDLER
    | HA_CAN_RTREEKEYS
    | HA_PRIMARY_KEY_REQUIRED_FOR_POSITION
    | HA_PRIMARY_KEY_IN_READ_INDEX
    | HA_PARTIAL_COLUMN_READ
    | HA_TABLE_SCAN_ON_INDEX
    | HA_NO_READ_LOCAL_LOCK
    | HA_GENERATED_COLUMNS
    | HA_CAN_INDEX_VIRTUAL_GENERATED_COLUMN
    | HA_ATTACHABLE_TRX_COMPATIBLE
    | HA_DESCENDING_INDEX
    | HA_SUPPORTS_DEFAULT_EXPRESSION
    | HA_SUPPORTS_GEOGRAPHIC_GEOMETRY_COLUMN
    | HA_BINLOG_ROW_CAPABLE;

/// `NEW_FT_INFO`
struct NewFtInfo(fts_result_t);

impl NewFtInfo {
    /// The next document by its rank, and after the last the first again: a subquery that is executed once more does not search once more.
    fn next(&mut self) -> Option<u64> {
        let r = &mut self.0;
        let next = match r.current {
            None => {
                r.rankings_by_id.as_ref()?;
                r.sort_on_rank();
                0
            }
            Some(n) => n + 1,
        };
        r.current = Some(next).filter(|n| *n < r.rankings_by_rank.len());
        self.at().map(|r| r.0)
    }

    fn at(&self) -> Option<(u64, f32)> {
        self.0.rankings_by_rank.get(self.0.current?).copied()
    }
}

impl FtInfo for NewFtInfo {
    fn find_relevance(&mut self, doc_id: u64) -> f32 {
        self.0.retrieve_ranking(doc_id)
    }

    fn get_relevance(&self) -> f32 {
        self.at().map_or(0.0, |r| r.1)
    }

    fn get_docid(&self) -> u64 {
        self.at().map_or(0, |r| r.0)
    }

    fn count_matches(&self) -> u64 {
        self.0.rankings_by_id.as_ref().map_or(0, |r| r.len() as u64)
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl Handler for HaInnobase {
    fn table_type(&self) -> &'static str {
        ENGINE_NAME
    }

    fn table_flags(&self, thd: &Thd) -> TableFlags {
        // Statements are repeated from the binary log only where gaps are locked.
        if tx_isolation(thd) <= READ_COMMITTED {
            TABLE_FLAGS
        } else {
            TABLE_FLAGS | HA_BINLOG_STMT_CAPABLE
        }
    }

    fn index_flags(&self, share: &TableShare, idx: u32, _part: u32, _all_parts: bool) -> IndexFlags {
        // CREATE TABLE asks before the table has keys.
        let key = share.keys.get(idx as usize);
        if key.is_some_and(|k| k.algorithm == KeyAlgorithm::Fulltext) {
            return 0;
        }
        if key.is_some_and(|k| k.flags & HA_SPATIAL != 0) {
            return HA_READ_NEXT | HA_READ_ORDER | HA_READ_RANGE | HA_KEYREAD_ONLY | HA_KEY_SCAN_NOT_ROR;
        }
        let icp = if idx == share.primary_key {
            0
        } else {
            HA_DO_INDEX_COND_PUSHDOWN
        };
        HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEYREAD_ONLY | icp
    }

    fn max_supported_keys(&self) -> u32 {
        64
    }

    fn max_supported_key_length(&self) -> u32 {
        match innodb::univ::srv_page_size() {
            0x1000 => 768,
            0x2000 => 1536,
            _ => 3500,
        }
    }

    fn max_supported_key_part_length(&self, info: &HaCreateInfo) -> u32 {
        if matches!(info.row_type, RowType::Redundant | RowType::Compact) {
            767
        } else {
            3072
        }
    }

    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Btree
    }

    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        algorithm == KeyAlgorithm::Btree
    }

    fn get_real_row_type(&self, info: &HaCreateInfo) -> RowType {
        let may_compress = !info.is_temporary()
            && (GLOBAL.innodb_file_per_table.get() || is_shared_tablespace(info.tablespace.as_deref()));
        let kbs = info.key_block_size;
        match info.row_type {
            RowType::Redundant | RowType::Compact => info.row_type,
            RowType::Compressed if may_compress => info.row_type,
            RowType::Default if may_compress && kbs.is_power_of_two() && kbs <= KBS_MAX => RowType::Compressed,
            RowType::Default => match GLOBAL.innodb_default_row_format.get() {
                0 => RowType::Redundant,
                1 => RowType::Compact,
                _ => RowType::Dynamic,
            },
            _ => RowType::Dynamic,
        }
    }

    fn primary_key_is_clustered(&self) -> bool {
        true
    }

    fn ref_length(&self) -> u32 {
        match &self.share {
            Some(s) if !self.clust_index_was_generated => s.keys[s.primary_key as usize].key_length,
            _ => DATA_ROW_ID_LEN as u32,
        }
    }

    fn open(&mut self, cx: &mut HaContext, _name: &str, _flags: u32) -> HaResult<()> {
        let dd = cx.share.dd_table.as_ref().and_then(|d| d.downcast_ref::<DdTable>());
        let table = match dd {
            Some(dd) => open_dict_table(dd).map_err(convert_error)?,
            None => intrinsic::find(cx.thd, &cx.share.normalized_path).ok_or(HaError::NO_SUCH_TABLE)?,
        };
        if table.is_intrinsic() {
            // Every row that is read may be changed next; no lock is taken for it.
            self.prebuilt.select_lock_type = LOCK_X;
        } else {
            use_stats_variables();
            // `dict_stats_init`: before a statement counts the rows that it changes. An error comes again with `info`. For the tables of the
            // dictionary, all of which a start opens, they wait for who asks.
            if table.space != DICT_SPACE_ID {
                let _ = dict_stats_init(&table);
            }
        }
        self.open_dict(cx, table)
    }

    fn close(&mut self) -> HaResult<()> {
        *self = Self::default();
        Ok(())
    }

    fn external_lock(&mut self, cx: &mut HaContext, lock: ExternalLock) -> HaResult<()> {
        self.built = false;
        self.prebuilt.clear_scan();
        if lock == ExternalLock::Unlock {
            return statement_unlocks(cx.thd).map_err(convert_error);
        }
        refuse_in_read_only_mode(cx.thd, lock)?;
        let multi = cx.thd.in_multi_stmt_transaction_mode();
        cx.thd.slot::<innodb_session_t>().n_mysql_tables_in_use += 1;
        let trx = thd_to_trx(cx.thd);
        self.trx = Some(trx.shared.clone());
        self.allow_semi_consistent = trx.isolation_level <= READ_COMMITTED;
        self.prebuilt.sql_stat_start = true;
        if lock == ExternalLock::Write {
            self.stored_select_lock_type = LOCK_X;
        } else if self.stored_select_lock_type == LOCK_NONE && trx.isolation_level == SERIALIZABLE && multi {
            self.stored_select_lock_type = LOCK_S;
        }
        self.prebuilt.select_lock_type = self.stored_select_lock_type;
        register_trx(cx.thd, &cx.share.db_type);
        Ok(())
    }

    fn start_stmt(&mut self, cx: &mut HaContext, lock: ThrLockType) -> HaResult<()> {
        self.built = false;
        self.prebuilt.sql_stat_start = true;
        self.prebuilt.clear_scan();
        let (level, command) = (tx_isolation(cx.thd), cx.thd.sql_command);
        let consistent = level != SERIALIZABLE && lock == ThrLockType::Read && command == Sqlcom::Select
            || level <= READ_COMMITTED
                && matches!(lock, ThrLockType::Read | ThrLockType::ReadNoInsert)
                && matches!(
                    command,
                    Sqlcom::InsertSelect | Sqlcom::ReplaceSelect | Sqlcom::Update | Sqlcom::CreateTable
                );
        self.prebuilt.select_lock_type = match cx.state.lock_type {
            ExternalLock::Unlock => LOCK_X,
            _ if consistent => LOCK_NONE,
            _ => self.stored_select_lock_type,
        };
        self.allow_semi_consistent = level <= READ_COMMITTED;
        register_trx(cx.thd, &cx.share.db_type);
        Ok(())
    }

    /// InnoDB locks rows: the server's lock is not needed.
    fn store_lock(&mut self, thd: &mut Thd, lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        if lock_type == ThrLockType::Ignore {
            return None;
        }
        let writes = (ThrLockType::WriteConcurrentInsert..=ThrLockType::Write).contains(&lock_type);
        let is_intrinsic = self.table().is_ok_and(|table| table.is_intrinsic());
        // `row_quiesce_set_state`
        let quiesces =
            srv_read_only_mode() && thd.sql_command == Sqlcom::Flush && lock_type == ThrLockType::ReadNoInsert;
        if !is_intrinsic && changes_in_read_only_mode(thd, writes) || quiesces {
            warn_read_only_mode(thd);
        }
        let (level, command) = (tx_isolation(thd), thd.sql_command);
        if thd.slot::<innodb_session_t>().n_mysql_tables_in_use == 0 {
            let trx = thd_to_trx(thd);
            trx.isolation_level = level;
            if level <= READ_COMMITTED {
                trx.close_read_view();
            }
        }
        use Sqlcom::*;
        use ThrLockType::*;
        let locks = matches!(lock_type, ReadWithSharedLocks | ReadNoInsert)
            || thd.in_lock_tables && matches!(lock_type, Read | ReadHighPriority)
            || command != Select;
        // A statement that is to be repeated from the binary log locks what it reads, unless gaps are not locked anyway.
        let spared = command == Checksum
            || level <= READ_COMMITTED
                && matches!(lock_type, Read | ReadNoInsert)
                && matches!(command, InsertSelect | ReplaceSelect | Update | CreateTable);
        self.stored_select_lock_type = if locks && !spared { LOCK_S } else { LOCK_NONE };
        self.prebuilt.select_lock_type = self.stored_select_lock_type;
        None
    }

    fn select_lock(&self) -> u32 {
        self.prebuilt.select_lock_type
    }
    fn set_select_lock(&mut self, lock: u32) {
        self.stored_select_lock_type = lock;
        self.prebuilt.select_lock_type = lock;
    }
    fn has_ds_mrr(&self) -> bool {
        true
    }

    /// HANDLER reads without locks at every isolation level.
    fn init_table_handle_for_handler(&mut self, cx: &mut HaContext) {
        register_trx(cx.thd, &cx.share.db_type);
        self.prebuilt.sql_stat_start = false;
        self.prebuilt.select_lock_type = LOCK_NONE;
        self.prebuilt.select_mode = SELECT_ORDINARY;
        self.stored_select_lock_type = LOCK_NONE;
        self.prebuilt.used_in_HANDLER = true;
        self.built = false;
    }

    fn set_locked_row_action(&mut self, action: ThrLockedRowAction) {
        self.prebuilt.select_mode = match action {
            ThrLockedRowAction::Skip => SELECT_SKIP_LOCKED,
            ThrLockedRowAction::Nowait => SELECT_NOWAIT,
            _ => SELECT_ORDINARY,
        };
    }

    fn reset(&mut self) -> HaResult<()> {
        self.prebuilt.clear_scan();
        self.prebuilt.row_read_type = ROW_READ_WITH_LOCKS;
        self.prebuilt.used_in_HANDLER = false;
        self.built = false;
        self.allow_duplicates = false;
        self.autoinc_last_value = 0;
        Ok(())
    }

    /// `row_delete_all_rows`: the table gets new trees.
    fn delete_all_rows(&mut self, cx: &mut HaContext) -> HaResult<()> {
        if !self.table()?.is_intrinsic() {
            return Err(HaError::WRONG_COMMAND);
        }
        let name = &cx.share.normalized_path;
        intrinsic::drop_table(cx.thd, name).map_err(convert_error)?;
        self.table = Some(intrinsic::create(cx.thd, name, cx.share).map_err(convert_error)?);
        self.change_active_index(0);
        Ok(())
    }

    fn end_bulk_insert(&mut self, cx: &mut HaContext) -> HaResult<()> {
        crate::handler0alter::build_fulltext_indexes(cx.thd, self.table()?)
    }

    fn rnd_init(&mut self, cx: &mut HaContext, _scan: bool) -> HaResult<()> {
        self.follow_intrinsic(cx)?;
        cx.state.active_index = u32::MAX;
        self.change_active_index(0);
        self.start_of_scan = true;
        Ok(())
    }

    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        if self.start_of_scan {
            cx.status().ha_read_rnd_next_count.add(1);
        }
        self.rnd_next_in_part(cx, buf)
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        cx.status().ha_read_key_count.add(1);
        let table = self.table()?.clone();
        let clust = table.first_index();
        if self.prebuilt.index != 0 {
            self.change_active_index(0);
        }
        self.prebuilt.stop_tuple.reset(0);
        if self.clust_index_was_generated {
            self.prebuilt.search_tuple.reset(0);
            self.prebuilt.search_tuple.push(clust.get_col(0).typ, Some(pos));
        } else {
            convert_key(&mut self.prebuilt.search_tuple, clust, pos);
        }
        let f = Fetch {
            mode: PAGE_CUR_GE,
            match_mode: ROW_SEL_EXACT,
            direction: ROW_SEL_FIRST,
        };
        self.fetch(cx, buf, f)
            .map_err(|e| self.read_error(cx, e, HaError::KEY_NOT_FOUND))
    }

    fn position(&mut self, share: &TableShare, record: &Record, pos: &mut Vec<u8>) {
        pos.clear();
        if self.clust_index_was_generated {
            pos.extend_from_slice(&self.row_id);
            return;
        }
        let key = &share.keys[share.primary_key as usize];
        pos.resize(key.key_length as usize, 0);
        key_copy(pos, record, &share.fields, key, key.key_length);
    }

    fn cmp_ref(&self, a: &[u8], b: &[u8]) -> Ordering {
        match &self.share {
            Some(s) if !self.clust_index_was_generated => {
                let key = &s.keys[s.primary_key as usize];
                key_cmp2(Default::default(), &s.fields, key.user_parts(), a, b)
            }
            _ => a.cmp(b),
        }
    }

    fn ref_order(&self) -> RefOrder {
        let Some(share) = self.share.clone().filter(|_| !self.clust_index_was_generated) else {
            return Box::new(|a, b| a.cmp(b));
        };
        Box::new(move |a, b| {
            let key = &share.keys[share.primary_key as usize];
            key_cmp2(Default::default(), &share.fields, key.user_parts(), a, b)
        })
    }

    fn index_init(&mut self, cx: &mut HaContext, idx: u32, _sorted: bool) -> HaResult<()> {
        self.follow_intrinsic(cx)?;
        if cx
            .share
            .keys
            .get(idx as usize)
            .is_some_and(|k| k.flags & HA_FULLTEXT != 0)
        {
            return Ok(());
        }
        let index = self.key_map.get(idx as usize).filter(|i| **i != usize::MAX);
        let index = *index.ok_or(HaError::WRONG_INDEX)?;
        self.change_active_index(index);
        Ok(())
    }

    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        let table = self.table()?.clone();
        let index = &table.indexes[self.prebuilt.index];
        let mode = convert_search_mode(key.flag).ok_or(HaError::WRONG_COMMAND)?;
        let match_mode = match key.flag {
            RkeyFunction::ReadKeyExact => ROW_SEL_EXACT,
            RkeyFunction::ReadPrefix | RkeyFunction::ReadPrefixLast => ROW_SEL_EXACT_PREFIX,
            _ => ROW_SEL_ANY,
        };
        self.last_match_mode = match_mode;
        convert_key(&mut self.prebuilt.search_tuple, index, key.key);
        self.set_stop_tuple(cx, index);
        let f = Fetch {
            mode,
            match_mode,
            direction: ROW_SEL_FIRST,
        };
        self.fetch(cx, buf, f)
            .map_err(|e| self.read_error(cx, e, HaError::KEY_NOT_FOUND))
    }

    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        self.general_fetch(cx, buf, ROW_SEL_NEXT, ROW_SEL_ANY)
    }

    fn index_next_same(&mut self, cx: &mut HaContext, buf: &mut Record, _key: &[u8]) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        self.general_fetch(cx, buf, ROW_SEL_NEXT, self.last_match_mode)
    }

    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_prev_count.add(1);
        self.general_fetch(cx, buf, ROW_SEL_PREV, ROW_SEL_ANY)
    }

    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        // As in MySQL it reads by a key without a value.
        cx.status().ha_read_first_count.add(1);
        cx.status().ha_read_key_count.add(1);
        let table = self.table()?.clone();
        self.prebuilt.search_tuple.reset(0);
        self.set_stop_tuple(cx, &table.indexes[self.prebuilt.index]);
        self.start_of_scan = false;
        let f = Fetch {
            mode: PAGE_CUR_G,
            match_mode: ROW_SEL_ANY,
            direction: ROW_SEL_FIRST,
        };
        self.fetch(cx, buf, f)
            .map_err(|e| self.read_error(cx, e, HaError::END_OF_FILE))
    }

    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_last_count.add(1);
        cx.status().ha_read_key_count.add(1);
        self.prebuilt.search_tuple.reset(0);
        self.prebuilt.stop_tuple.reset(0);
        let f = Fetch {
            mode: PAGE_CUR_L,
            match_mode: ROW_SEL_ANY,
            direction: ROW_SEL_FIRST,
        };
        self.fetch(cx, buf, f)
            .map_err(|e| self.read_error(cx, e, HaError::END_OF_FILE))
    }

    fn idx_cond_push(&mut self, idx: u32) -> bool {
        let index = self.key_map.get(idx as usize).copied();
        index.is_some_and(|i| i != 0 && i != usize::MAX)
    }

    fn records_in_range(&mut self, _cx: &mut HaContext, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        // An estimate of no rows would be taken for the truth.
        self.estimate_n_rows(idx, min, max).map_or(HA_POS_ERROR, |n| n.max(1))
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        self.check_writable(cx)?;
        cx.status().ha_write_count.add(1);
        let auto = cx.next_number_field;
        if auto.is_some() {
            cx.update_auto_increment(self, row)?;
        }
        let comp = self.table()?.is_comp();
        let r = self.change(cx, |h, table, trx| {
            h.ins.reset(table);
            Self::row_to_tuple(&h.columns, comp, row, &mut h.ins.row);
            Self::v_to_tuple(&h.v_columns, table, row, &mut h.ins.row, false);
            check_force_recovery(table, ER_IB_MSG_978)?;
            row_insert_for_mysql(table, &mut h.prebuilt, &mut h.ins, trx)
        });
        if let (Some(n), true) = (
            auto,
            r.is_ok() || self.allow_duplicates && r == Err(HaError::FOUND_DUPP_KEY),
        ) {
            // A value that the statement gave itself moves the counter.
            let f = &cx.share.fields[n as usize];
            let (value, max) = (f.val_int(cx.thd, row).unwrap_or(0) as u64, Self::autoinc_max(f));
            if value <= max && value >= self.autoinc_last_value && (f.is_unsigned() || (value as i64) > 0) {
                self.set_max_autoinc(cx.thd, value, max)?;
            }
        }
        r
    }

    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        self.check_writable(cx)?;
        cx.status().ha_update_count.add(1);
        let table = self.table()?.clone();
        let comp = table.is_comp();
        // `calc_row_difference`
        self.upd.reset();
        self.upd.is_delete = false;
        for (r, t) in [(old, &mut self.old_row), (&*new, &mut self.ins.row)] {
            row_init(t, &table);
            Self::row_to_tuple(&self.columns, comp, r, t);
        }
        let (mut changes_fts_column, mut changes_doc_col) = (false, false);
        for c in &self.columns {
            let v = self.ins.row.field(c.col);
            if v != self.old_row.field(c.col) {
                let pos = c.clust_pos.expect("a stored column");
                self.upd.update.push(pos, table.cols[c.col].typ, v);
                changes_fts_column |= table.fts_indexes.iter().any(|i| i.cols.contains(&c.col));
                changes_doc_col |= table.doc_col == Some(c.col);
            }
        }
        if let Some(col) = table.doc_col.filter(|_| table.has_fts()) {
            let given = self
                .ins
                .row
                .field(col)
                .map(fts_read_doc_id)
                .filter(|_| !table.has_hidden_doc_id());
            let next = fts_next_doc_id_of_update(&table, given, changes_fts_column, changes_doc_col);
            if let Some(next) = next.map_err(|e| self.failed(cx.thd, e))? {
                let pos = table
                    .first_index()
                    .get_col_pos(col, false, false)
                    .ok_or(HaError::CRASHED)?;
                self.upd
                    .update
                    .push(pos, table.cols[col].typ, Some(&next.to_be_bytes()));
                self.upd.fts_next_doc_id = Some(next);
            }
        }
        if !self.v_columns.is_empty() {
            self.old_v_row(cx, &table, old);
            if self.upd.update.old_vrow.v_fields.is_empty() {
                row_compute_v_cols(&mut self.old_row, &table).map_err(convert_error)?;
                self.upd.update.old_vrow.copy_v_fields(&self.old_row);
            }
            Self::v_to_tuple(&self.v_columns, &table, new, &mut self.ins.row, false);
            for c in &self.v_columns {
                let (o, n) = (self.upd.update.old_vrow.v_field(c.col), self.ins.row.v_field(c.col));
                if o != n {
                    let o = o.map(<[u8]>::to_vec);
                    self.upd.update.push_v(c.col, table.v_cols[c.col].typ, o.as_deref(), n);
                }
            }
        }
        if self.upd.update.is_empty() {
            return Err(HaError::RECORD_IS_THE_SAME);
        }
        self.change(cx, |h, table, trx| {
            check_force_recovery(table, ER_IB_MSG_985)?;
            row_update_for_mysql(table, &mut h.prebuilt, &mut h.upd, trx)
        })?;
        // `row_upd_check_autoinc_counter`: a greater value moves the counter.
        if let Some(n) = cx.share.found_next_number_field {
            let f = &cx.share.fields[usize::from(n)];
            let (from, to) = (f.val_int(cx.thd, old).unwrap_or(0), f.val_int(cx.thd, new).unwrap_or(0));
            let max = Self::autoinc_max(f);
            if to > from && to as u64 <= max {
                self.set_max_autoinc(cx.thd, to as u64, max)?;
            }
        }
        Ok(())
    }

    fn delete_row(&mut self, cx: &mut HaContext, row: &Record) -> HaResult<()> {
        self.check_writable(cx)?;
        cx.status().ha_delete_count.add(1);
        self.upd.reset();
        if !self.v_columns.is_empty() {
            let table = self.table()?.clone();
            self.old_v_row(cx, &table, row);
        }
        self.upd.is_delete = true;
        self.change(cx, |h, table, trx| {
            check_force_recovery(table, ER_IB_MSG_985)?;
            row_update_for_mysql(table, &mut h.prebuilt, &mut h.upd, trx)
        })
    }

    fn get_auto_increment(
        &mut self,
        cx: &mut HaContext,
        _row: &Record,
        offset: u64,
        increment: u64,
        nb_desired: u64,
    ) -> (u64, u64) {
        let (Some(table), Some(n)) = (&self.table, cx.share.found_next_number_field) else {
            return (u64::MAX, 0);
        };
        let max = Self::autoinc_max(&cx.share.fields[n as usize]);
        let mut autoinc = table.state.autoinc.enter();
        let first = *autoinc;
        let nb = nb_desired.max(1);
        let current = if first > max { *autoinc } else { first };
        let next = innobase_next_autoinc(current, nb, increment, offset, max.saturating_add(1));
        self.autoinc_last_value = next;
        if next < first {
            return (u64::MAX, 0);
        }
        *autoinc = next.max(*autoinc);
        (first, nb)
    }

    fn unlock_row(&mut self) {
        if let (Some(table), Some(trx)) = (&self.table, &self.trx)
            && self.prebuilt.select_lock_type != LOCK_NONE
        {
            // A lock too many does no harm.
            let _ = self.prebuilt.row_unlock(table, trx);
        }
        if self.prebuilt.row_read_type == ROW_READ_DID_SEMI_CONSISTENT {
            self.prebuilt.row_read_type = ROW_READ_TRY_SEMI_CONSISTENT;
        }
    }

    fn was_semi_consistent_read(&self) -> bool {
        self.prebuilt.row_read_type == ROW_READ_DID_SEMI_CONSISTENT
    }

    fn try_semi_consistent_read(&mut self, yes: bool) {
        self.prebuilt.row_read_type = if yes && self.allow_semi_consistent {
            ROW_READ_TRY_SEMI_CONSISTENT
        } else {
            ROW_READ_WITH_LOCKS
        };
    }

    fn column_bitmaps_signal(&mut self) {
        self.built = false;
    }

    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()> {
        let table = self.table()?.clone();
        if table.is_intrinsic() {
            self.stats.records = table.state.n_rows();
            return Ok(());
        }
        if flag & (HA_STATUS_VARIABLE | HA_STATUS_CONST) != 0 {
            use_stats_variables();
            dict_stats_update_if_needed(&table).map_err(convert_error)?;
            let s = table.state.stats.read();
            let page = innodb::univ::srv_page_size() as u64;
            let st = &mut self.stats;
            st.records = table.state.n_rows();
            // A table that is not known to be empty has rows; a statement that looks may find one.
            if st.records == 0 && flag & HA_STATUS_TIME == 0 {
                st.records = 1;
            }
            let size = |i: usize| s.indexes.get(i).map_or(0, |i| i.index_size as u64 * page);
            let mut sizes = (0..table.indexes.len()).map(size);
            st.data_file_length = sizes.next().unwrap_or(0);
            st.index_file_length = sizes.sum();
            st.mean_rec_length = st.data_file_length.checked_div(st.records).unwrap_or(0) as u32;
            let rows = table.state.n_rows() as f64;
            let per_key = |(key, &i): (&Key, &usize)| {
                if key.flags & (HA_SPATIAL | HA_FULLTEXT) != 0 {
                    return vec![1.0; key.key_part.len()];
                }
                let n_diff = s.indexes.get(i).map(|i| &i.n_diff[..]).unwrap_or_default();
                // `innodb_rec_per_key`
                (0..key.key_part.len())
                    .map(|p| match n_diff.get(p) {
                        Some(&n) if n > 0 => (rows / n as f64).max(1.0) as f32,
                        _ => rows.max(1.0) as f32,
                    })
                    .collect()
            };
            st.rec_per_key = cx.share.keys.iter().zip(&self.key_map).map(per_key).collect();
        }
        if flag & HA_STATUS_TIME != 0 {
            self.stats.update_time = Some(table.state.update_time.load(Relaxed));
        }
        if flag & HA_STATUS_VARIABLE != 0 && flag & HA_STATUS_VARIABLE_EXTRA != 0 && flag & HA_STATUS_NO_LOCK == 0 {
            self.stats.delete_length = match srv_force_recovery() >= SRV_FORCE_NO_IBUF_MERGE {
                true => 0,
                false => calculate_delete_length_stat(&table, cx.thd),
            };
        }
        if flag & HA_STATUS_AUTO != 0 && cx.share.found_next_number_field.is_some() {
            self.stats.auto_increment_value = *table.state.autoinc.enter();
        }
        Ok(())
    }

    fn analyze(&mut self, _: &mut HaContext, _: u32) -> HaAdmin {
        let Ok(table) = self.table() else {
            return HaAdmin::Failed;
        };
        match dict_stats_update(table) {
            Ok(()) => HaAdmin::Ok,
            Err(_) => HaAdmin::Failed,
        }
    }

    /// `ha_innobase::optimize`: the table is made again.
    fn optimize(&mut self, _: &mut HaContext, _: u32) -> HaAdmin {
        if !GLOBAL.innodb_optimize_fulltext_only.get() {
            return HaAdmin::TryAlter;
        }
        if let Some(table) = self.table.as_ref().filter(|t| t.has_fts()) {
            crate::fts::fts_follow_params();
            // As in C++ nobody hears of an error.
            let _ = fts_sync(table, false, true);
            let _ = fts_optimize_table(table);
        }
        HaAdmin::Ok
    }

    fn ft_init(&mut self, cx: &mut HaContext) -> HaResult<()> {
        self.rnd_init(cx, false)
    }

    fn ft_init_ext_with_hints(
        &mut self,
        cx: &mut HaContext,
        inx: u32,
        key: &[u8],
        cs: &'static CharsetInfo,
        hints: &FtHints,
    ) -> Result<Box<dyn FtInfo>, Reported> {
        let mut query = key.to_vec();
        if matches!(cs.csname, "utf32" | "utf16") {
            let to_cs = strings::my_charset_utf8mb3_general_ci;
            query.resize(key.len() * 3, 0);
            let (len, _) = strings::my_convert(&mut query, to_cs, key, cs);
            query.truncate(len);
        }
        let no_index = errors::ER_TABLE_HAS_NO_FT;
        let Some(table) = self.table.clone() else {
            return Err(cx.thd.my_error(no_index, &[]));
        };
        let index = match cx.share.keys.get(inx as usize) {
            None if inx == NO_SUCH_KEY => table.fts_indexes.first(),
            key => key.and_then(|k| table.fts_indexes.iter().find(|i| i.name.eq_ignore_ascii_case(&k.name))),
        };
        let Some(index) = index else {
            return Err(cx.thd.my_error(no_index, &[]));
        };
        crate::fts::fts_follow_params();
        let limit = (hints.flags & FT_NO_RANKING != 0)
            .then_some(hints.limit)
            .filter(|l| *l != HA_POS_ERROR);
        let shared = cx.thd.shared.clone();
        let is_killed = move || shared.killed() != KilledState::NotKilled;
        match fts_query(&table, index, hints.flags, &query, limit, &is_killed) {
            Ok(fts_result_t {
                parse_error: Some(text),
                ..
            }) => Err(cx.thd.my_message(errors::ER_PARSE_ERROR, text.into())),
            Ok(result) => Ok(Box::new(NewFtInfo(result))),
            Err(e) => {
                let e = convert_error_code_to_mysql(e, 0, cx.thd);
                Err(cx.thd.my_error(e.0 as u32, &[]))
            }
        }
    }

    fn ft_read(&mut self, cx: &mut HaContext, ft: &mut dyn FtInfo, buf: &mut Record) -> HaResult<()> {
        let ft = ft
            .as_any_mut()
            .downcast_mut::<NewFtInfo>()
            .ok_or(HaError::INTERNAL_ERROR)?;
        let table = self.table()?.clone();
        let index = table.fts_doc_id_index().ok_or(HaError::CRASHED)?;
        loop {
            let Some(doc_id) = ft.next() else {
                return Err(HaError::END_OF_FILE);
            };
            if cx.key_read {
                self.prebuilt.fts_doc_id = doc_id;
                // `innobase_fts_store_docid`
                let field = cx.share.fields.iter().find(|f| f.field_name == FTS_DOC_ID);
                if let Some(f) = field.filter(|f| cx.read_set.is_set(f.field_index.into())) {
                    let at = f.offset as usize;
                    buf.buf[at..at + 8].copy_from_slice(&doc_id.to_le_bytes());
                }
                return Ok(());
            }
            if self.prebuilt.index != index {
                self.change_active_index(index);
            }
            let p = &mut self.prebuilt;
            p.stop_tuple.reset(0);
            p.search_tuple.reset(0);
            p.search_tuple
                .push(table.indexes[index].get_col(0).typ, Some(&doc_id.to_be_bytes()));
            let f = Fetch {
                mode: PAGE_CUR_GE,
                match_mode: ROW_SEL_EXACT,
                direction: ROW_SEL_FIRST,
            };
            match self.fetch(cx, buf, f) {
                Err(dberr_t::DB_RECORD_NOT_FOUND) => {}
                done => return done.map_err(|e| self.read_error(cx, e, HaError::END_OF_FILE)),
            }
        }
    }

    fn ft_doc_id(&self) -> u64 {
        self.prebuilt.fts_doc_id
    }

    /// `ha_innobase::check`
    fn check(&mut self, cx: &mut HaContext, flags: u32) -> HaAdmin {
        let Ok(table) = self.table().cloned() else {
            return HaAdmin::Corrupt;
        };
        // What others have changed and not committed is none of its business.
        self.prebuilt.select_lock_type = LOCK_NONE;
        let trx = thd_to_trx(cx.thd);
        let level = std::mem::replace(&mut trx.isolation_level, REPEATABLE_READ);
        let mut row = cx.share.new_record();
        let (mut n_rows_in_table, mut is_ok) = (0, true);
        for (i, index) in table.indexes.iter().enumerate() {
            let warn = |thd: &mut Thd, code, text: String| {
                thd.push_warning_text(Severity::Warning, code, format!("InnoDB: {text}").into_bytes());
            };
            let corrupted = format!("The B-tree of index {} is corrupted.", index.name);
            if flags & T_QUICK == 0
                && !index.is_geographic()
                && let Err(why) = btr_validate_index(index)
            {
                log_err!(
                    ERROR_LEVEL,
                    ER_LOG_PRINTF_MSG,
                    &format!("InnoDB: {}: {why}", table.name)
                );
                warn(cx.thd, ER_NOT_KEYFILE, corrupted);
                is_ok = false;
                continue;
            }
            let key = self.key_map.iter().position(|k| *k == i);
            // No statement reads an index that only the engine knows, and the others have no entry for each row.
            if i > 0 && (key.is_none() || index.is_geographic() || index.typ & DICT_MULTI_VALUE != 0) {
                continue;
            }
            self.change_active_index(i);
            let first = if index.is_spatial() {
                // `row_count_rtree_recs`: every entry is around nothing.
                let all = KeyRange {
                    key: &write_mbr(&Mbr::default()),
                    keypart_map: 1,
                    flag: RkeyFunction::MbrWithin,
                };
                self.index_read(cx, &mut row, all)
            } else {
                self.index_first(cx, &mut row)
            };
            let (mut n_rows, mut read) = (0u64, first);
            while read.is_ok() && cx.thd.shared.killed() == KilledState::NotKilled {
                n_rows += 1;
                read = self.general_fetch(cx, &mut row, ROW_SEL_NEXT, ROW_SEL_ANY);
            }
            match read {
                // KILL
                Ok(()) => break,
                Err(HaError::END_OF_FILE) if i == 0 => n_rows_in_table = n_rows,
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) if n_rows == n_rows_in_table => {}
                // An entry that is marked deleted and its twin give the same row.
                Err(HaError::END_OF_FILE) if index.is_spatial() && n_rows > n_rows_in_table => {}
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => {
                    let text = format!(
                        "Index '{}' contains {n_rows} entries, should be {n_rows_in_table}.",
                        index.name
                    );
                    warn(cx.thd, ER_NOT_KEYFILE, text);
                    is_ok = false;
                }
                Err(HaError::TABLE_DEF_CHANGED) => {
                    let text = format!("Insufficient history for index {}", index.name);
                    warn(cx.thd, HaError::TABLE_DEF_CHANGED.0 as u32, text);
                }
                Err(_) => {
                    warn(cx.thd, ER_NOT_KEYFILE, corrupted);
                    is_ok = false;
                }
            }
        }
        thd_to_trx(cx.thd).isolation_level = level;
        if is_ok { HaAdmin::Ok } else { HaAdmin::Corrupt }
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }

    fn errkey(&self) -> Option<u32> {
        self.errkey
    }

    fn extra(&mut self, operation: HaExtra) -> HaResult<()> {
        match operation {
            HaExtra::WriteCanReplace | HaExtra::InsertWithUpdate => self.allow_duplicates = true,
            HaExtra::WriteCannotReplace => self.allow_duplicates = false,
            HaExtra::Keyread | HaExtra::NoKeyread | HaExtra::ResetState => self.built = false,
            _ => (),
        }
        Ok(())
    }

    /// `ha_innobase::scan_time`: the pages of the clustered index
    fn scan_time(&self) -> f64 {
        (self.stats.data_file_length / innodb::univ::srv_page_size() as u64).max(1) as f64
    }

    fn read_time(&self, idx: u32, ranges: u32, rows: u64) -> f64 {
        self.read_time_of(idx, ranges, rows, self.scan_time(), self.estimate_rows_upper_bound())
    }

    fn get_memory_buffer_size(&self) -> Option<u64> {
        let pool = innodb::buf0buf::buf_pool();
        Some(pool.curr_size() as u64 * innodb::univ::srv_page_size() as u64)
    }
}
