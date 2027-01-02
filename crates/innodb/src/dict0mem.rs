// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/dict0mem.h, storage/innobase/include/dict0mem.ic,
// storage/innobase/dict/dict0mem.cc.
//! Tables, columns and indexes in memory. What a table is made of never changes once it is built, so any thread reads
//! it without a lock; a DDL statement builds a new [`dict_table_t`]. Fields of an index hold copies of their columns.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, Weak};

use parking_lot::{Mutex, RwLock};

use crate::data0type::*;
use crate::fsp0fsp::fseg_header_t;
use crate::fts0types::*;
use crate::gis0sea::rtr_node_path_t;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::univ::*;

pub const DICT_CLUSTERED: u32 = 1;
pub const DICT_UNIQUE: u32 = 2;
pub const DICT_IBUF: u32 = 8;
pub const DICT_CORRUPT: u32 = 16;
pub const DICT_FTS: u32 = 32;
pub const DICT_SPATIAL: u32 = 64;
pub const DICT_VIRTUAL: u32 = 128;
pub const DICT_SDI: u32 = 256;
pub const DICT_MULTI_VALUE: u32 = 512;
/// `dict_index_t::nulls_equal`, in an intrinsic table: two NULLs are duplicates.
pub const DICT_NULLS_EQUAL: u32 = 1 << 30;

pub const DICT_TF_POS_COMPACT: u32 = 0;
pub const DICT_TF_POS_ZIP_SSIZE: u32 = 1;
pub const DICT_TF_POS_ATOMIC_BLOBS: u32 = 5;
pub const DICT_TF_POS_DATA_DIR: u32 = 6;
pub const DICT_TF_POS_SHARED_SPACE: u32 = 7;
pub const DICT_TF_BITS: u32 = 8;
pub const DICT_TF_COMPACT: u32 = 1;

/// The numbers of the documents that the FULLTEXT indexes of a table know, and the index of them
pub const FTS_DOC_ID: &str = "FTS_DOC_ID";
pub const FTS_DOC_ID_INDEX: &str = "FTS_DOC_ID_INDEX";

pub const DICT_TF2_TEMPORARY: u32 = 1;
pub const DICT_TF2_FTS_HAS_DOC_ID: u32 = 2;
pub const DICT_TF2_FTS: u32 = 4;
pub const DICT_TF2_FTS_ADD_DOC_ID: u32 = 8;
pub const DICT_TF2_USE_FILE_PER_TABLE: u32 = 16;
pub const DICT_TF2_DISCARDED: u32 = 32;
pub const DICT_TF2_INTRINSIC: u32 = 128;
pub const DICT_TF2_ENCRYPTION_FILE_PER_TABLE: u32 = 256;
pub const DICT_TF2_AUX: u32 = 512;
pub const DICT_TF2_RESURRECT_PREPARED: u32 = 1024;

pub const MAX_ROW_VERSION: row_version_t = 255;
pub const INVALID_ROW_VERSION: row_version_t = u16::MAX;
pub const REC_ANTELOPE_MAX_INDEX_COL_LEN: usize = 768;
pub const REC_VERSION_56_MAX_INDEX_COL_LEN: usize = 3072;
pub const DICT_ANTELOPE_MAX_INDEX_COL_LEN: usize = REC_ANTELOPE_MAX_INDEX_COL_LEN;
pub const DICT_MAX_FIXED_COL_LEN: usize = DICT_ANTELOPE_MAX_INDEX_COL_LEN;
pub const DICT_INDEX_MERGE_THRESHOLD_DEFAULT: u32 = 50;
/// A node pointer of an R-tree has the bounding box as its only key field.
pub const DICT_INDEX_SPATIAL_NODEPTR_SIZE: usize = 1;
/// Name of the clustered index of a table without a key of its own.
pub const innobase_index_reserve_name: &str = "GEN_CLUST_INDEX";

pub fn is_valid_row_version(v: row_version_t) -> bool {
    v <= MAX_ROW_VERSION
}

