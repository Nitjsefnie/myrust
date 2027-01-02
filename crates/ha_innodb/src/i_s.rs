// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/i_s.cc, storage/innobase/dict/dict0dd.cc (dd_process_…).

//! What InnoDB shows in `information_schema`: its tables, columns, indexes and tablespaces as it knows them.

use crate::ha_innopart::{file_name, leaf_partitions, open_leaf, partition_suffix};
use crate::hton::*;
use auth::check_global_access;
use dd::cache::Object;
use dd::{DictionaryClient, Kind, Table as DdTable};
use innodb::buf0buf::buf_pool;
use innodb::db0err::DbResult;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::*;
use innodb::dict0stats::dict_stats_update_if_needed;
use innodb::fsp0types::*;
use innodb::page0zip::*;
use innodb::univ::*;
use perfschema::{Row, StateTable, Value, register, text};
use session::auth_acls::PROCESS_ACL;
use session::{Reported, Thd};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

pub fn init() {
    let tables: [(&str, fn(&mut Thd) -> Result<Vec<Row>, Reported>); 16] = [
        ("INNODB_TRX", |thd| {
            allowed(thd).map(|()| crate::srv0srv::innodb_trx_rows())
        }),
        ("INNODB_TABLES", innodb_tables),
        ("INNODB_TABLESTATS", innodb_tablestats),
        ("INNODB_INDEXES", innodb_indexes),
        ("INNODB_COLUMNS", innodb_columns),
        ("INNODB_VIRTUAL", innodb_virtual),
        ("INNODB_TABLESPACES", innodb_tablespaces),
        // Session temporary tablespaces are not ported: temporary tables lie in `ibtmp1`.
        ("INNODB_SESSION_TEMP_TABLESPACES", |thd| {
            allowed(thd).map(|()| Vec::new())
        }),
        ("INNODB_TEMP_TABLE_INFO", innodb_temp_table_info),
        ("INNODB_CMP", innodb_cmp),
        ("INNODB_CMP_RESET", |thd| {
            let rows = innodb_cmp(thd)?;
            *page_zip_stat.lock() = Default::default();
            Ok(rows)
        }),
        ("INNODB_CMPMEM", innodb_cmpmem),
        ("INNODB_CMPMEM_RESET", innodb_cmpmem),
        ("INNODB_CMP_PER_INDEX", innodb_cmp_per_index),
        ("INNODB_CMP_PER_INDEX_RESET", |thd| {
            let rows = innodb_cmp_per_index(thd)?;
            page_zip_stat_per_index.lock().clear();
            Ok(rows)
        }),
        ("INNODB_FT_DEFAULT_STOPWORD", innodb_ft_default_stopword),
    ];
    for (name, rows) in tables {
        register(name, StateTable::readonly(rows));
    }
}

/// Numbers up to here are kept for the tables of the dictionary.
const LAST_DD_TABLE_ID: table_id_t = 1024;

fn allowed(thd: &mut Thd) -> Result<(), Reported> {
    check_global_access(thd, PROCESS_ACL)
}

fn n(v: impl Into<u64>) -> Value {
    Value::Uint(v.into())
}

/// A table of InnoDB, or a partition of one
struct Shown {
    def: Arc<DdTable>,
    table: Arc<dict_table_t>,
    /// As its file is called
    name: String,
}

/// The tables of InnoDB but those of the dictionary itself (`dict_sys_t::is_dd_table_id`), and after them as many partitions of each as are wanted
fn all_tables(thd: &mut Thd, partitions: usize) -> Result<Vec<Shown>, Reported> {
    let (mut whole, mut parts) = (Vec::new(), Vec::new());
    for object in DictionaryClient::fetch_components(thd, Kind::AbstractTable)? {
        let Object::Table(def) = object else { continue };
        if def.engine != ENGINE_NAME {
            continue;
        }
        let encoded = |name: &str| file_name(name.as_bytes());
        let name = format!("{}/{}", encoded(&def.schema_ref), encoded(&def.name));
        // A table whose file is gone is not shown.
        let shown = |table: DbResult<Arc<dict_table_t>>, name| {
            let def = def.clone();
            table.ok().map(|table| Shown { def, table, name })
        };
        for leaf in leaf_partitions(&def).into_iter().take(partitions) {
            parts.extend(shown(open_leaf(&def, leaf), name.clone() + &partition_suffix(leaf)));
        }
        if def.partitions.is_empty() && def.se_private_id > LAST_DD_TABLE_ID {
            whole.extend(shown(open_dict_table(&def), name));
        }
    }
    whole.extend(parts);
    Ok(whole)
}

