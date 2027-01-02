// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0dict.cc, storage/innobase/include/dict0dict.ic.
//! Building tables and indexes in memory from what the data dictionary says of them.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

use parking_lot::{Mutex, RwLock};

use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::dict0sdi::*;
use crate::mach0data::*;
use crate::page0page::*;
use crate::page0zip::page_zip_empty_size;
use crate::rem0rec::*;
use crate::univ::*;

/// An index as the dictionary has it: the columns of its key only.
#[derive(Clone, Debug)]
pub struct IndexSpec {
    pub id: index_id_t,
    pub name: String,
    pub typ: u32,
    pub space: space_id_t,
    pub page: page_no_t,
    /// Column number (`true`: of a virtual column), prefix length or 0, ascending
    pub key: Vec<(usize, bool, u32, bool)>,
}

fn dict_index_add_col(index: &mut dict_index_t, col: &dict_col_t, prefix_len: u32, is_ascending: bool) {
    let is_mbr = index.is_spatial() && matches!(col.typ.mtype, DATA_POINT | DATA_VAR_POINT) && index.fields.is_empty();
    let mut fixed_len = if is_mbr {
        DATA_MBR_LEN as u32
    } else {
        col.typ.get_fixed_size(index.table.is_comp()) as u32
    };
    if prefix_len != 0 && fixed_len > prefix_len {
        fixed_len = prefix_len;
    }
    // Long fixed-length fields that need external storage are treated as of variable length.
    if fixed_len as usize > DICT_MAX_FIXED_COL_LEN {
        fixed_len = 0;
    }
    if col.is_nullable() && !col.is_instant_dropped() {
        index.n_nullable += 1;
    }
    let phy_pos = index.fields.len() as u16;
    index.fields.push(dict_field_t {
        col: col.clone(),
        prefix_len,
        fixed_len,
        is_ascending,
        phy_pos,
    });
}

fn key_col<'a>(table: &'a dict_table_def, k: &(usize, bool, u32, bool)) -> &'a dict_col_t {
    if k.1 { &table.v_cols[k.0] } else { &table.cols[k.0] }
}

fn dict_mem_index_create(table: &Arc<dict_table_def>, spec: &IndexSpec) -> dict_index_t {
    dict_index_t {
        state: Default::default(),
        log_index: Default::default(),
        id: spec.id,
        name: spec.name.clone(),
        table: table.clone(),
        clust: None,
        space: spec.space,
        page: spec.page,
        merge_threshold: DICT_INDEX_MERGE_THRESHOLD_DEFAULT,
        typ: spec.typ,
        trx_id_offset: 0,
        n_user_defined_cols: spec.key.len(),
        n_uniq: 0,
        n_fields: 0,
        fields: Vec::new(),
        n_nullable: 0,
        n_instant_nullable: 0,
        instant_cols: false,
        row_versions: false,
        fields_array: Vec::new(),
        nullables: Vec::new(),
        clust_pos: Vec::new(),
        rtr_srs: None,
    }
}

fn dict_index_build_internal_clust(table: &Arc<dict_table_def>, spec: &IndexSpec) -> dict_index_t {
    let mut index = dict_mem_index_create(table, spec);
    let mut indexed = vec![false; table.cols.len()];
    for k in &spec.key {
        dict_index_add_col(&mut index, &table.cols[k.0], k.2, k.3);
        indexed[k.0] |= k.2 == 0;
    }
    let unique = index.is_unique();
    index.n_uniq = index.fields.len() + !unique as usize;
    let first_sys = if unique { DATA_TRX_ID } else { DATA_ROW_ID };
    for sys in first_sys..table.n_sys_cols() as u32 {
        dict_index_add_col(&mut index, &table.cols[table.sys_col_no(sys)], 0, true);
    }
    let before = &index.fields[..index.n_uniq];
    let sizes = before.iter().map(|f| {
        if f.prefix_len > 0 {
            0
        } else {
            f.col.typ.get_fixed_size(table.is_comp())
        }
    });
    let sum: usize = sizes.clone().sum();
    if sizes.clone().all(|s| s != 0) && sum < 1 << 12 {
        index.trx_id_offset = sum;
    }
    for (i, col) in table.cols.iter().enumerate() {
        if i < table.n_user_cols() && !indexed[i] || i >= table.n_cols {
            dict_index_add_col(&mut index, col, 0, true);
        }
    }
    index.n_fields = index.fields.len();
    if table.has_row_versions() {
        index.n_fields -= table.n_instant_drop_cols();
        index.row_versions = true;
        index.fields_array = vec![0; index.fields.len()];
        for i in 0..index.fields.len() {
            let f = &index.fields[i];
            let raw = f
                .col
                .phy_pos
                .expect("a table with row versions has the physical position of every column");
            // The dictionary keeps two positions for a column of whose prefix the primary key consists.
            let pos = if f.prefix_len != 0 { raw >> 16 } else { raw & 0x7FFF } as u16;
            index.fields[i].phy_pos = pos;
            index.fields_array[pos as usize] = i as u16;
        }
    }
    index.create_nullables(table.current_row_version);
    index.n_instant_nullable = index.n_nullable;
    if table.has_instant_cols() {
        index.instant_cols = true;
        index.n_instant_nullable = index.calculate_n_instant_nullable(index.get_instant_fields());
    }
    index.clust_pos = (0..table.n_cols)
        .map(|c| index.get_col_pos(c, false, false).map_or(u16::MAX, |p| p as u16))
        .collect();
    index
}