#[derive(Clone, Debug)]
pub struct dict_col_t {
    pub name: Arc<str>,
    pub typ: dtype_t,
    /// Position in the table's columns; virtual columns are counted on their own.
    pub ind: u16,
    /// Value in records older than the column: `None` if there is none, `Some(None)` for NULL.
    pub instant_default: Option<Option<Arc<[u8]>>>,
    pub is_visible: bool,
    /// Position in a record of the clustered index, as the dictionary stores it for tables with row versions: with bit
    /// 0x8000 set, the upper half is the position of the column's prefix in the primary key.
    pub phy_pos: Option<u32>,
    pub version_added: row_version_t,
    pub version_dropped: row_version_t,
    /// The column is part of the ordering fields of an index.
    pub ord_part: bool,
    /// Longest prefix of the column in an index; 0 if an index has the whole column.
    pub max_prefix: u32,
}

impl dict_col_t {
    pub fn new(name: &str, typ: dtype_t) -> Self {
        dict_col_t {
            name: name.into(),
            typ,
            ind: 0,
            instant_default: None,
            is_visible: true,
            phy_pos: None,
            version_added: INVALID_ROW_VERSION,
            version_dropped: INVALID_ROW_VERSION,
            ord_part: false,
            max_prefix: 0,
        }
    }

    #[inline]
    pub fn is_instant_added(&self) -> bool {
        self.version_added != INVALID_ROW_VERSION && self.version_added > 0
    }

    #[inline]
    pub fn is_instant_dropped(&self) -> bool {
        self.version_dropped != INVALID_ROW_VERSION && self.version_dropped > 0
    }

    #[inline]
    pub fn is_added_after(&self, version: row_version_t) -> bool {
        self.is_instant_added() && self.version_added > version
    }

    #[inline]
    pub fn is_dropped_in_or_before(&self, version: row_version_t) -> bool {
        self.is_instant_dropped() && self.version_dropped <= version
    }

    pub fn is_visible_in_version(&self, version: row_version_t) -> bool {
        !self.is_added_after(version) && !self.is_dropped_in_or_before(version)
    }

    #[inline]
    pub fn is_nullable(&self) -> bool {
        self.typ.is_nullable()
    }

    pub fn is_virtual(&self) -> bool {
        self.typ.is_virtual()
    }
}

#[derive(Clone, Debug)]
pub struct dict_field_t {
    pub col: dict_col_t,
    /// 0 for the whole column
    pub prefix_len: u32,
    /// 0 if the length varies
    pub fixed_len: u32,
    pub is_ascending: bool,
    /// Position among all fields that records of this index have or had.
    pub phy_pos: u16,
}

/// Of an index, for the optimizer
#[derive(Clone, Debug, Default)]
pub struct dict_index_stats_t {
    pub index_size: page_no_t,
    pub n_leaf_pages: page_no_t,
    /// `stat_n_diff_key_vals`: different values of the first 1, 2, … fields
    pub n_diff: Vec<u64>,
    /// `stat_n_sample_sizes`: how many leaf pages each of these comes from
    pub n_sample_sizes: Vec<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct dict_stats_t {
    pub initialized: bool,
    pub indexes: Vec<dict_index_stats_t>,
}

/// What changes of a table while it is in use. Versions of the table made by DDL share it.
pub struct dict_table_state {
    /// The next AUTO_INCREMENT; 0 if it is not known yet
    pub autoinc: ib_mutex_t<u64>,
    /// The greatest one that the log or the dictionary has
    pub autoinc_persisted: AtomicU64,
    pub stats: RwLock<dict_stats_t>,
    /// `stat_n_rows`: about how many rows there are
    pub n_rows: AtomicI64,
    /// `stat_modified_counter`
    pub n_modified: AtomicU64,
    /// `n_rows` and `n_modified` outlive the other statistics: those of a table without persistent ones, which an in-place ALTER does not touch.
    pub keeps_rows: AtomicBool,
    /// `stats` are newer than what is stored of them.
    pub stats_unsaved: AtomicBool,
    /// When a transaction that changed rows last committed, in seconds; 0: not since the start.
    pub update_time: AtomicI64,
    /// `sess_row_id`: the last row number of an intrinsic table
    pub sess_row_id: AtomicU64,
    /// Of a table that has or had FULLTEXT indexes
    pub fts: OnceLock<Arc<fts_t>>,
}

impl dict_table_state {
    /// What a table that is made anew keeps
    pub fn renewed(&self, fts: Option<Arc<fts_t>>) -> dict_table_state {
        let new = dict_table_state::default();
        new.update_time.store(self.update_time.load(Relaxed), Relaxed);
        if self.keeps_rows.load(Relaxed) {
            new.n_rows.store(self.n_rows.load(Relaxed), Relaxed);
            new.n_modified.store(self.n_modified.load(Relaxed), Relaxed);
            new.keeps_rows.store(true, Relaxed);
        }
        if let Some(fts) = fts {
            let _ = new.fts.set(fts);
        }
        new
    }
}

impl Default for dict_table_state {
    fn default() -> Self {
        dict_table_state {
            autoinc: ib_mutex_t::new(SYNC_DICT_AUTOINC_MUTEX, 0),
            autoinc_persisted: AtomicU64::new(0),
            stats: RwLock::default(),
            n_rows: AtomicI64::new(0),
            n_modified: AtomicU64::new(0),
            keeps_rows: AtomicBool::new(false),
            stats_unsaved: AtomicBool::new(false),
            update_time: AtomicI64::new(0),
            sess_row_id: AtomicU64::new(0),
            fts: OnceLock::new(),
        }
    }
}

impl std::fmt::Debug for dict_table_state {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dict_table_state")
    }
}

