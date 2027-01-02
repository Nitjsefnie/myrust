// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0fts.cc (fts_create_common_tables, fts_create_index_tables_low), storage/innobase/dict/dict0dd.cc
// (dd_create_fts_common_table, dd_create_fts_index_table), storage/innobase/handler/ha_innodb.cc (innobase_fts_load_stopword, innodb_stopword_table_validate),
// storage/innobase/handler/i_s.cc (i_s_fts_…).

//! FULLTEXT indexes in the dictionary and on the disk: the auxiliary tables that only the engine sees.

use crate::dict0dd::*;
use crate::ha_innodb::convert_error;
use crate::ha_innopart::file_name;
use crate::hton::{ENGINE_NAME, InnobaseHton};
use auth::check_global_access;
use dd::{
    Column, DictionaryClient, EnumColumnTypes as T, EnumIndexAlgorithm, EnumIndexElementOrder, EnumIndexType, Index,
    IndexElement, Kind, Table as DdTable, TableHidden, TablespaceId,
};
use errors::HaError;
use handler::HaResult;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::*;
use innodb::fts0fts::*;
use innodb::fts0opt::fts_num_word_optimize;
use innodb::fts0plugin::ngram_token_size;
use innodb::fts0sql::*;
use innodb::fts0types::*;
use innodb::univ::*;
use perfschema::{Row, StateTable, Value, register};
use session::auth_acls::PROCESS_ACL;
use session::set_var::{Refusal, SetValue};
use session::sys_vars_hooks::register_check;
use session::{GLOBAL, Reported, Str, Thd};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use strings::CharsetInfo;

const NAME_LEN: usize = 192;
/// `FTS_CONFIG_TABLE_KEY_COL_LEN`, `FTS_CONFIG_TABLE_VALUE_COL_LEN`, `FTS_INDEX_WORD_LEN`, `FTS_INDEX_FIRST_DOC_ID_LEN`
const KEY_LEN: u32 = 50;
const VALUE_LEN: u64 = 200;
const WORD_LEN: u32 = FTS_MAX_WORD_LEN as u32;
const DOC_ID_LEN: u32 = 8;
const LATIN1: u64 = 8;
const BINARY: u64 = 63;

/// The tablespace that tables share, for InnoDB and in the dictionary
pub(crate) type Shared = Option<(space_id_t, TablespaceId)>;
/// What is made: the end of the name of each table, and its number
pub(crate) type Aux = Vec<(String, table_id_t)>;

fn varchar(name: &str, len: u64, cs: u64) -> Column {
    Column {
        name: name.into(),
        type_: T::Varchar,
        is_nullable: false,
        char_length: len,
        collation_id: cs,
        ..Default::default()
    }
}

fn number(name: &str, type_: T, len: u64, cs: u64) -> Column {
    Column {
        type_,
        is_unsigned: true,
        numeric_scale_null: false,
        ..varchar(name, len, cs)
    }
}

/// `dd_create_fts_common_table`, `dd_create_fts_index_table`: the auxiliary table `suffix` of `parent`, whose key has the first columns
fn create_aux_table(
    thd: &mut Thd,
    parent: &DdTable,
    shared: Shared,
    suffix: String,
    columns: Vec<Column>,
    (index, key): (&str, &[u32]),
    aux: &mut Aux,
) -> HaResult<()> {
    let name = fts_get_table_name(parent.se_private_id, &suffix);
    let now = dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    let mut t = DdTable {
        created: now,
        last_altered: now,
        hidden: TableHidden::HiddenSe,
        engine: ENGINE_NAME.into(),
        row_format: parent.row_format,
        collation_id: BINARY,
        schema_id: parent.schema_id,
        schema_ref: parent.schema_ref.clone(),
        columns,
        ..Default::default()
    };
    // `dd_set_fts_table_options`
    for (option, v) in [
        ("pack_record", 1),
        ("checksum", 0),
        ("delay_key_write", 0),
        ("avg_row_length", 0),
        ("stats_sample_pages", 0),
        ("stats_auto_recalc", 0),
        ("key_block_size", 0),
    ] {
        t.options.set(option, v);
    }
    for (n, c) in t.columns.iter_mut().enumerate() {
        c.ordinal_position = n as u32 + 1;
    }
    t.columns[0].se_private_data.set("nullable", 1);
    let part = |(n, len): (usize, &u32)| IndexElement {
        ordinal_position: n as u32 + 1,
        length: *len,
        order: EnumIndexElementOrder::Asc,
        column_opx: n as u32,
        ..Default::default()
    };
    let mut index = Index {
        name: index.into(),
        ordinal_position: 1,
        type_: EnumIndexType::Primary,
        algorithm: EnumIndexAlgorithm::Btree,
        engine: ENGINE_NAME.into(),
        elements: key.iter().enumerate().map(part).collect(),
        ..Default::default()
    };
    index.options.set("flags", 32);
    t.indexes.push(index);
    let path = format!("./{}/{name}", file_name(parent.schema_ref.as_bytes()));
    t.name = name;
    let id = innodb::dict0boot::dict_hdr_get_new_table_id().map_err(convert_error)?;
    let space = match shared {
        Some((space, in_dd)) => {
            t.indexes[0].tablespace_id = in_dd;
            space
        }
        None => InnobaseHton::create_file(thd, &path, table_flags_of(t.row_format), 0)?,
    };
    InnobaseHton::create_trees(thd, &mut t, id, space, shared)?;
    if shared.is_none() {
        InnobaseHton::create_implicit_tablespace(thd, &path, space, table_flags_of(t.row_format), 0, &mut t)
            .map_err(|_| HaError::GENERIC)?;
    }
    dict_sys().add(Arc::new(dd_fill_dict_table(&t).map_err(convert_error)?));
    DictionaryClient::store(thd, Arc::new(t)).map_err(|_| HaError::GENERIC)?;
    aux.push((suffix, id));
    Ok(())
}

