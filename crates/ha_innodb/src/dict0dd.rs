// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0dd.cc, storage/innobase/handler/ha_innodb.cc
// (get_innobase_type_from_mysql_type, get_extra_columns_and_keys).

//! Between the tables of the data dictionary and those of InnoDB.

use crate::hton::is_array;
use dd::{
    Column, ColumnHidden, EnumColumnTypes as T, EnumIndexAlgorithm, EnumIndexElementOrder, EnumIndexType,
    EnumRowFormat, Index, IndexElement, Table,
};
use handler::{MAX_DATETIME_WIDTH, MAX_TIME_WIDTH};
use innodb::data0type::*;
use innodb::db0err::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::page0zip::PAGE_ZIP_SSIZE_MAX;
use innodb::univ::*;
use mysys::my_decimal::{DECIMAL_MAX_PRECISION, my_decimal_length_to_precision};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

/// `get_innobase_type_from_mysql_type`, and the length and precise type that go with it
pub(crate) fn column_type(c: &Column) -> DbResult<dtype_t> {
    let coll = c.collation_id as u32;
    let chars = c.char_length as u32;
    let bin = coll == DATA_MYSQL_BINARY_CHARSET_COLL;
    // `fill_dict_dropped_column`: of a dropped column the dictionary has only the length in characters and the scale.
    let dropped = c.se_private_data.exists("version_dropped");
    let frac = |width: u32| match dropped {
        true => chars.saturating_sub(width + 1),
        false => c.datetime_precision,
    };
    let precision = match dropped {
        true => my_decimal_length_to_precision(chars, c.numeric_scale, c.is_unsigned).min(DECIMAL_MAX_PRECISION as u32),
        false => c.numeric_precision,
    };
    let text = |b, latin1, other| match coll {
        _ if bin => b,
        8 => latin1,
        _ => other,
    };
    let (mut unsigned, mut binary, mut long) = (c.is_unsigned, true, false);
    let n = c.elements.len() as u32;
    // Main type, length, `enum_field_types`
    let (mtype, len, mysql) = match c.type_ {
        T::Tiny => (DATA_INT, 1, 1),
        T::Short => (DATA_INT, 2, 2),
        T::Long => (DATA_INT, 4, 3),
        T::Float => (DATA_FLOAT, 4, 4),
        T::Double => (DATA_DOUBLE, 8, 5),
        T::Longlong => (DATA_INT, 8, 8),
        T::Int24 => (DATA_INT, 3, 9),
        T::Year => (DATA_INT, 1, 13),
        T::Newdate | T::Date => (DATA_INT, 3, 10),
        T::Timestamp2 => (DATA_FIXBINARY, 4 + frac(MAX_DATETIME_WIDTH).div_ceil(2), 7),
        T::Datetime2 => (DATA_FIXBINARY, 5 + frac(MAX_DATETIME_WIDTH).div_ceil(2), 12),
        T::Time2 => (DATA_FIXBINARY, 3 + frac(MAX_TIME_WIDTH).div_ceil(2), 11),
        T::Newdecimal => (DATA_FIXBINARY, decimal_bin_size(precision, c.numeric_scale), 246),
        T::Bit => (DATA_FIXBINARY, chars.div_ceil(8), 16),
        T::Enum | T::Set => {
            (unsigned, binary) = (true, false);
            let set = match n.div_ceil(8) {
                b @ 0..=4 => b.max(1),
                _ => 8,
            };
            let len = if c.type_ == T::Set { set } else { 1 + (n > 255) as u32 };
            (DATA_INT, len, 254)
        }
        T::Varchar => {
            (long, binary) = (chars > 255, bin);
            (text(DATA_BINARY, DATA_VARCHAR, DATA_VARMYSQL), chars, 15)
        }
        T::String => {
            binary = bin;
            (text(DATA_FIXBINARY, DATA_CHAR, DATA_MYSQL), chars, 254)
        }
        T::Geometry => (DATA_GEOMETRY, 12, 255),
        T::TinyBlob | T::Blob | T::MediumBlob | T::LongBlob | T::Json | T::Vector => {
            binary = bin;
            let len = match c.type_ {
                T::TinyBlob => 9,
                T::Blob => 10,
                T::MediumBlob => 11,
                _ => 12,
            };
            (DATA_BLOB, len, 252)
        }
        _ => return Err(dberr_t::DB_UNSUPPORTED),
    };
    let flag = |on: bool, f| if on { f } else { 0 };
    let mut prtype = mysql
        | flag(!c.is_nullable, DATA_NOT_NULL)
        | flag(unsigned, DATA_UNSIGNED)
        | flag(binary, DATA_BINARY_TYPE)
        | flag(long, DATA_LONG_TRUE_VARCHAR)
        | flag(c.is_virtual, DATA_VIRTUAL);
    if dtype_is_string_type(mtype) {
        prtype = dtype_form_prtype(prtype, coll);
    }
    Ok(dtype_t::new(mtype, prtype, len))
}