fn innodb_tables(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let row = |Shown { table: t, name, .. }| {
        let row_format = match (t.is_comp(), t.has_atomic_blobs(), t.zip_ssize()) {
            (false, ..) => "Redundant",
            (_, false, _) => "Compact",
            (_, _, 0) => "Dynamic",
            _ => "Compressed",
        };
        let space_type = if fsp_is_system_or_temp(t.space) {
            "System"
        } else if t.flags >> DICT_TF_POS_SHARED_SPACE & 1 != 0 {
            "General"
        } else {
            "Single"
        };
        let zip_size = if t.zip_ssize() == 0 { 0 } else { 512u32 << t.zip_ssize() };
        let instant = if t.m_upgraded_instant {
            t.n_instant_cols - t.n_sys_cols()
        } else {
            0
        };
        vec![
            n(t.id),
            text(&name),
            n(t.flags),
            n(t.n_cols as u64),
            n(t.space),
            text(row_format),
            n(zip_size),
            text(space_type),
            n(instant as u64),
            n(t.current_row_version),
        ]
    };
    Ok(all_tables(thd, usize::MAX)?.into_iter().map(row).collect())
}

fn fsp_is_system_or_temp(space: space_id_t) -> bool {
    space == 0 || fsp_is_system_temporary(space)
}

fn innodb_tablestats(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let row = |Shown { table: t, name, .. }| {
        let _ = dict_stats_update_if_needed(&t);
        let stats = t.state.stats.read();
        let mut out = vec![n(t.id), text(&name)];
        if stats.initialized {
            let size = |i: &dict_index_stats_t| u64::from(i.index_size);
            out.extend([
                text("Initialized"),
                n(t.state.n_rows()),
                n(stats.indexes.first().map_or(0, size)),
                n(stats.indexes.iter().skip(1).map(size).sum::<u64>()),
                n(t.state.n_modified.load(Relaxed)),
            ]);
        } else {
            out.extend([text("Uninitialized"), n(0u32), n(0u32), n(0u32), n(0u32)]);
        }
        // Who has the table open holds it, as do the cache and this statement.
        let references = Arc::strong_count(&t).saturating_sub(2);
        out.extend([n(*t.state.autoinc.enter()), n(references as u64)]);
        out
    };
    Ok(all_tables(thd, 0)?.into_iter().map(row).collect())
}