impl dict_table_state {
    pub fn n_rows(&self) -> u64 {
        self.n_rows.load(Relaxed).max(0) as u64
    }

    /// A row more or less, or a changed one
    pub fn changed(&self, n: i64) {
        self.n_rows.fetch_add(n, Relaxed);
        self.n_modified.fetch_add(1, Relaxed);
    }
}

#[derive(Clone, Default)]
pub struct VcTempl(pub Option<Arc<dyn std::any::Any + Send + Sync>>);

impl std::fmt::Debug for VcTempl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VcTempl")
    }
}

/// A table without its indexes, which hold it.
#[derive(Clone, Debug, Default)]
pub struct dict_table_def {
    pub state: Arc<dict_table_state>,
    pub id: table_id_t,
    /// `database/table`
    pub name: String,
    pub space: space_id_t,
    pub flags: u32,
    pub flags2: u32,
    /// User columns, the system columns, then the columns dropped instantly.
    pub cols: Vec<dict_col_t>,
    /// Columns of the table as it is, with the system columns, without dropped and virtual ones.
    pub n_cols: usize,
    /// `n_cols` as it was before the first instant ADD COLUMN of the first kind (before 8.0.29).
    pub n_instant_cols: usize,
    pub v_cols: Vec<dict_col_t>,
    /// `dict_v_col_t::v_indexes`: for each virtual column the indexes with it, and its place there
    pub v_indexes: Vec<Vec<(index_id_t, usize)>>,
    /// The table as the server has it, if values of virtual columns may have to be computed
    pub vc_templ: VcTempl,
    pub current_row_version: row_version_t,
    /// The place in `cols` of the AUTO_INCREMENT column
    pub autoinc_col: Option<usize>,
    /// Counts what has been said anew of `innodb_dynamic_metadata`
    pub version: u64,
    pub initial_col_count: usize,
    pub current_col_count: usize,
    pub total_col_count: usize,
    pub m_upgraded_instant: bool,
    /// `STATS_PERSISTENT`, `STATS_AUTO_RECALC`; `None`: as the server has it
    pub stats_persistent: Option<bool>,
    pub stats_auto_recalc: Option<bool>,
    /// `STATS_SAMPLE_PAGES`, 0: as the server has it
    pub stats_sample_pages: u32,
    /// The FULLTEXT indexes, which are not among those of `dict_table_t`
    pub fts_indexes: Vec<Arc<fts_index_t>>,
    /// `fts->doc_col`: the column with the numbers of the documents
    pub doc_col: Option<usize>,
}

impl dict_table_def {
    #[inline]
    pub fn is_comp(&self) -> bool {
        self.flags & DICT_TF_COMPACT != 0
    }

    pub fn has_atomic_blobs(&self) -> bool {
        self.flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 != 0
    }

    pub fn zip_ssize(&self) -> u32 {
        self.flags >> DICT_TF_POS_ZIP_SSIZE & 15
    }