fn decimal_bin_size(precision: u32, scale: u32) -> u32 {
    const DIG2BYTES: [u32; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];
    let int = precision - scale;
    int / 9 * 4 + DIG2BYTES[int as usize % 9] + scale / 9 * 4 + DIG2BYTES[scale as usize % 9]
}

fn is_sys_col(name: &str) -> Option<u32> {
    ["DB_ROW_ID", "DB_TRX_ID", "DB_ROLL_PTR"]
        .iter()
        .position(|n| *n == name)
        .map(|n| n as u32)
}

fn unhex(s: &str) -> Vec<u8> {
    let digit = |b: u8| (b as char).to_digit(16).unwrap_or(0) as u8;
    s.as_bytes()
        .as_chunks()
        .0
        .iter()
        .map(|[a, b]| digit(*a) << 4 | digit(*b))
        .collect()
}

/// `dd_tablespace_get_id` of the index that has the rows
pub(crate) fn dd_space_id(t: &Table) -> Option<space_id_t> {
    t.indexes.first()?.se_private_data.get("space_id")
}

/// `dict_tf_set`, without the place of the table
pub(crate) fn dict_tf_of(t: &Table) -> u32 {
    let dynamic = DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS;
    match t.row_format {
        EnumRowFormat::Redundant => 0,
        EnumRowFormat::Compact => DICT_TF_COMPACT,
        EnumRowFormat::Compressed => {
            // 1 is a page of 1 KiB. Without a valid KEY_BLOCK_SIZE it is half the greatest.
            let most = (srv_page_size().ilog2() - 9).min(PAGE_ZIP_SSIZE_MAX as u32);
            let kbs: u32 = t.options.get("key_block_size").unwrap_or(0);
            let ssize = match kbs.is_power_of_two() {
                true if kbs.ilog2() < most => kbs.ilog2() + 1,
                _ => most - 1,
            };
            dynamic | ssize << DICT_TF_POS_ZIP_SSIZE
        }
        _ => dynamic,
    }
}