impl dict_index_t {
    fn create_nullables(&mut self, current_row_version: row_version_t) {
        let mut n = vec![0u16; current_row_version as usize + 1];
        for f in self.fields.iter().filter(|f| f.col.is_nullable()) {
            let from = if f.col.is_instant_added() {
                f.col.version_added
            } else {
                0
            } as usize;
            let to = if f.col.is_instant_dropped() {
                f.col.version_dropped as usize
            } else {
                n.len()
            };
            n[from..to].iter_mut().for_each(|v| *v += 1);
        }
        self.nullables = n;
    }
}

fn dict_index_build_internal_non_clust(
    table: &Arc<dict_table_def>,
    clust: &Arc<dict_index_t>,
    spec: &IndexSpec,
) -> dict_index_t {
    let mut index = dict_mem_index_create(table, spec);
    index.clust = Some(clust.clone());
    let mut indexed = vec![false; table.cols.len()];
    for k in &spec.key {
        dict_index_add_col(&mut index, key_col(table, k), k.2, k.3);
        if !k.1 && k.2 == 0 {
            indexed[k.0] = true;
        }
    }
    for f in &clust.fields[..clust.n_uniq] {
        if !indexed[f.col.ind as usize] || index.is_spatial() {
            dict_index_add_col(&mut index, &f.col, f.prefix_len, f.is_ascending);
        }
    }
    index.n_fields = index.fields.len();
    index.n_uniq = if index.is_unique() {
        spec.key.len()
    } else {
        index.n_fields
    };
    index.n_instant_nullable = index.n_nullable;
    index
}

/// `dict_table_add_system_columns`
pub fn dict_table_add_system_columns(table: &mut dict_table_def) {
    let sys = [
        ("DB_ROW_ID", DATA_ROW_ID, 6),
        ("DB_TRX_ID", DATA_TRX_ID, 6),
        ("DB_ROLL_PTR", DATA_ROLL_PTR, 7),
    ];
    for (name, prtype, len) in sys.into_iter().take(table.n_sys_cols()) {
        let mut c = dict_col_t::new(name, dtype_t::new(DATA_SYS, prtype | DATA_NOT_NULL, len));
        c.is_visible = false;
        table.cols.push(c);
    }
    table.n_cols = table.cols.len();
}