fn innodb_indexes(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let mut rows = Vec::new();
    for Shown { table: t, .. } in all_tables(thd, 0)? {
        for i in t.indexes.iter().filter(|i| i.space != DICT_SPACE_ID) {
            let row = vec![
                n(i.id),
                text(&i.name),
                n(t.id),
                n(i.typ),
                n(i.n_fields as u64),
                n(i.page),
                n(i.space),
                n(i.merge_threshold),
            ];
            rows.push((i.id, row));
        }
    }
    // The dictionary numbers them in the same order.
    rows.sort_by_key(|(id, _)| *id);
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

/// `dict_create_v_col_pos`: the number among the virtual columns, and that among all
fn v_col_pos(v_pos: usize, col_pos: usize) -> u64 {
    ((v_pos as u64 + 1) << 16) + col_pos as u64
}

/// The places of the virtual columns among all of the server's
fn v_places(d: &DdTable) -> Vec<usize> {
    let all = d.columns.iter().enumerate();
    all.filter(|(_, c)| c.is_virtual).map(|(i, _)| i).collect()
}

fn innodb_columns(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let mut rows = Vec::new();
    for Shown { def: d, table: t, .. } in all_tables(thd, usize::MAX)? {
        let places = v_places(&d);
        let (mut i, mut v) = (0, 0);
        while i < t.n_cols || v < t.v_cols.len() {
            let is_stored = i < t.n_cols && (v == t.v_cols.len() || i < places[v]);
            let (c, pos) = if is_stored {
                i += 1;
                (&t.cols[i - 1], i as u64 - 1)
            } else {
                v += 1;
                (&t.v_cols[v - 1], v_col_pos(v - 1, places[v - 1]))
            };
            if !c.is_visible {
                continue;
            }
            let default = match &c.instant_default {
                Some(Some(d)) => text(d.iter().map(|b| format!("{b:02x}")).collect::<String>()),
                _ => Value::Null,
            };
            rows.push(vec![
                n(t.id),
                text(&*c.name),
                n(pos),
                n(c.typ.mtype),
                n(c.typ.prtype),
                n(c.typ.len),
                n(c.instant_default.is_some()),
                default,
            ]);
        }
    }
    Ok(rows)
}

/// A row for each column that a virtual one is computed from
fn innodb_virtual(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let mut rows = Vec::new();
    // MySQL takes the number of the table from the column, which has that of the first partition.
    for Shown { def: d, table: t, .. } in all_tables(thd, 1)? {
        if t.v_cols.is_empty() {
            continue;
        }
        let Ok(table) = handler::unpack_table(thd, &(d.clone() as _)) else {
            continue;
        };
        let fields = &table.share.fields;
        let stored = |c: u32| fields[..c as usize].iter().filter(|f| f.stored_in_db()).count();
        for (v, place) in v_places(&d).into_iter().enumerate() {
            let Some(generator) = fields.get(place).and_then(|f| f.gcol_info.as_ref()) else {
                continue;
            };
            let base = generator
                .base_columns
                .iter()
                .filter(|&c| fields[c as usize].stored_in_db());
            rows.extend(base.map(|c| vec![n(t.id), n(v_col_pos(v, place)), n(stored(c) as u64)]));
        }
    }
    Ok(rows)
}

fn innodb_tablespaces(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let mut rows = Vec::new();
    for object in DictionaryClient::fetch_components(thd, Kind::Tablespace)? {
        let Object::Tablespace(t) = object else { continue };
        let p = &t.se_private_data;
        let (Some(id), Some(flags)) = (p.get::<space_id_t>("id"), p.get::<u32>("flags")) else {
            continue;
        };
        if t.engine != ENGINE_NAME || id == 0 {
            continue;
        }
        let zip_ssize = FSP_FLAGS_GET_ZIP_SSIZE(flags);
        let is_shared = fsp_is_shared_tablespace(flags);
        let is_undo = fsp_is_undo_tablespace(id);
        let row_format = if is_undo {
            "Undo"
        } else if fsp_is_system_or_temp(id) {
            "Compact or Redundant"
        } else if zip_ssize != 0 {
            "Compressed"
        } else if is_shared {
            "Any"
        } else if flags & FSP_FLAGS_MASK_ATOMIC_BLOBS != 0 {
            "Dynamic"
        } else {
            "Compact or Redundant"
        };
        let space_type = match () {
            () if is_undo => "Undo",
            () if fsp_is_system_or_temp(id) => "System",
            () if is_shared => "General",
            () => "Single",
        };
        let file = t.files.first().and_then(|f| std::fs::metadata(&f.filename).ok());
        let version = p.get::<u32>("server_version").unwrap_or(0);
        let version = format!("{}.{}.{}", version / 10000, version / 100 % 100, version % 100);
        let is_encrypted = t
            .options
            .get_str("encryption")
            .is_some_and(|e| e.eq_ignore_ascii_case("Y"));
        rows.push(vec![
            n(id),
            text(&t.name),
            n(flags),
            text(row_format),
            n(srv_page_size() as u64),
            n(if zip_ssize == 0 { 0 } else { 512u32 << zip_ssize }),
            text(space_type),
            n(file.as_ref().map_or(0, |f| f.blksize())),
            n(file.as_ref().map_or(0, |f| f.size())),
            n(file.as_ref().map_or(0, |f| f.blocks() * 512)),
            n(t.options.get::<u64>("autoextend_size").unwrap_or(0)),
            text(version),
            n(p.get::<u32>("space_version").unwrap_or(0)),
            text(if is_encrypted { "Y" } else { "N" }),
            text(dd_tablespace_get_state(p, id)),
        ]);
    }
    Ok(rows)
}

/// `dd_tablespace_get_state`
fn dd_tablespace_get_state(p: &dd::Properties, id: space_id_t) -> String {
    if let Some(state) = p.get_str("state") {
        return state.into();
    }
    if fsp_is_undo_tablespace(id) {
        return "active".into();
    }
    let discarded = p.get_bool("discard") == Some(true);
    if discarded { "discarded" } else { "normal" }.into()
}

/// `i_s_innodb_temp_table_info_fill_table`
fn innodb_temp_table_info(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let row = |t: Arc<dict_table_t>| {
        let name = t.name.rsplit('/').next().unwrap_or_default();
        vec![n(t.id), text(name), n(t.n_cols as u64), n(t.space)]
    };
    Ok(dict_sys().temporary_tables().into_iter().map(row).collect())
}

/// `i_s_cmp_fill_low`: of each size of a compressed page
fn innodb_cmp(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let stats = *page_zip_stat.lock();
    let sizes = (0..PAGE_ZIP_SSIZE_MAX).map(|i| n((UNIV_ZIP_SIZE_MIN << i) as u64));
    Ok(sizes
        .zip(&stats)
        .map(|(size, s)| [vec![size], cmp_columns(s)].concat())
        .collect())
}

fn cmp_columns(s: &page_zip_stat_t) -> Vec<Value> {
    const MICROSECONDS: u64 = 1_000_000;
    vec![
        n(s.compressed),
        n(s.compressed_ok),
        n(s.compress_time / MICROSECONDS),
        n(s.decompressed),
        n(s.decompress_time / MICROSECONDS),
    ]
}

/// `i_s_cmpmem_fill_low`. Compressed pages are allocated one by one here: no free ones are kept, and none is moved.
fn innodb_cmpmem(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let used = buf_pool().zip_pages();
    let row = |(i, used)| {
        let size = n((UNIV_ZIP_SIZE_MIN << i) as u64);
        vec![size, n(0u32), n(used), n(0u32), n(0u32), n(0u32)]
    };
    Ok(used.into_iter().enumerate().map(row).collect())
}

/// `i_s_cmp_per_index_fill_low`
fn innodb_cmp_per_index(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    allowed(thd)?;
    let stats = page_zip_stat_per_index.lock().clone();
    if stats.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for Shown { def, table, name } in all_tables(thd, usize::MAX)? {
        let partition = name.find('#').map_or("", |at| &name[at..]);
        for i in &table.indexes {
            if let Some(s) = stats.get(&(i.space, i.id)) {
                let of = [&def.schema_ref, &(def.name.clone() + partition), &i.name];
                let row = [of.map(|t| text(t)).to_vec(), cmp_columns(s)].concat();
                rows.push(((i.space, i.id), row));
            }
        }
    }
    rows.sort_by_key(|(id, _)| *id);
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

fn innodb_ft_default_stopword(_: &mut Thd) -> Result<Vec<Row>, Reported> {
    const FTS_DEFAULT_STOPWORD: &str = "a about an are as at be by com de en for from how i in is it la of on or that the this to was what \
                                        when where who will with und the www";
    Ok(FTS_DEFAULT_STOPWORD
        .split_ascii_whitespace()
        .map(|w| vec![text(w)])
        .collect())
}