    /// `dict_table_has_indexed_v_cols`
    pub fn has_indexed_v_cols(&self) -> bool {
        self.v_cols.iter().any(|c| c.ord_part)
    }

    /// `dict_max_v_field_len_store_undo`
    pub fn max_v_len_in_undo(&self, v_pos: usize) -> usize {
        let col = &self.v_cols[v_pos];
        if !self.has_atomic_blobs() {
            REC_ANTELOPE_MAX_INDEX_COL_LEN
        } else if col.typ.is_big() && col.max_prefix > 0 {
            col.max_prefix as usize
        } else {
            self.max_field_len()
        }
    }

    /// `DICT_MAX_FIELD_LEN_BY_FORMAT`
    pub fn max_field_len(&self) -> usize {
        if self.has_atomic_blobs() {
            REC_VERSION_56_MAX_INDEX_COL_LEN
        } else {
            REC_ANTELOPE_MAX_INDEX_COL_LEN - 1
        }
    }

    pub fn is_temporary(&self) -> bool {
        self.flags2 & DICT_TF2_TEMPORARY != 0
    }

    /// `dict_table_is_file_per_table`
    pub fn is_file_per_table(&self) -> bool {
        self.space != TRX_SYS_SPACE && !self.is_temporary() && self.flags >> DICT_TF_POS_SHARED_SPACE & 1 == 0
    }

    pub fn is_intrinsic(&self) -> bool {
        self.flags2 & DICT_TF2_INTRINSIC != 0
    }

    pub fn n_sys_cols(&self) -> usize {
        if self.is_intrinsic() {
            DATA_ITT_N_SYS_COLS
        } else {
            DATA_N_SYS_COLS
        }
    }

    pub fn n_user_cols(&self) -> usize {
        self.n_cols - self.n_sys_cols()
    }

    /// `get_sys_col_no`
    pub fn sys_col_no(&self, sys: u32) -> usize {
        self.n_user_cols() + sys as usize
    }

    pub fn has_row_versions(&self) -> bool {
        self.current_row_version > 0
    }

    pub fn has_instant_cols(&self) -> bool {
        self.m_upgraded_instant || self.n_instant_cols < self.n_cols
    }

    pub fn n_instant_add_cols(&self) -> usize {
        self.total_col_count - self.initial_col_count
    }

    pub fn n_instant_drop_cols(&self) -> usize {
        self.total_col_count - self.current_col_count
    }

    pub fn n_instant_added_col_v1(&self) -> usize {
        self.n_cols + self.n_instant_drop_cols() - self.n_instant_add_cols() - self.n_instant_cols
    }
}

/// What changes of an index while it is in use. Versions of the index made by DDL share it.
pub struct dict_index_state {
    /// Guards the tree above its leaves.
    pub lock: rw_lock_t,
    /// Headers of the segments of the leaves and of the other pages, as the root page has them: so nobody needs the
    /// root for a page to be given out.
    pub segs: OnceLock<[fseg_header_t; 2]>,
    /// The transaction that made the index, or the last one that changed the columns at once: older views cannot use it.
    pub trx_id: AtomicU64,
    /// `rtr_ssn`: how often pages of an R-tree were split; 0: not read from the root yet
    pub rtr_ssn: AtomicU32,
    /// Of an R-tree: the pages, by level, through which the last search for a change came. It belongs to who has X on the tree.
    pub rtr_path: Mutex<Vec<page_no_t>>,
    /// `rtr_track`: the searches that go on
    pub rtr_active: Mutex<Vec<Weak<rtr_node_path_t>>>,
}

impl Default for dict_index_state {
    fn default() -> Self {
        dict_index_state {
            lock: rw_lock_t::new(SYNC_INDEX_TREE),
            segs: OnceLock::new(),
            trx_id: AtomicU64::new(0),
            rtr_ssn: AtomicU32::new(0),
            rtr_path: Mutex::default(),
            rtr_active: Mutex::default(),
        }
    }
}

impl std::fmt::Debug for dict_index_state {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dict_index_state")
    }
}