/// Makes a table of its definition (columns complete, with system and dropped ones) and its indexes, the clustered one
/// first. Full-text indexes are kept out: they have no tree of their own.
pub fn dict_table_build(mut def: dict_table_def, specs: &[IndexSpec]) -> dict_table_t {
    for (i, c) in def.cols.iter_mut().enumerate() {
        c.ind = i as u16;
    }
    for (i, c) in def.v_cols.iter_mut().enumerate() {
        c.ind = i as u16;
    }
    // Ordering fields are those of the keys as declared, and what the clustered key adds to secondary ones.
    let clust_key = specs[0].key.clone();
    def.v_indexes = vec![Vec::new(); def.v_cols.len()];
    for spec in &specs[1..] {
        for (i, k) in spec.key.iter().enumerate().filter(|(_, k)| k.1) {
            def.v_indexes[k.0].push((spec.id, i));
        }
    }
    for (n, spec) in specs.iter().enumerate() {
        let add = if n > 0 && spec.typ & DICT_UNIQUE == 0 {
            &clust_key[..]
        } else {
            &[]
        };
        for k in spec.key.iter().chain(add) {
            let col = if k.1 { &mut def.v_cols[k.0] } else { &mut def.cols[k.0] };
            if DATA_GEOMETRY_MTYPE(col.typ.mtype) {
                // Other indexes than spatial ones have a prefix. MySQL takes it only if the spatial one comes later, and else logs for the undo no
                // more than the rectangle of a long value, so that purge cannot find the entry in the other index.
                col.max_prefix = col.max_prefix.max(k.2);
                col.ord_part = true;
            } else if !col.ord_part {
                col.max_prefix = k.2;
                col.ord_part = true;
            } else if k.2 == 0 {
                col.max_prefix = 0;
            } else if col.max_prefix != 0 {
                col.max_prefix = col.max_prefix.max(k.2);
            }
        }
    }
    if specs[0].typ & DICT_UNIQUE == 0 {
        let row_id = def.sys_col_no(DATA_ROW_ID);
        def.cols[row_id].ord_part = true;
    }
    let def = Arc::new(def);
    let clust = Arc::new(dict_index_build_internal_clust(&def, &specs[0]));
    let others: Vec<_> = specs[1..]
        .iter()
        .map(|s| Arc::new(dict_index_build_internal_non_clust(&def, &clust, s)))
        .collect();
    let mut indexes = vec![clust];
    indexes.extend(others);
    dict_table_t { def, indexes }
}

/// `dict_index_copy_types`
pub fn dict_index_copy_types(tuple: &mut dtuple_t, index: &dict_index_t, n_fields: usize) {
    for i in 0..n_fields {
        let mut t = if index.is_ibuf() {
            dtype_t::new(DATA_BINARY, 0, 0)
        } else {
            index.get_col(i).typ
        };
        t.prtype &= !DATA_VIRTUAL;
        if index.is_spatial() && DATA_GEOMETRY_MTYPE(t.mtype) {
            t.prtype |= DATA_GIS_MBR;
        }
        tuple.fields[i].typ = t;
    }
}

/// `get_field_max_size`: longest stored form of a field in a record, with its length in the header of a COMPACT one.
/// `pos` is its position in the index.
fn get_field_max_size(index: &dict_index_t, pos: usize) -> usize {
    let field = index.get_field(pos);
    let typ = &field.col.typ;
    if field.fixed_len != 0 {
        return field.fixed_len as usize;
    }
    if index.is_spatial() && typ.mtype == DATA_GEOMETRY {
        return DATA_MBR_LEN + 1;
    }
    let mut max = typ.get_max_size();
    let mut ext = if typ.is_big() { 2 } else { 1 };
    if field.prefix_len != 0 {
        max = max.min(field.prefix_len as usize);
    } else if pos >= index.n_unique_in_tree()
        && max > BTR_EXTERN_LOCAL_STORED_MAX_SIZE
        && typ.is_big()
        && index.is_clustered()
    {
        let local = BTR_EXTERN_FIELD_REF_SIZE + DICT_ANTELOPE_MAX_INDEX_COL_LEN;
        if index.table.has_atomic_blobs() {
            (max, ext) = (BTR_EXTERN_LOCAL_STORED_MAX_SIZE, 1);
        } else if max > local {
            (max, ext) = (local, 2);
        }
    }
    max.saturating_add(if index.table.is_comp() { ext } else { 0 })
}

/// `legacy_get_field_max_size`: as MySQL has it in a long-term release, without the length of a field that varies.
fn legacy_get_field_max_size(index: &dict_index_t, pos: usize) -> usize {
    let field = index.get_field(pos);
    let typ = &field.col.typ;
    let comp = index.table.is_comp();
    let fixed = typ.get_fixed_size(comp);
    if fixed != 0 && field.fixed_len != 0 {
        return fixed;
    }
    let max = typ.get_max_size();
    let external = field.prefix_len == 0 && max > BTR_EXTERN_LOCAL_STORED_MAX_SIZE && index.is_clustered();
    match max {
        _ if !comp => 0,
        _ if external && index.table.has_atomic_blobs() => 1,
        ..256 => 1,
        _ => 2,
    }
}