/// `dd_fill_dict_table`: the table as InnoDB works with it, from the dictionary's object with InnoDB's private data
pub fn dd_fill_dict_table(t: &Table) -> DbResult<dict_table_t> {
    let bad = dberr_t::DB_CORRUPTION;
    let mut flags = dict_tf_of(t);
    let space = dd_space_id(t).ok_or(bad)?;
    // `dd_tablespace_is_implicit`: a table that shares its tablespace names it in the dictionary.
    if t.tablespace_id.0 != dd::INVALID_OBJECT_ID {
        flags |= 1 << DICT_TF_POS_SHARED_SPACE;
    }
    let mut def = dict_table_def {
        state: dict_sys().state_of(t.se_private_id),
        id: t.se_private_id,
        version: t.se_private_data.get("version").unwrap_or(0),
        name: format!("{}/{}", t.schema_ref, t.name),
        space,
        flags,
        flags2: match space {
            innodb::fsp0types::SRV_TMP_SPACE_ID => DICT_TF2_TEMPORARY,
            _ if t.tablespace_id.0 != dd::INVALID_OBJECT_ID => 0,
            _ => DICT_TF2_USE_FILE_PER_TABLE,
        },
        stats_persistent: t.options.get::<i32>("stats_persistent").map(|v| v != 0),
        stats_auto_recalc: t
            .options
            .get::<i32>("stats_auto_recalc")
            .filter(|v| *v != 0)
            .map(|v| v == 1),
        stats_sample_pages: t.options.get("stats_sample_pages").unwrap_or(0),
        ..Default::default()
    };
    let mut dropped = Vec::new();
    let mut sys_pos = [None; 3];
    // Where the columns of the dictionary went: number, and whether it is virtual
    let mut place = Vec::new();
    for c in &t.columns {
        let p = &c.se_private_data;
        let phy_pos = p.get::<u32>("physical_pos");
        if let Some(n) = is_sys_col(&c.name) {
            sys_pos[n as usize] = phy_pos;
            place.push(None);
            continue;
        }
        if c.is_se_hidden() && c.name == FTS_DOC_ID {
            def.flags2 |= DICT_TF2_FTS_HAS_DOC_ID;
        }
        let mut col = dict_col_t::new(&c.name, column_type(c)?);
        col.phy_pos = phy_pos;
        col.version_added = p.get("version_added").unwrap_or(INVALID_ROW_VERSION);
        col.version_dropped = p.get("version_dropped").unwrap_or(INVALID_ROW_VERSION);
        if p.exists("default_null") {
            col.instant_default = Some(None);
        } else if let Some(d) = p.get_str("default") {
            col.instant_default = Some(Some(unhex(d).into()));
        }
        if c.is_auto_increment {
            def.autoinc_col = Some(def.cols.len());
        }
        if c.is_virtual {
            place.push(Some((def.v_cols.len(), true)));
            def.v_cols.push(col);
        } else if col.is_instant_dropped() {
            place.push(None);
            dropped.push(col);
        } else {
            place.push(Some((def.cols.len(), false)));
            def.cols.push(col);
        }
    }
    let all = || def.cols.iter().chain(&dropped);
    let versions = all().flat_map(|c| [c.version_added, c.version_dropped]);
    let version = versions.filter(|v| *v != INVALID_ROW_VERSION).max().unwrap_or(0);
    let counts = (all().filter(|c| !c.is_instant_added()).count(), all().count());
    def.current_row_version = version;
    (def.initial_col_count, def.total_col_count) = counts;
    def.current_col_count = def.cols.len();
    dict_table_add_system_columns(&mut def);
    for (i, pos) in sys_pos.into_iter().enumerate() {
        let n = def.sys_col_no(i as u32);
        def.cols[n].phy_pos = pos;
    }
    def.n_instant_cols = def.n_cols;
    if let Some(n) = t.se_private_data.get::<usize>("instant_col") {
        // The kind of instant ADD COLUMN from before 8.0.29
        def.m_upgraded_instant = true;
        def.n_instant_cols = n + def.n_sys_cols();
    }
    def.cols.extend(dropped);
    let mut specs = Vec::new();
    for ix in &t.indexes {
        let typ = match ix.type_ {
            EnumIndexType::Primary | EnumIndexType::Unique => DICT_UNIQUE,
            EnumIndexType::Multiple => 0,
            EnumIndexType::Fulltext => {
                def.flags2 |= DICT_TF2_FTS;
                continue;
            }
            EnumIndexType::Spatial => DICT_SPATIAL,
        };
        let mut key = Vec::new();
        let mut row_id = false;
        for e in &ix.elements {
            let c = t.columns.get(e.column_opx as usize).ok_or(bad)?;
            // `dd_fill_one_dict_index`: the key of this index is a column that only the engine sees.
            let is_doc_id = ix.name == FTS_DOC_ID_INDEX && key.is_empty() && c.name == FTS_DOC_ID;
            if e.hidden && !is_doc_id {
                row_id |= key.is_empty() && is_sys_col(&c.name) == Some(DATA_ROW_ID);
                continue;
            }
            let (n, is_virtual) = place[e.column_opx as usize].ok_or(bad)?;
            let col = if is_virtual { &def.v_cols[n] } else { &def.cols[n] };
            let whole = !dtype_is_string_type(col.typ.mtype) || col.typ.mtype != DATA_BLOB && e.length >= col.typ.len;
            let asc = e.order != EnumIndexElementOrder::Desc;
            key.push((n, is_virtual, if whole { 0 } else { e.length }, asc));
        }
        let of_virtual = if key.iter().any(|k| k.1) { DICT_VIRTUAL } else { 0 };
        let of_array = if ix.elements.iter().any(|e| is_array(t, e)) {
            DICT_MULTI_VALUE
        } else {
            0
        };
        let private = &ix.se_private_data;
        specs.push(IndexSpec {
            id: private.get("id").ok_or(bad)?,
            name: if row_id {
                innobase_index_reserve_name.into()
            } else {
                ix.name.clone()
            },
            typ: match (specs.is_empty(), row_id) {
                (true, true) => DICT_CLUSTERED,
                (true, false) => DICT_CLUSTERED | DICT_UNIQUE,
                _ => typ | of_virtual | of_array,
            },
            space,
            page: private.get("root").ok_or(bad)?,
            key,
        });
    }
    if specs.is_empty() {
        return Err(bad);
    }
    if specs.iter().flat_map(|s| &s.key).any(|k| k.1) {
        def.vc_templ = VcTempl(Some(Arc::new(t.clone())));
    }
    let mut table = dict_table_build(def, &specs);
    for ix in &t.indexes {
        let p = &ix.se_private_data;
        let id = p.get::<index_id_t>("id");
        if let Some(srs) = rtr_srs(t, ix)
            && let Some(i) = table.indexes.iter_mut().find(|i| Some(i.id) == id)
        {
            Arc::get_mut(i).expect("nobody else has it yet").rtr_srs = Some(srs);
        }
        if let (Some(trx_id), Some(i)) = (p.get("trx_id"), table.indexes.iter().find(|i| Some(i.id) == id)) {
            i.state.trx_id.store(trx_id, Relaxed);
        }
    }
    Ok(table)
}