#[derive(Clone, Debug)]
pub struct dict_index_t {
    pub state: Arc<dict_index_state>,
    /// What a redo record says of the index: see `mlog_open_and_write_index()`
    pub log_index: OnceLock<Vec<u8>>,
    pub id: index_id_t,
    pub name: String,
    pub table: Arc<dict_table_def>,
    /// Of a secondary index: the clustered one of its table
    pub clust: Option<Arc<dict_index_t>>,
    pub space: space_id_t,
    /// Root page
    pub page: page_no_t,
    pub merge_threshold: u32,
    pub typ: u32,
    /// Offset of `DB_TRX_ID` in every record, 0 if it varies.
    pub trx_id_offset: usize,
    pub n_user_defined_cols: usize,
    /// First fields that tell any two records apart.
    pub n_uniq: usize,
    /// Fields of a record of the table as it is.
    pub n_fields: usize,
    /// All fields: those of `n_fields` in logical order, then the dropped ones.
    pub fields: Vec<dict_field_t>,
    pub n_nullable: usize,
    pub n_instant_nullable: usize,
    pub instant_cols: bool,
    pub row_versions: bool,
    /// Logical position for a physical one, in tables with row versions.
    pub fields_array: Vec<u16>,
    /// Number of nullable fields in every row version.
    pub nullables: Vec<u16>,
    /// Of the clustered index: `dict_col_get_clust_pos`, the position of every column, `u16::MAX` for none
    pub clust_pos: Vec<u16>,
    /// The reference system of an R-tree; `None`: the plane without a unit
    pub rtr_srs: Option<Arc<gis::SpatialReferenceSystem>>,
}

impl dict_index_t {
    /// `table->first_index()`
    #[inline]
    pub fn clust_index(&self) -> &dict_index_t {
        self.clust.as_deref().unwrap_or(self)
    }

    #[inline]
    pub fn is_clustered(&self) -> bool {
        self.typ & DICT_CLUSTERED != 0
    }

    pub fn is_unique(&self) -> bool {
        self.typ & DICT_UNIQUE != 0
    }

    /// Whether a key with a NULL can have no duplicate
    pub fn nulls_are_distinct(&self) -> bool {
        self.typ & (DICT_CLUSTERED | DICT_NULLS_EQUAL) == 0
    }

    pub fn is_spatial(&self) -> bool {
        self.typ & DICT_SPATIAL != 0
    }

    /// An R-tree of a geographic reference system
    pub fn is_geographic(&self) -> bool {
        self.rtr_srs.as_ref().is_some_and(|s| !s.is_cartesian())
    }

    /// `dict_index_has_virtual`
    pub fn has_virtual(&self) -> bool {
        self.fields.iter().any(|f| f.col.is_virtual())
    }

    /// `dict_index_is_sec_or_ibuf`
    pub fn is_sec_or_ibuf(&self) -> bool {
        self.typ & (DICT_CLUSTERED | DICT_IBUF) != DICT_CLUSTERED
    }

    pub fn is_ibuf(&self) -> bool {
        self.typ & DICT_IBUF != 0
    }

    /// `n_def`
    pub fn n_total_fields(&self) -> usize {
        self.fields.len()
    }

    #[inline]
    pub fn get_field(&self, pos: usize) -> &dict_field_t {
        &self.fields[pos]
    }

    pub fn get_col(&self, pos: usize) -> &dict_col_t {
        &self.fields[pos].col
    }

    #[inline]
    pub fn has_instant_cols_or_row_versions(&self) -> bool {
        self.is_clustered() && (self.row_versions || self.instant_cols)
    }

    /// `dict_index_get_n_unique_in_tree`
    #[inline]
    pub fn n_unique_in_tree(&self) -> usize {
        if self.is_clustered() {
            self.n_uniq
        } else {
            self.n_fields
        }
    }

    /// `dict_index_get_n_unique_in_tree_nonleaf`
    #[inline]
    pub fn n_unique_in_tree_nonleaf(&self) -> usize {
        if self.is_spatial() {
            DICT_INDEX_SPATIAL_NODEPTR_SIZE
        } else {
            self.n_unique_in_tree()
        }
    }

    #[inline]
    pub fn get_physical_field(&self, pos: usize) -> &dict_field_t {
        &self.fields[self.get_logical_pos(pos)]
    }