/// `dict_index_too_big_for_tree`: whether two records of the greatest length do not fit in a page
pub fn dict_index_too_big_for_tree(index: &dict_index_t) -> bool {
    if index.typ & DICT_FTS != 0 {
        return false;
    }
    let comp = index.table.is_comp();
    // `get_permissible_max_size`
    let (most, most_ptr) = match (srv_page_size(), index.table.zip_size()) {
        (UNIV_PAGE_SIZE_MAX, _) => (REC_MAX_DATA_SIZE - 1, REC_MAX_DATA_SIZE - 1),
        (page_size, 1..) if index.table.zip_size() < page_size => {
            let most = page_zip_empty_size(index.n_fields, index.table.zip_size()).saturating_sub(1);
            (most, most / 2)
        }
        (page_size, _) => {
            let most = page_get_free_space_of_empty(page_size, comp) / 2;
            (most, most)
        }
    };
    let mut size = if comp {
        REC_N_NEW_EXTRA_BYTES + UT_BITS_IN_BYTES(index.n_nullable)
    } else {
        REC_N_OLD_EXTRA_BYTES + 2 * index.n_fields
    };
    size += usize::from(index.row_versions);
    (0..index.n_fields).any(|i| {
        size += legacy_get_field_max_size(index, i);
        size >= most || i + 1 == index.n_unique_in_tree_nonleaf() && size + REC_NODE_PTR_SIZE >= most_ptr
    })
}

/// `dict_index_calc_min_rec_len`
pub fn dict_index_calc_min_rec_len(index: &dict_index_t) -> usize {
    let (comp, n) = (index.table.is_comp(), index.n_fields);
    let sizes = (0..n).map(|i| index.get_col(i).typ.get_fixed_size(comp));
    if comp {
        let of_length = |i| match index.get_col(i).typ.len {
            0..128 => 1,
            _ => 2,
        };
        let all: usize = sizes
            .enumerate()
            .map(|(i, size)| if size == 0 { of_length(i) } else { size })
            .sum();
        return REC_N_NEW_EXTRA_BYTES + all + UT_BITS_IN_BYTES(index.n_nullable);
    }
    let all: usize = sizes.sum();
    all + if all > 127 { 2 * n } else { n } + REC_N_OLD_EXTRA_BYTES
}

/// `dict_index_node_ptr_max_size`
pub fn dict_index_node_ptr_max_size(index: &dict_index_t) -> usize {
    if index.is_ibuf() {
        return srv_page_size() / 8 * 3 + 512;
    }
    let head = if index.table.is_comp() {
        4 + 1 + REC_N_NEW_EXTRA_BYTES + UT_BITS_IN_BYTES(index.n_nullable)
    } else {
        4 + 2 + REC_N_OLD_EXTRA_BYTES + 2 * index.n_fields
    };
    let n = index.n_unique_in_tree_nonleaf();
    (0..n).fold(head, |sum, i| sum.saturating_add(get_field_max_size(index, i)))
}

/// Makes in `tuple` the node pointer to page `page_no`, whose first record is `rec`.
pub fn dict_index_build_node_ptr(
    index: &dict_index_t,
    p: &[u8],
    rec: usize,
    page_no: page_no_t,
    level: usize,
) -> dtuple_t {
    let n_unique = if index.is_ibuf() {
        rec_get_n_fields_old_raw(p, rec) - (level > 0) as usize
    } else {
        index.n_unique_in_tree_nonleaf()
    };
    let mut tuple = dtuple_t::new(n_unique + 1);
    dict_index_copy_types(&mut tuple, index, n_unique);
    rec_copy_prefix_to_dtuple(&mut tuple, p, rec, index, n_unique);
    let mut buf = [0; 4];
    mach_write_to_4(&mut buf, 0, page_no);
    tuple.fields[n_unique].typ = dtype_t::new(DATA_SYS_CHILD, DATA_NOT_NULL, 4);
    tuple.set_field(n_unique, Some(&buf));
    tuple.n_fields_cmp = n_unique;
    tuple.info_bits |= REC_STATUS_NODE_PTR;
    tuple
}

/// `dict_index_build_data_tuple`
pub fn dict_index_build_data_tuple(index: &dict_index_t, p: &[u8], rec: usize, n_fields: usize) -> dtuple_t {
    let mut tuple = dtuple_t::new(n_fields);
    dict_index_copy_types(&mut tuple, index, n_fields);
    rec_copy_prefix_to_dtuple(&mut tuple, p, rec, index, n_fields);
    tuple
}