/// The reference system of a spatial index. Of a column without one, or that has number 0, there is none.
pub(crate) fn rtr_srs(t: &Table, ix: &dd::Index) -> Option<Arc<gis::SpatialReferenceSystem>> {
    if ix.type_ != EnumIndexType::Spatial {
        return None;
    }
    let srid = t.columns.get(ix.elements.first()?.column_opx as usize)?.srs_id.0?;
    if srid == 0 {
        return None;
    }
    let definition = dd::SpatialReferenceSystem::find(srid)?.definition;
    gis::SpatialReferenceSystem::parse(srid, definition.as_bytes())
        .ok()
        .map(Arc::new)
}

fn hidden_column(t: &mut Table, name: &str, len: u32, typ: T) -> u32 {
    let n = t.columns.len() as u32;
    t.columns.push(Column {
        name: name.into(),
        type_: typ,
        is_nullable: false,
        hidden: ColumnHidden::HiddenSe,
        ordinal_position: n + 1,
        char_length: len as u64,
        numeric_scale_null: false,
        collation_id: DATA_MYSQL_BINARY_CHARSET_COLL as u64,
        ..Default::default()
    });
    n
}

fn hidden_element(ix: &mut Index, column: u32) {
    let ordinal_position = ix.elements.len() as u32 + 1;
    ix.elements.push(IndexElement {
        ordinal_position,
        hidden: true,
        column_opx: column,
        ..Default::default()
    });
}

/// `ha_innobase::get_extra_columns_and_keys`: the system columns, the clustered index of a table that has no key fit for it,
/// and the fields that each index has beside those of its key
pub fn get_extra_columns_and_keys(t: &mut Table) {
    if t.columns.iter().any(|c| c.name == "DB_TRX_ID") {
        return;
    }
    let has_key = t.indexes.first().is_some_and(|i| i.can_be_primary(&t.columns));
    if !has_key {
        let row_id = hidden_column(t, "DB_ROW_ID", DATA_ROW_ID_LEN as u32, T::Int24);
        let mut primary = Index {
            name: "PRIMARY".into(),
            hidden: true,
            type_: EnumIndexType::Unique,
            algorithm: EnumIndexAlgorithm::Btree,
            engine: t.engine.clone(),
            ..Default::default()
        };
        hidden_element(&mut primary, row_id);
        t.indexes.insert(0, primary);
        for (n, ix) in t.indexes.iter_mut().enumerate() {
            ix.ordinal_position = n as u32 + 1;
        }
    }
    let trx_id = hidden_column(t, "DB_TRX_ID", DATA_TRX_ID_LEN as u32, T::Int24);
    let roll_ptr = hidden_column(t, "DB_ROLL_PTR", DATA_ROLL_PTR_LEN as u32, T::Longlong);
    // Columns of which an index has more than a prefix
    let whole = |t: &Table, ix: &Index| -> Vec<u32> {
        let full = |e: &&IndexElement| e.hidden || !is_prefix(t, e);
        ix.elements.iter().filter(full).map(|e| e.column_opx).collect()
    };
    let key: Vec<u32> = t.indexes[0].elements.iter().map(|e| e.column_opx).collect();
    let mut have = whole(t, &t.indexes[0]);
    let mut add = vec![trx_id, roll_ptr];
    have.extend([trx_id, roll_ptr]);
    let rest = (0..t.columns.len() as u32).filter(|c| !have.contains(c) && !t.columns[*c as usize].is_virtual);
    add.extend(rest);
    add.into_iter().for_each(|c| hidden_element(&mut t.indexes[0], c));
    for i in 1..t.indexes.len() {
        if t.indexes[i].type_ == EnumIndexType::Fulltext {
            continue;
        }
        let have = whole(t, &t.indexes[i]);
        for &c in key.iter().filter(|c| !have.contains(c)) {
            hidden_element(&mut t.indexes[i], c);
        }
    }
}

fn is_prefix(t: &Table, e: &IndexElement) -> bool {
    let c = &t.columns[e.column_opx as usize];
    let blob = matches!(c.type_, T::TinyBlob | T::Blob | T::MediumBlob | T::LongBlob);
    blob || matches!(c.type_, T::Varchar | T::String) && (e.length as u64) < c.char_length
}