/// `fts_create_common_tables`
pub(crate) fn fts_create_common_tables(thd: &mut Thd, parent: &DdTable, shared: Shared, aux: &mut Aux) -> HaResult<()> {
    for suffix in fts_common_tables {
        let (columns, len) = match suffix {
            FTS_SUFFIX_CONFIG => (
                vec![
                    varchar("key", KEY_LEN.into(), LATIN1),
                    varchar("value", VALUE_LEN, LATIN1),
                ],
                KEY_LEN,
            ),
            _ => (vec![number("doc_id", T::Longlong, 20, BINARY)], DOC_ID_LEN),
        };
        let index = ("FTS_COMMON_TABLE_IND", &[len][..]);
        create_aux_table(thd, parent, shared, suffix.into(), columns, index, aux)?;
    }
    Ok(())
}

/// `fts_create_index_tables`: the six tables of a FULLTEXT index, which has its number
pub(crate) fn fts_create_index_tables(
    thd: &mut Thd,
    parent: &DdTable,
    index: &Index,
    shared: Shared,
    aux: &mut Aux,
) -> HaResult<()> {
    let bad = HaError::INTERNAL_ERROR;
    let id = index.se_private_data.get("id").ok_or(bad)?;
    let first = index.elements.first().ok_or(bad)?.column_opx as usize;
    let cs = parent.columns[first].collation_id;
    for selected in 0..FTS_NUM_AUX_INDEX {
        let mut ilist = varchar("ilist", 8, BINARY);
        ilist.type_ = T::Blob;
        let columns = vec![
            varchar("word", WORD_LEN.into(), cs),
            number("first_doc_id", T::Longlong, 20, cs),
            number("last_doc_id", T::Longlong, 20, cs),
            number("doc_count", T::Long, 4, cs),
            ilist,
        ];
        let key = ("FTS_INDEX_TABLE_IND", &[WORD_LEN, DOC_ID_LEN][..]);
        create_aux_table(thd, parent, shared, fts_index_suffix(id, selected), columns, key, aux)?;
    }
    Ok(())
}

/// Whether the table has the auxiliary tables that all FULLTEXT indexes share. They stay when the last of them goes.
pub(crate) fn has_common_tables(t: &DdTable) -> bool {
    let is_hidden = |i: &Index| i.hidden && i.name == FTS_DOC_ID_INDEX;
    has_fulltext(t) || t.indexes.iter().any(is_hidden) || has_hidden_doc_id(t)
}

pub(crate) fn has_hidden_doc_id(t: &DdTable) -> bool {
    t.columns.iter().any(|c| c.is_se_hidden() && c.name == FTS_DOC_ID)
}

/// What a new table with FULLTEXT indexes has in memory and in the table `config`
pub(crate) fn fts_init_new(thd: &Thd, table: &dict_table_def, aux: Aux) -> HaResult<()> {
    fts_create(table);
    fts_add_aux(table, aux)?;
    fts_init_config_table(table).map_err(convert_error)?;
    if table.has_fts_index() {
        fts_load_stopword(table, &stopword_choice(thd)).map_err(convert_error)?;
    }
    Ok(())
}

pub(crate) fn fts_add_aux(table: &dict_table_def, aux: Aux) -> HaResult<()> {
    table.fts().map_err(convert_error)?.aux.lock().extend(aux);
    Ok(())
}

fn text(v: Option<Str>) -> Option<String> {
    v.map(|v| String::from_utf8_lossy(&v).into_owned())
}