/// The index of a redo record (`mlog_parse_index_v1`): `n` fields without names, those with a known place in `phy`.
pub(crate) fn dict_index_build_for_recovery(
    cols: Vec<dict_col_t>,
    mut phy: Vec<Option<u16>>,
    n: usize,
    n_uniq: usize,
    inst_cols: usize,
    is_comp: bool,
    is_versioned: bool,
) -> Option<Arc<dict_index_t>> {
    let count = |f: fn(&dict_col_t) -> bool| cols.iter().filter(|c| f(c)).count();
    let (n_added, n_dropped) = (
        count(dict_col_t::is_instant_added),
        count(dict_col_t::is_instant_dropped),
    );
    let versions = cols.iter().flat_map(|c| [c.version_added, c.version_dropped]);
    let mut def = dict_table_def {
        flags: is_comp as u32 * DICT_TF_COMPACT,
        n_cols: n + DATA_N_SYS_COLS - n_dropped,
        current_row_version: versions.filter(|&v| v != INVALID_ROW_VERSION).max().unwrap_or(0),
        initial_col_count: n - n_added,
        current_col_count: n - n_dropped,
        total_col_count: n,
        m_upgraded_instant: inst_cols > 0,
        ..Default::default()
    };
    def.n_instant_cols = if inst_cols > 0 {
        inst_cols + DATA_N_SYS_COLS
    } else {
        def.n_cols
    };
    let clustered = n_uniq != n || is_versioned || inst_cols > 0;
    let spec = IndexSpec {
        id: 0,
        name: String::new(),
        typ: if clustered { DICT_CLUSTERED } else { 0 },
        space: 0,
        page: 0,
        key: Vec::new(),
    };
    let version = def.current_row_version;
    let mut index = dict_mem_index_create(&Arc::new(def), &spec);
    index.n_uniq = n_uniq;
    for c in &cols {
        dict_index_add_col(&mut index, c, 0, true);
    }
    index.n_fields = n - n_dropped;
    if is_versioned {
        let mut taken = vec![false; n];
        for &p in phy.iter().flatten() {
            *taken.get_mut(p as usize)? = true;
        }
        let mut shift = 0isize;
        for (i, p) in phy.iter_mut().enumerate() {
            if p.is_some() {
                shift -= (cols[i].is_instant_added() && !cols[i].is_instant_dropped()) as isize;
                continue;
            }
            let mut pos = i.checked_add_signed(shift)?;
            while *taken.get(pos)? {
                pos += 1;
            }
            taken[pos] = true;
            *p = Some(pos as u16);
        }
        index.row_versions = true;
        index.fields_array = vec![0; n];
        for (i, p) in phy.iter().enumerate() {
            let p = (*p)?;
            index.fields[i].phy_pos = p;
            index.fields_array[p as usize] = i as u16;
        }
    }
    if clustered && (is_versioned || inst_cols > 0) {
        index.create_nullables(version);
    }
    index.n_instant_nullable = index.n_nullable;
    if inst_cols > 0 {
        index.instant_cols = true;
        index.n_instant_nullable = index.calculate_n_instant_nullable(index.get_instant_fields());
    }
    Some(Arc::new(index))
}

/// Finds or makes the table with that number, for undo records of tables that nobody has opened: `Ok(None)` if it is gone.
pub type dict_table_loader = Box<dyn Fn(table_id_t) -> DbResult<Option<Arc<dict_table_t>>> + Send + Sync>;

/// `dict_sys_t`: the tables in use, by number
#[derive(Default)]
pub struct dict_sys_t {
    tables: RwLock<HashMap<table_id_t, Arc<dict_table_t>>>,
    loader: RwLock<Option<dict_table_loader>>,
    /// What is known of tables that were renamed or changed, until they are opened again
    renamed: Mutex<HashMap<table_id_t, Arc<dict_table_state>>>,
    /// `dict_operation_lock`: purge holds it shared while it works on a row, who drops or renames a table exclusively.
    pub operation_lock: RwLock<()>,
}

static DICT_SYS: LazyLock<dict_sys_t> = LazyLock::new(dict_sys_t::default);

pub fn dict_sys() -> &'static dict_sys_t {
    &DICT_SYS
}

impl dict_sys_t {
    pub fn set_loader(&self, loader: Option<dict_table_loader>) {
        *self.loader.write() = loader;
    }

    /// `dict_table_add_to_cache`. A newer version of the table takes the place of the old one.
    pub fn add(&self, table: Arc<dict_table_t>) {
        self.renamed.lock().remove(&table.id);
        self.tables.write().insert(table.id, table);
    }

    /// `dict_table_remove_from_cache`
    pub fn remove(&self, id: table_id_t) {
        self.renamed.lock().remove(&id);
        self.tables.write().remove(&id);
    }

    /// `dict_table_rename_in_cache`: the next one that is made of the table gets its state.
    pub fn rename(&self, table: &dict_table_t) {
        self.remove(table.id);
        self.renamed.lock().insert(table.id, table.state.clone());
    }