    #[inline]
    pub fn get_logical_pos(&self, phy_pos: usize) -> usize {
        if self.row_versions {
            self.fields_array[phy_pos] as usize
        } else {
            phy_pos
        }
    }

    /// Where the offsets of a record have the field: `get_field_off_pos`
    #[inline]
    pub fn get_field_off_pos(&self, pos: usize) -> usize {
        if self.row_versions {
            self.fields[pos].phy_pos as usize
        } else {
            pos
        }
    }

    /// Which field of a REDUNDANT record of that version it is.
    pub fn get_field_phy_pos(&self, pos: usize, version: row_version_t) -> usize {
        let phy_pos = self.fields[pos].phy_pos as usize;
        if version == INVALID_ROW_VERSION {
            return phy_pos;
        }
        phy_pos
            - (0..phy_pos)
                .filter(|&i| self.get_physical_field(i).col.is_dropped_in_or_before(version))
                .count()
    }

    pub fn get_nullable_in_version(&self, version: row_version_t) -> usize {
        self.nullables.get(version as usize).copied().unwrap_or(0) as usize
    }

    pub fn get_nullable_before_instant_add_drop(&self) -> usize {
        if self.instant_cols {
            self.n_instant_nullable
        } else if self.row_versions {
            self.get_nullable_in_version(0)
        } else {
            self.n_nullable
        }
    }

    pub fn get_n_nullable_before(&self, nth: usize) -> usize {
        self.fields[..nth].iter().filter(|f| f.col.is_nullable()).count()
    }

    pub fn get_instant_fields(&self) -> usize {
        let t = &self.table;
        self.n_fields + t.n_instant_drop_cols() - t.n_instant_add_cols() - t.n_instant_added_col_v1()
    }

    pub fn calculate_n_instant_nullable(&self, n_fields: usize) -> usize {
        if !self.row_versions {
            return self.get_n_nullable_before(n_fields);
        }
        let f = |f: &&dict_field_t| !f.col.is_instant_added() && (f.phy_pos as usize) < n_fields && f.col.is_nullable();
        self.fields.iter().filter(f).count()
    }

    pub fn is_tuple_instant_format(&self, n_fields_in_tuple: usize) -> bool {
        if !self.has_instant_cols_or_row_versions() {
            return false;
        }
        if self.row_versions || n_fields_in_tuple >= self.n_fields {
            return true;
        }
        let has_row_id = self.name.eq_ignore_ascii_case(innobase_index_reserve_name);
        let sys_fields = self.table.n_sys_cols() - !has_row_id as usize;
        n_fields_in_tuple - sys_fields != self.table.n_instant_cols - self.table.n_sys_cols()
    }

    /// Value of the field at a physical position in records written before its column was added.
    pub fn get_nth_default(&self, phy_pos: usize) -> Option<&[u8]> {
        match &self.get_physical_field(phy_pos).col.instant_default {
            Some(d) => d.as_deref(),
            None => Some(&[]),
        }
    }

    /// `get_col_pos`: position of the field that holds column number `n`, or a prefix of it with `inc_prefix`.
    pub fn get_col_pos(&self, n: usize, inc_prefix: bool, is_virtual: bool) -> Option<usize> {
        if !inc_prefix && !is_virtual && !self.clust_pos.is_empty() {
            return self.clust_pos.get(n).filter(|&&p| p != u16::MAX).map(|&p| p as usize);
        }
        self.fields[..self.n_fields].iter().position(|f| {
            f.col.ind as usize == n && f.col.is_virtual() == is_virtual && (inc_prefix || f.prefix_len == 0)
        })
    }

    pub fn get_sys_col_pos(&self, typ: u32) -> Option<usize> {
        self.get_col_pos(self.table.sys_col_no(typ), false, false)
    }
}

/// A table with its indexes, the clustered one first.
#[derive(Clone, Debug)]
pub struct dict_table_t {
    pub def: Arc<dict_table_def>,
    pub indexes: Vec<Arc<dict_index_t>>,
}

impl std::ops::Deref for dict_table_t {
    type Target = dict_table_def;
    fn deref(&self) -> &dict_table_def {
        &self.def
    }
}

impl dict_table_t {
    pub fn first_index(&self) -> &Arc<dict_index_t> {
        &self.indexes[0]
    }
}