/// `innobase_fts_load_stopword`
pub(crate) fn stopword_choice(thd: &Thd) -> fts_stopword_choice {
    fts_stopword_choice {
        server_table: text(GLOBAL.innodb_ft_server_stopword_table.get()),
        user_table: text(thd.variables.innodb_ft_user_stopword_table.clone()),
        is_on: thd.variables.innodb_ft_enable_stopword,
    }
}

/// The auxiliary tables of its FULLTEXT indexes, which only the engine sees (`fts_get_table_name`)
pub(crate) fn fts_tables(thd: &mut Thd, t: &DdTable) -> HaResult<Vec<Arc<DdTable>>> {
    if !has_common_tables(t) {
        return Ok(Vec::new());
    }
    let prefix = fts_get_table_name(t.se_private_id, "");
    DictionaryClient::fetch_tables_hidden_by_se(thd, t.schema_id, &prefix).map_err(|_| HaError::GENERIC)
}

/// `fts_drop_index_tables`, `fts_drop_common_tables`: those of the tables of `t` whose names go on with `of`
pub(crate) fn fts_drop_tables(thd: &mut Thd, t: &DdTable, of: &str) -> HaResult<()> {
    let prefix = fts_get_table_name(t.se_private_id, of);
    for aux in fts_tables(thd, t)?.into_iter().filter(|a| a.name.starts_with(&prefix)) {
        InnobaseHton::drop_table(thd, &aux)?;
        DictionaryClient::drop(thd, Kind::AbstractTable, aux.id);
    }
    Ok(())
}

/// `fts_is_aux_table_name`: `fts_`, the number of a table, and what the table is for, or the number of an index and its part.
pub(crate) fn is_aux_table_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(rest) = name.strip_prefix("fts_").or_else(|| name.strip_prefix("FTS_")) else {
        return false;
    };
    let is_number = |s: &str| s.bytes().next().is_some_and(|c| c.is_ascii_hexdigit());
    let Some((table, rest)) = rest.split_once('_').filter(|(table, _)| is_number(table)) else {
        return false;
    };
    let common = [
        "being_deleted",
        "being_deleted_cache",
        "config",
        "deleted",
        "deleted_cache",
    ];
    let is_common = |c: &&str| rest == *c || rest == c.to_ascii_uppercase();
    let is_obsolete = ["added", "stopwords"].iter().any(|o| rest.eq_ignore_ascii_case(o));
    let of_index = rest.split_once('_').filter(|(index, _)| is_number(index));
    let parts = [
        "index_1", "index_2", "index_3", "index_4", "index_5", "index_6", "doc_id",
    ];
    let is_part = |part: &str| parts.iter().any(|p| part == *p || part == p.to_ascii_uppercase());
    name.len() > 20
        && !table.is_empty()
        && (common.iter().any(is_common) || is_obsolete || of_index.is_some_and(|(_, part)| is_part(part)))
}

/// `innodb_init_params` and the plugin `ngram`: what the variables say, before the first document is read
pub(crate) fn fts_init_params() {
    fts_max_cache_size.store(GLOBAL.innodb_ft_cache_size.get(), Relaxed);
    fts_max_total_cache_size.store(GLOBAL.innodb_ft_total_cache_size.get(), Relaxed);
    fts_min_token_size.store(GLOBAL.innodb_ft_min_token_size.get(), Relaxed);
    fts_max_token_size.store(GLOBAL.innodb_ft_max_token_size.get(), Relaxed);
    ngram_token_size.store(GLOBAL.ngram_token_size.get() as u64, Relaxed);
    fts_follow_params();
    register_check("innodb_stopword_table_validate", |_, set| match &set.value {
        SetValue::Str(name) if fts_valid_stopword_table(&String::from_utf8_lossy(name)).is_none() => {
            Err(Refusal::WrongValue)
        }
        _ => Ok(()),
    });
    register_check("innodb_internal_table_validate", |_, set| match &set.value {
        SetValue::Str(name) if !is_table_with_fulltext(name) => Err(Refusal::WrongValue),
        _ => Ok(()),
    });
}

/// Those that can be changed while the server runs
pub(crate) fn fts_follow_params() {
    fts_result_cache_limit.store(GLOBAL.innodb_ft_result_cache_limit.get(), Relaxed);
    fts_num_word_optimize.store(GLOBAL.innodb_ft_num_word_optimize.get(), Relaxed);
}

/// `innodb_internal_table_validate`
fn is_table_with_fulltext(name: &[u8]) -> bool {
    let table = dict_sys().open_on_name(&String::from_utf8_lossy(name));
    name.len() < NAME_LEN && table.is_ok_and(|t| t.is_some_and(|t| t.has_fts_index()))
}