    /// Removes a table that will be made anew from the dictionary; the time of its last change is kept.
    pub fn evict(&self, id: table_id_t) {
        let open = self.get(id).map(|t| t.state.clone());
        let state = open.or_else(|| self.renamed.lock().get(&id).cloned());
        self.remove(id);
        let time = state.map_or(0, |s| s.update_time.load(Relaxed));
        if time != 0 {
            let state = dict_table_state::default();
            state.update_time.store(time, Relaxed);
            self.renamed.lock().insert(id, Arc::new(state));
        }
    }

    /// For who makes a table: that of one renamed or changed meanwhile, or a new one
    pub fn state_of(&self, id: table_id_t) -> Arc<dict_table_state> {
        self.renamed.lock().get(&id).cloned().unwrap_or_default()
    }

    pub fn clear(&self) {
        self.renamed.lock().clear();
        self.tables.write().clear();
        *self.loader.write() = None;
    }

    pub fn get(&self, id: table_id_t) -> Option<Arc<dict_table_t>> {
        self.tables.read().get(&id).cloned()
    }

    /// Those of all sessions, in the order in which they were made
    pub fn temporary_tables(&self) -> Vec<Arc<dict_table_t>> {
        let mut all: Vec<_> = self
            .tables
            .read()
            .values()
            .filter(|t| t.is_temporary())
            .cloned()
            .collect();
        all.sort_unstable_by_key(|t| t.id);
        all
    }

    /// `dd_table_open_on_id`
    pub fn open_on_id(&self, id: table_id_t) -> DbResult<Option<Arc<dict_table_t>>> {
        if let Some(t) = self.get(id) {
            return Ok(Some(t));
        }
        if id >= DICT_SDI_TABLE_ID_BASE {
            return dict_sdi_get_table(id as space_id_t);
        }
        let loaded = match self.loader.read().as_ref().map_or(Ok(None), |l| l(id)) {
            // `ibd_file_missing`: it is being dropped.
            Err(dberr_t::DB_CANNOT_OPEN_FILE) => None,
            loaded => loaded?,
        };
        let Some(t) = loaded else { return Ok(None) };
        self.renamed.lock().remove(&id);
        Ok(Some(self.tables.write().entry(id).or_insert(t).clone()))
    }
}

const ZIP_PAD_ROUND_LEN: u32 = 128;
const ZIP_PAD_SUCCESSFUL_ROUND_LIMIT: u32 = 5;
const ZIP_PAD_INCR: u64 = 128;
/// `innodb_compression_failure_threshold_pct`, `innodb_compression_pad_pct_max`
pub static zip_failure_threshold_pct: AtomicU64 = AtomicU64::new(5);
pub static zip_pad_max: AtomicU64 = AtomicU64::new(50);

/// `dict_index_zip_success`, `dict_index_zip_failure`, `dict_index_zip_pad_update`
pub fn dict_index_zip_done(index: &dict_index_t, ok: bool) {
    let threshold = zip_failure_threshold_pct.load(Relaxed);
    if threshold == 0 {
        return;
    }
    let info = &index.state.zip_pad;
    let mut counts = info.counts.lock();
    if ok {
        counts.0 += 1;
    } else {
        counts.1 += 1;
    }
    let total = counts.0 + counts.1;
    if total < ZIP_PAD_ROUND_LEN {
        return;
    }
    let fail_pct = u64::from(counts.1 * 100 / total);
    (counts.0, counts.1) = (0, 0);
    let pad = info.pad.load(Relaxed);
    if fail_pct > threshold {
        if pad + ZIP_PAD_INCR < srv_page_size() as u64 * zip_pad_max.load(Relaxed) / 100 {
            info.pad.store(pad + ZIP_PAD_INCR, Relaxed);
        }
        counts.2 = 0;
    } else {
        counts.2 += 1;
        if counts.2 >= ZIP_PAD_SUCCESSFUL_ROUND_LIMIT && pad > 0 {
            info.pad.store(pad - ZIP_PAD_INCR, Relaxed);
            counts.2 = 0;
        }
    }
}

/// `dict_index_zip_pad_optimal_page_size`
pub fn dict_index_zip_pad_optimal_page_size(index: &dict_index_t) -> usize {
    let size = srv_page_size();
    if zip_failure_threshold_pct.load(Relaxed) == 0 {
        return size;
    }
    let least = size * (100 - zip_pad_max.load(Relaxed) as usize) / 100;
    (size - index.state.zip_pad.pad.load(Relaxed) as usize).max(least)
}