/// The table that `innodb_ft_aux_table` names, for who may see it
fn aux_table(thd: &mut Thd) -> Option<Arc<dict_table_t>> {
    // As in C++ the error has been told, and the statement goes on.
    check_global_access(thd, PROCESS_ACL).ok()?;
    let name = text(GLOBAL.innodb_ft_aux_table.get())?;
    dict_sys().open_on_name(&name).ok().flatten()
}

fn doc_ids(thd: &mut Thd, suffix: &str) -> Vec<Row> {
    let Some(table) = aux_table(thd).filter(|t| t.has_fts_index()) else {
        return Vec::new();
    };
    let ids = fts_in_own_trx(|trx| fts_table_fetch_doc_ids(trx, &table, suffix));
    ids.unwrap_or_default()
        .into_iter()
        .map(|id| vec![Value::Uint(id)])
        .collect()
}

/// `i_s_fts_index_cache_fill_one_index`, `i_s_fts_index_table_fill_one_fetch`: a row for each place of the word. The place is the distance from
/// the one before.
fn rows_of_node(cs: &CharsetInfo, word: &[u8], node: &fts_node_t, rows: &mut Vec<Row>) {
    let mut name = vec![0; FTS_MAX_WORD_LEN + 1];
    let (len, _) = strings::my_convert(&mut name, strings::my_charset_utf8mb3_general_ci, word, cs);
    name.truncate(len);
    let (mut at, mut doc_id) = (0, 0u64);
    while at < node.ilist.len() {
        doc_id = doc_id.wrapping_add(fts_decode_vlc(&node.ilist, &mut at));
        while node.ilist.get(at).is_some_and(|b| *b != 0) {
            let pos = fts_decode_vlc(&node.ilist, &mut at);
            let numbers = [node.first_doc_id, node.last_doc_id, node.doc_count.into(), doc_id, pos];
            let word = std::iter::once(Value::Text(name.clone()));
            rows.push(word.chain(numbers.map(Value::Uint)).collect());
        }
        at += 1;
    }
}

fn index_cache(thd: &mut Thd) -> Vec<Row> {
    let mut rows = Vec::new();
    let Some(table) = aux_table(thd) else { return rows };
    let Ok(fts) = table.fts() else { return rows };
    let cache = fts.lock.lock();
    for index in &cache.indexes {
        for (word, nodes) in &index.words {
            let cs = index.index.charset;
            nodes.iter().for_each(|n| rows_of_node(cs, &word.text, n, &mut rows));
        }
    }
    rows
}

fn index_table(thd: &mut Thd) -> Vec<Row> {
    let mut rows = Vec::new();
    let Some(table) = aux_table(thd) else { return rows };
    for index in &table.fts_indexes {
        for selected in 0..FTS_NUM_AUX_INDEX {
            let Ok(aux) = fts_open_aux(&table, &fts_index_suffix(index.id, selected)) else {
                return rows;
            };
            let read = fts_in_own_trx(|trx| {
                fts_select(&aux, 0, &[], fts_scan_t::FROM, &[0, 1, 2, 3, 4], trx, &mut |row| {
                    let word = row[0].take().unwrap_or_default();
                    rows_of_node(index.charset, &word, &read_node(row), &mut rows);
                    Ok(true)
                })
            });
            if read.is_err() {
                return rows;
            }
        }
    }
    rows
}

/// `i_s_fts_config_fill`
fn config(thd: &mut Thd) -> Vec<Row> {
    let Some(table) = aux_table(thd).filter(|t| t.has_fts_index()) else {
        return Vec::new();
    };
    let row = |key: &str| {
        let value = fts_in_own_trx(|trx| fts_config_get_value(trx, &table, key));
        let value = value.ok().flatten().unwrap_or_default();
        vec![Value::Text(key.into()), Value::Text(value)]
    };
    let keys = [
        "optimize_checkpoint_limit",
        "synced_doc_id",
        "stopword_table_name",
        "use_stopword",
    ];
    keys.map(row).into()
}

pub(crate) fn i_s_init() {
    let tables: [(&str, fn(&mut Thd) -> Result<Vec<Row>, Reported>); 5] = [
        ("INNODB_FT_DELETED", |thd| Ok(doc_ids(thd, FTS_SUFFIX_DELETED))),
        ("INNODB_FT_BEING_DELETED", |thd| Ok(doc_ids(thd, "being_deleted"))),
        ("INNODB_FT_INDEX_CACHE", |thd| Ok(index_cache(thd))),
        ("INNODB_FT_INDEX_TABLE", |thd| Ok(index_table(thd))),
        ("INNODB_FT_CONFIG", |thd| Ok(config(thd))),
    ];
    for (name, rows) in tables {
        register(name, StateTable::readonly(rows));
    }
}
