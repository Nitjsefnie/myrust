// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/handler0alter.cc, storage/innobase/dict/dict0inst.cc,
// storage/innobase/dict/dict0dd.cc (dd_copy_private, dd_copy_table_columns, dd_drop_instant_columns, dd_add_instant_columns).

//! ALTER TABLE without a copy of the rows: what only the dictionary has to know (INSTANT), and indexes that come and go. Where
//! C++ rebuilds the table in place, the server copies it (`AlterInplaceInfo::rebuilds`).

use crate::create_info::{check_column_names, create_table_info_t};
use crate::ddl;
use crate::dict0dd::*;
use crate::fts::*;
use crate::ha_innodb::*;
use crate::hton::*;
use dd::{Column, ColumnHidden, DictionaryClient, EnumIndexType, Table as DdTable};
use errors::*;
use handler::alter_flags::*;
use handler::*;
use innodb::data0data::dtuple_t;
use innodb::data0type::dtype_is_string_type;
use innodb::db0err::*;
use innodb::ddl0ddl::ddl_build_index;
use innodb::ddl0fts::ddl_build_fts_index;
use innodb::dict0boot::*;
use innodb::dict0crea::*;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::*;
use innodb::dict0persist::dict_persist_evict;
use innodb::dict0stats::{dict_stats_forget_copied_rows, dict_stats_update, dict_stats_update_before_ddl};
use innodb::fsp0types::DICT_SPACE_ID;
use innodb::fts0fts::*;
use innodb::fts0sql::*;
use innodb::fts0types::*;
use innodb::row0row::row_init;
use innodb::srv0srv::*;
use innodb::univ::*;
use session::{MODE_STRICT_ALL_TABLES, MODE_STRICT_TRANS_TABLES, Reported, Severity, Thd};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

const INNOBASE_ONLINE_CREATE: u64 = ADD_INDEX | ADD_UNIQUE_INDEX | ADD_SPATIAL_INDEX;
const INNOBASE_ALTER_REBUILD: u64 = ADD_PK_INDEX
    | DROP_PK_INDEX
    | CHANGE_CREATE_OPTION
    | ALTER_COLUMN_NULLABLE
    | ALTER_COLUMN_NOT_NULLABLE
    | ALTER_STORED_COLUMN_ORDER
    | DROP_STORED_COLUMN
    | ADD_STORED_BASE_COLUMN
    | RECREATE_TABLE;
const INNOBASE_ALTER_DATA: u64 = INNOBASE_ONLINE_CREATE | INNOBASE_ALTER_REBUILD;
const INNOBASE_INPLACE_IGNORE: u64 = ALTER_COLUMN_DEFAULT
    | ALTER_RENAME
    | CHANGE_INDEX_OPTION
    | ADD_CHECK_CONSTRAINT
    | DROP_CHECK_CONSTRAINT
    | SUSPEND_CHECK_CONSTRAINT
    | ALTER_COLUMN_VISIBILITY;
const INNOBASE_INSTANT_ALLOWED: u64 = ALTER_COLUMN_NAME
    | ADD_VIRTUAL_COLUMN
    | DROP_VIRTUAL_COLUMN
    | ALTER_VIRTUAL_COLUMN_ORDER
    | ADD_STORED_BASE_COLUMN
    | ALTER_STORED_COLUMN_ORDER
    | DROP_STORED_COLUMN;
const INNOBASE_ALTER_NOREBUILD: u64 = INNOBASE_ONLINE_CREATE
    | DROP_FOREIGN_KEY
    | ADD_FOREIGN_KEY
    | DROP_INDEX
    | DROP_UNIQUE_INDEX
    | RENAME_INDEX
    | ALTER_COLUMN_NAME
    | ALTER_COLUMN_EQUAL_PACK_LENGTH
    | ADD_VIRTUAL_COLUMN
    | DROP_VIRTUAL_COLUMN
    | ALTER_VIRTUAL_COLUMN_ORDER
    | ALTER_COLUMN_INDEX_LENGTH;
/// `MAX_ROW_VERSION`
const MAX_ROW_VERSION: row_version_t = 255;
const REC_MAX_N_USER_FIELDS: usize = 1017;
/// `INSTANT_DROP_PREFIX_8_0_32`
const INSTANT_DROP_PREFIX: &str = "!hidden!_dropped_";

/// `Instant_Type`
#[derive(Clone, Copy, PartialEq, Eq)]
enum InstantType {
    Impossible,
    /// The dictionary alone: names, defaults, virtual columns
    NoChange,
    AddDropColumn,
}

/// `innobase_need_rebuild`
fn innobase_need_rebuild(info: &AlterInplaceInfo) -> bool {
    let flags = info.handler_flags & !INNOBASE_INPLACE_IGNORE;
    if flags == CHANGE_CREATE_OPTION && !info.names_storage {
        return false;
    }
    flags & INNOBASE_ALTER_REBUILD != 0
}

/// `check_v_col_in_order`: virtual columns that stay do so in their order, and new ones come behind them.
fn check_v_col_in_order(info: &AlterInplaceInfo) -> bool {
    let fields = &info.old_share.fields;
    let is_virtual = |f: &&CreateField| f.gcol_info.as_ref().is_some_and(|g| !g.stored);
    let new: Vec<Option<u16>> = info.create_list.iter().filter(is_virtual).map(|f| f.field).collect();
    let old = |c: &&Option<u16>| c.is_some();
    let kept: Vec<u16> = new.iter().take_while(old).flatten().copied().collect();
    kept.len() == new.iter().filter(old).count()
        && kept.is_sorted()
        && kept.iter().all(|&c| fields[c as usize].is_gcol())
}

/// `innobase_support_instant`
fn innobase_support_instant(info: &AlterInplaceInfo, table: &dict_table_t) -> InstantType {
    let flags = info.handler_flags & !INNOBASE_INPLACE_IGNORE;
    if flags == 0 {
        return InstantType::NoChange;
    }
    if flags & !INNOBASE_INSTANT_ALLOWED != 0 {
        return InstantType::Impossible;
    }
    // `ok_to_rename_column`
    if flags & !ALTER_COLUMN_NAME == 0 && renames_doc_id(info) {
        return InstantType::Impossible;
    }
    let virtual_only = ADD_VIRTUAL_COLUMN | DROP_VIRTUAL_COLUMN;
    if flags & !ALTER_COLUMN_NAME == 0 {
        return InstantType::NoChange;
    }
    if flags & !virtual_only == 0 && check_v_col_in_order(info) {
        return InstantType::NoChange;
    }
    let adds = flags & ADD_STORED_BASE_COLUMN != 0 && flags & DROP_VIRTUAL_COLUMN == 0;
    let drops = flags & DROP_STORED_COLUMN != 0 && check_v_col_in_order(info);
    // `support_instant_add_drop`
    let may = !table.is_temporary() && table.space != DICT_SPACE_ID && !table.has_hidden_doc_id();
    if (adds || drops) && may {
        return InstantType::AddDropColumn;
    }
    InstantType::Impossible
}

fn is_doc_id(name: &str) -> bool {
    name.eq_ignore_ascii_case(FTS_DOC_ID)
}

fn has_fulltext_key(share: &TableShare) -> bool {
    share.keys.iter().any(|k| k.flags & HA_FULLTEXT != 0)
}

/// Whether the column with the numbers of documents gets another name while a FULLTEXT index needs it
fn renames_doc_id(info: &AlterInplaceInfo) -> bool {
    let of = |f: &CreateField| f.field.map(|n| &info.old_share.fields[n as usize].field_name);
    let renamed = |f: &CreateField| of(f).is_some_and(|old| is_doc_id(old) && !is_doc_id(&f.field_name));
    has_fulltext_key(&info.new_share) && info.create_list.iter().any(renamed)
}

/// Whether the table has to be made again, to give every row the number of its document
fn adds_doc_id(new: &DdTable, old: &dict_table_t) -> bool {
    let has = |t: &DdTable| t.columns.iter().any(|c| c.name == FTS_DOC_ID);
    has_fulltext(new) && !has(new) && !old.has_hidden_doc_id()
}

/// The part of `check_if_supported_inplace_alter` about the columns and indexes that FULLTEXT indexes need: why it is not possible
fn fts_refusal(info: &AlterInplaceInfo, old: &DdTable) -> Option<u32> {
    let drops_index = || {
        let mut gone = info.old_share.keys.iter().enumerate();
        gone.any(|(i, k)| k.name.eq_ignore_ascii_case(FTS_DOC_ID_INDEX) && !info.indexes.contains(&Some(i)))
    };
    let drops_column = || {
        info.dropped_columns
            .iter()
            .any(|&c| is_doc_id(&old.columns[c as usize].name))
    };
    (drops_index() || drops_column() || renames_doc_id(info))
        .then_some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_CHANGE_FTS)
}

/// Whether the clustered index has no record: `btr_is_index_empty`
fn is_empty(table: &dict_table_t) -> bool {
    let mut empty = true;
    let scanned = innodb::row0sel::row_scan_index(&innodb::buf0buf::buf_pool(), table.first_index(), |_, _, _| {
        empty = false;
        Ok(false)
    });
    scanned.is_ok() && empty
}

/// `is_instant_add_drop_possible`: the longest row still fits into a page.
fn fits_in_page(table: &dict_table_t, info: &AlterInplaceInfo) -> bool {
    let added = info
        .create_list
        .iter()
        .filter(|f| f.field.is_none() && f.gcol_info.is_none());
    let size = |f: &CreateField| f.pack_length(false).min(40 * 2 + 20);
    let all = table.cols.iter().map(|c| (c.typ.len as usize).min(40 * 2 + 20));
    let comp = table.is_comp();
    let most = innodb::page0page::page_get_free_space_of_empty(srv_page_size(), comp) / 2;
    all.sum::<usize>() + added.map(size).sum::<usize>() <= most
}

/// What is done for the change, by the same rules both times it is asked for
fn instant_type(thd: &mut Thd, info: &AlterInplaceInfo, table: &dict_table_t) -> Result<InstantType, Reported> {
    let kind = innobase_support_instant(info, table);
    if kind != InstantType::AddDropColumn {
        return Ok(kind);
    }
    let wanted = info.requested_algorithm == RequestedAlgorithm::Instant;
    if info.requested_algorithm == RequestedAlgorithm::Inplace {
        return Ok(InstantType::Impossible);
    }
    // No row: a new table keeps the number of versions low.
    if !wanted && is_empty(table) {
        return Ok(InstantType::Impossible);
    }
    let mut refused = |code, args: &[Arg]| {
        if wanted {
            return Err(thd.my_error(code, args));
        }
        Ok(InstantType::Impossible)
    };
    let added = info.create_list.iter().filter(|f| f.field.is_none()).count();
    if table.total_col_count + added > REC_MAX_N_USER_FIELDS {
        return refused(ER_INNODB_INSTANT_ADD_NOT_SUPPORTED_MAX_FIELDS, &[(&table.name).into()]);
    }
    if table.current_row_version + 1 > MAX_ROW_VERSION {
        return refused(ER_INNODB_MAX_ROW_VERSION, &[(&table.name).into()]);
    }
    if !fits_in_page(table, info) {
        return refused(ER_INNODB_INSTANT_ADD_DROP_NOT_SUPPORTED_MAX_SIZE, &[]);
    }
    Ok(kind)
}

fn unless(info: &mut AlterInplaceInfo, reason: u32) -> AlterInplaceResult {
    info.unsupported_reason = Some(reason);
    AlterInplaceResult::NotSupported
}

/// Of `innobase_get_foreign_key_info`: a parent that is there needs a key that begins with the columns, also while nobody checks.
fn check_parent_keys(thd: &mut Thd, old: &DdTable, new: &DdTable) -> Result<(), Reported> {
    let is_new = |k: &&dd::ForeignKey| !old.foreign_keys.iter().any(|o| o.name.eq_ignore_ascii_case(&k.name));
    for fk in new.foreign_keys.iter().filter(is_new) {
        let (schema, name) = (&fk.referenced_table_schema_name, &fk.referenced_table_name);
        let other = if *schema == new.schema_ref && *name == new.name {
            None
        } else {
            match DictionaryClient::acquire_table(thd, schema, name)? {
                Some(parent) => Some(parent),
                None => continue,
            }
        };
        let parent = other.as_deref().unwrap_or(new);
        let begins = |i: &dd::Index| {
            let parts: Vec<_> = i.elements.iter().filter(|e| !e.hidden).collect();
            let is_part = |(e, k): (&&dd::IndexElement, &dd::ForeignKeyElement)| {
                let c = &parent.columns[e.column_opx as usize];
                let is_text = column_type(c).is_ok_and(|t| dtype_is_string_type(t.mtype));
                let is_prefix = is_text && u64::from(e.length) < c.char_length;
                c.name.eq_ignore_ascii_case(&k.referenced_column_name) && !is_prefix
            };
            let kind = !matches!(i.type_, EnumIndexType::Fulltext | EnumIndexType::Spatial);
            kind && parts.len() >= fk.elements.len() && parts.iter().zip(&fk.elements).all(is_part)
        };
        if !parent.indexes.iter().any(begins) {
            return Err(thd.my_error(ER_FK_NO_INDEX_PARENT, &[(&fk.name).into(), name.into()]));
        }
    }
    Ok(())
}

/// `check_if_supported_inplace_alter`
pub fn check_if_supported_inplace_alter(
    thd: &mut Thd,
    info: &mut AlterInplaceInfo,
    old: &DdTable,
    new: &DdTable,
) -> AlterInplaceResult {
    use AlterInplaceResult::*;
    if high_level_read_only() || srv_force_recovery() > 0 {
        let code = match srv_force_recovery() {
            0 => ER_READ_ONLY_MODE,
            _ => ER_INNODB_FORCED_RECOVERY,
        };
        let _ = thd.my_error(code, &[]);
        return Error;
    }
    let Ok(table) = open_dict_table(old) else {
        return NotSupported;
    };
    if table.is_temporary() {
        return NotSupported;
    }
    if check_doc_id(thd, new).is_err() {
        return Error;
    }
    let flags = info.handler_flags;
    if flags & !(INNOBASE_INPLACE_IGNORE | INNOBASE_ALTER_NOREBUILD | INNOBASE_ALTER_REBUILD) != 0 {
        if info.any(ALTER_STORED_COLUMN_TYPE) {
            let instant = info.requested_algorithm == RequestedAlgorithm::Instant;
            info.unsupported_reason = Some(if instant {
                ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_COLUMN_TYPE_INSTANT
            } else {
                ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_COLUMN_TYPE
            });
        }
        return NotSupported;
    }
    let check_foreigns = thd.variables.option_bits & session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS == 0;
    if flags & ADD_FOREIGN_KEY != 0 && check_foreigns {
        return unless(info, ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_FK_CHECK);
    }
    match instant_type(thd, info, &table) {
        Err(_) => return Error,
        Ok(InstantType::Impossible) => {}
        Ok(_) => return Instant,
    }
    let strict = thd.variables.sql_mode & (MODE_STRICT_ALL_TABLES | MODE_STRICT_TRANS_TABLES) != 0;
    if flags & ALTER_COLUMN_NOT_NULLABLE != 0 && !strict {
        return unless(info, ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_NOT_NULL);
    }
    if flags & (ADD_PK_INDEX | DROP_PK_INDEX) == DROP_PK_INDEX {
        return unless(info, ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_NOPK);
    }
    let no_primary = !new.indexes.first().is_some_and(|i| i.type_ == EnumIndexType::Primary);
    if flags & ALTER_COLUMN_NULLABLE != 0 && no_primary && table.first_index().is_unique() {
        return unless(info, ER_PRIMARY_CANT_HAVE_NULL);
    }
    let virtual_columns = ADD_VIRTUAL_COLUMN | DROP_VIRTUAL_COLUMN | ALTER_VIRTUAL_COLUMN_ORDER;
    if flags & virtual_columns != 0
        && (flags & !(virtual_columns | ADD_INDEX | DROP_INDEX) != 0 || !check_v_col_in_order(info))
    {
        return unless(info, ER_UNSUPPORTED_ALTER_INPLACE_ON_VIRTUAL_COLUMN);
    }
    let new_fulltext = info.new_share.keys.iter().zip(&info.indexes);
    let adds_fulltext = new_fulltext
        .filter(|(k, from)| from.is_none() && k.flags & HA_FULLTEXT != 0)
        .count()
        > 0;
    if adds_fulltext && flags & virtual_columns != 0 && !table.has_hidden_doc_id() {
        return unless(info, ER_UNSUPPORTED_ALTER_INPLACE_ON_VIRTUAL_COLUMN);
    }
    let fulltext = has_fulltext(new);
    // The key parts that are new columns
    let mut online = true;
    for e in new.indexes.iter().flat_map(|i| &i.elements) {
        let Some(c) = info
            .create_list
            .get(e.column_opx as usize)
            .filter(|c| c.field.is_none())
        else {
            continue;
        };
        if table.has_fts() && fulltext && is_doc_id(&c.field_name) {
            return unless(info, ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_HIDDEN_FTS);
        }
        if new.columns[e.column_opx as usize].is_auto_increment {
            info.unsupported_reason = Some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_AUTOINC);
            online = false;
        }
        if c.gcol_info.as_ref().is_some_and(|g| !g.stored) {
            info.unsupported_reason = Some(if flags & DROP_VIRTUAL_COLUMN != 0 {
                ER_UNSUPPORTED_ALTER_INPLACE_ON_VIRTUAL_COLUMN
            } else {
                ER_UNSUPPORTED_ALTER_ONLINE_ON_VIRTUAL_COLUMN
            });
            if flags & DROP_VIRTUAL_COLUMN != 0 {
                return NotSupported;
            }
            online = false;
        }
    }
    if flags & ADD_SPATIAL_INDEX != 0 {
        info.unsupported_reason = Some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_GIS);
        online = false;
    }
    if table.has_fts()
        && fulltext
        && let Some(reason) = fts_refusal(info, old)
    {
        return unless(info, reason);
    }
    let rebuilds = innobase_need_rebuild(info);
    info.rebuilds = rebuilds || adds_doc_id(new, &table);
    let spatial = new.indexes.iter().any(|i| i.type_ == EnumIndexType::Spatial);
    if online && (flags & ADD_PK_INDEX != 0 || rebuilds) && (fulltext || spatial) {
        if table.has_fts() {
            return unless(info, ER_INNODB_FT_LIMIT);
        }
        info.unsupported_reason = Some(match spatial {
            true => ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_GIS,
            false => ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_FTS,
        });
        online = false;
    } else if online && adds_fulltext {
        info.unsupported_reason = Some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_FTS);
        online = false;
    }
    if flags & ADD_FOREIGN_KEY != 0 && check_parent_keys(thd, old, new).is_err() {
        return Error;
    }
    if online {
        NoLockAfterPrepare
    } else {
        SharedLockAfterPrepare
    }
}

/// `dd_copy_private`, `dd_copy_table_columns`: what the engine knows of the columns, indexes and the table itself goes over to the new
/// object, and the columns that only the engine sees.
fn copy_private(old: &DdTable, new: &mut DdTable, info: &AlterInplaceInfo) {
    get_extra_columns_and_keys(new);
    if has_hidden_doc_id(old) && !new.columns.iter().any(|c| is_doc_id(&c.name)) {
        keep_doc_id(new);
    }
    let n = info.create_list.len();
    for (c, to) in new.columns.iter_mut().enumerate() {
        let from = if c < n {
            info.create_list[c].field.and_then(|f| old.columns.get(f as usize))
        } else {
            old.columns.iter().find(|o| o.is_se_hidden() && o.name == to.name)
        };
        if let Some(from) = from {
            to.se_private_data.clone_from(&from.se_private_data);
        }
    }
    // `copy_dropped_columns`
    let dropped = old
        .columns
        .iter()
        .filter(|c| c.se_private_data.exists("version_dropped"));
    for c in dropped {
        let ordinal_position = new.columns.len() as u32 + 1;
        new.columns.push(Column {
            ordinal_position,
            ..c.clone()
        });
    }
    new.se_private_id = old.se_private_id;
    new.se_private_data.clone_from(&old.se_private_data);
    new.tablespace_id = old.tablespace_id;
    new.row_format = old.row_format;
    for (to, from) in index_pairs(old, new, info) {
        if let Some(from) = from {
            new.indexes[to]
                .se_private_data
                .clone_from(&old.indexes[from].se_private_data);
        }
        new.indexes[to].tablespace_id = old.indexes[0].tablespace_id;
    }
    for c in new.columns.iter_mut().filter(|c| !c.se_private_data.exists("table_id")) {
        c.se_private_data.set("table_id", old.se_private_id);
    }
}

/// For each index of the new table, with the hidden clustered one, the old one that it is
fn index_pairs(old: &DdTable, new: &DdTable, info: &AlterInplaceInfo) -> Vec<(usize, Option<usize>)> {
    let seen = |t: &DdTable| -> Vec<usize> { (0..t.indexes.len()).filter(|&i| !t.indexes[i].hidden).collect() };
    let (old_seen, new_seen) = (seen(old), seen(new));
    let mut pairs: Vec<(usize, Option<usize>)> = (0..new.indexes.len())
        .filter(|&i| new.indexes[i].hidden)
        .map(|i| {
            (
                i,
                old.indexes
                    .iter()
                    .position(|o| o.hidden && o.name == new.indexes[i].name),
            )
        })
        .collect();
    let kept = new_seen.into_iter().zip(&info.indexes);
    pairs.extend(kept.map(|(i, from)| (i, from.and_then(|f| old_seen.get(f).copied()))));
    pairs
}

/// `dict_col_t::get_phy_pos`: where the column is in a record of the clustered index, and before it in the upper half where its prefix is
fn phy_pos(table: &dict_table_t, col: usize) -> Option<u32> {
    if let Some(p) = table.cols[col].phy_pos {
        return Some(p);
    }
    let index = table.first_index();
    let mut pos = None;
    for (i, f) in index
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.col.ind as usize == col)
    {
        pos = Some(if f.prefix_len != 0 {
            (i as u32) << 16 | 0x8000
        } else {
            pos.unwrap_or(0) | i as u32
        });
    }
    pos
}

/// `DD_instant_col_val_coder::encode`
fn hex(v: &[u8]) -> String {
    v.iter().map(|b| format!("{b:02x}")).collect()
}

/// `commit_instant_drop_col`, `commit_instant_add_col`
fn instant_add_drop(
    thd: &mut Thd,
    table: &dict_table_t,
    old: &DdTable,
    new: &mut DdTable,
    info: &AlterInplaceInfo,
) -> Result<(), dberr_t> {
    let version = table.current_row_version + 1;
    // The number in InnoDB of each column of the server's that is stored
    let share = &info.old_share;
    let stored = |c: usize| share.fields[..c].iter().filter(|f| f.stored_in_db()).count();
    if version == 1 {
        for c in 0..new.columns.len() {
            let n = match info.create_list.get(c) {
                Some(f) if f.field.is_none() || new.columns[c].is_virtual => continue,
                Some(f) => stored(f.field.unwrap_or(0) as usize),
                None => match table.cols.iter().position(|o| *o.name == *new.columns[c].name) {
                    Some(n) => n,
                    None => continue,
                },
            };
            if let Some(p) = phy_pos(table, n) {
                new.columns[c].se_private_data.set("physical_pos", p);
            }
        }
    }
    for &c in &info.dropped_columns {
        let from = &old.columns[c as usize];
        if from.is_virtual {
            continue;
        }
        let pos = phy_pos(table, stored(c as usize)).ok_or(dberr_t::DB_CORRUPTION)?;
        let mut name = format!("{INSTANT_DROP_PREFIX}v{version}_p{pos}_{}", from.name);
        while name.len() > 64 {
            name.pop();
        }
        let mut col = Column {
            name,
            type_: from.type_,
            is_nullable: from.is_nullable,
            is_unsigned: from.is_unsigned,
            hidden: ColumnHidden::HiddenSe,
            ordinal_position: new.columns.len() as u32 + 1,
            char_length: from.char_length,
            numeric_scale: from.numeric_scale,
            numeric_scale_null: false,
            numeric_precision: from.numeric_precision,
            datetime_precision: from.datetime_precision,
            collation_id: from.collation_id,
            elements: from.elements.clone(),
            ..Default::default()
        };
        if let Some(v) = from.se_private_data.get::<u32>("version_added") {
            col.se_private_data.set("version_added", v);
        }
        col.se_private_data.set("version_dropped", version);
        col.se_private_data.set("physical_pos", pos);
        new.columns.push(col);
    }
    // A column that has its prefix in the key is there twice.
    let places = (0..table.cols.len()).filter_map(|c| phy_pos(table, c));
    let next = places.map(|p| if p & 0x8000 != 0 { 2 } else { 1 }).sum::<u32>();
    let added: Vec<usize> = (0..info.create_list.len())
        .filter(|&c| info.create_list[c].field.is_none() && !new.columns[c].is_virtual)
        .collect();
    for (&c, pos) in added.iter().zip(next..) {
        let p = &mut new.columns[c].se_private_data;
        p.set("version_added", version);
        p.set("physical_pos", pos);
    }
    if !added.is_empty() {
        // The default values, as InnoDB stores them
        let mut row = info.new_share.default_values.clone();
        for &c in &added {
            let f = &info.new_share.fields[c];
            if f.has_insert_default_datetime_value_expression() {
                f.store_now(thd, &mut row);
            }
        }
        let def = dd_fill_dict_table(new)?;
        let mut tuple = dtuple_t::default();
        row_init(&mut tuple, &def);
        let columns = HaInnobase::describe_columns(&info.new_share, &def).map_err(|_| dberr_t::DB_CORRUPTION)?;
        HaInnobase::row_to_tuple(&columns, def.is_comp(), &row, &mut tuple);
        let new_stored = |c: usize| info.new_share.fields[..c].iter().filter(|f| f.stored_in_db()).count();
        for &c in &added {
            let p = &mut new.columns[c].se_private_data;
            match tuple.field(new_stored(c)) {
                None => p.set("default_null", 1),
                Some(v) => p.set("default", hex(v).as_str()),
            }
        }
    }
    // Who has an older view of the table does not understand its rows any more.
    let trx_id = ddl::new_trx_id()?;
    new.indexes
        .iter_mut()
        .for_each(|i| i.se_private_data.set("trx_id", trx_id));
    Ok(())
}

/// Makes the new indexes and fills them, but for a FULLTEXT index.
fn add_indexes(
    thd: &mut Thd,
    table: &dict_table_t,
    new: &mut DdTable,
    pairs: &[(usize, Option<usize>)],
) -> Result<(), (dberr_t, Option<(dtuple_t, usize)>)> {
    let added: Vec<usize> = pairs
        .iter()
        .filter(|(_, from)| from.is_none())
        .map(|(to, _)| *to)
        .collect();
    if added.is_empty() {
        return Ok(());
    }
    let failed = |e| (e, None);
    let trx_id = ddl::new_trx_id().map_err(failed)?;
    for &i in &added {
        let id = dict_hdr_get_new_index_id().map_err(failed)?;
        let typ = match new.indexes[i].type_ {
            EnumIndexType::Spatial => DICT_SPATIAL,
            _ => 0,
        };
        let root = match is_fulltext(&new.indexes[i]) {
            true => FIL_NULL,
            false => {
                let root = dict_create_index_tree(table.space, typ, id, table.is_comp()).map_err(failed)?;
                ddl::write_free_tree_log(thd, table.space, root, id).map_err(failed)?;
                root
            }
        };
        let p = &mut new.indexes[i].se_private_data;
        set_index_data(p, id, table.space, table.id, root, trx_id);
    }
    let def = dd_fill_dict_table(new).map_err(failed)?;
    let shared = thd.shared.clone();
    let is_killed = move || shared.killed() != session::KilledState::NotKilled;
    let only_fulltext = added.iter().all(|&i| is_fulltext(&new.indexes[i]));
    for i in added.into_iter().filter(|&i| !is_fulltext(&new.indexes[i])) {
        let n = def.indexes.iter().position(|d| d.name == new.indexes[i].name);
        let n = n.ok_or(failed(dberr_t::DB_CORRUPTION))?;
        let built = crate::vcol::with_sql_mode(thd, || ddl_build_index(&def, n, trx_id, &is_killed));
        built.map_err(|(e, entry)| (e, entry.map(|t| (t, i))))?;
    }
    innodb::log0log::log_sys().flush_to_disk();
    // `alter_stats_norebuild`: a FULLTEXT index has no statistics.
    if !only_fulltext {
        let _ = dict_stats_update(&Arc::new(def));
    }
    Ok(())
}

fn is_fulltext(i: &dd::Index) -> bool {
    i.type_ == EnumIndexType::Fulltext
}

/// The tables of the new FULLTEXT index and, if it is the first, those that all share, and the words of all rows. Returns what the table
/// has in memory of its documents from now on.
fn add_fulltext_index(
    thd: &mut Thd,
    table: &dict_table_t,
    old: &DdTable,
    new: &DdTable,
    index: usize,
) -> HaResult<Arc<fts_t>> {
    let shared = is_shared(old).then(|| (table.space, old.indexes[0].tablespace_id));
    let (mut aux, is_first) = (Aux::new(), !has_common_tables(old));
    fts_create_index_tables(thd, new, &new.indexes[index], shared, &mut aux)?;
    if is_first {
        fts_create_common_tables(thd, new, shared, &mut aux)?;
    } else {
        // What is in the cache is in the rows, too, and comes only once into the new index.
        fts_sync(table, false, true).map_err(convert_error)?;
    }
    let fts = match is_first {
        true => Arc::new(fts_t::default()),
        false => table.fts().map_err(convert_error)?.clone(),
    };
    // The definition that is made now finds it there.
    dict_sys().set_fts(table.id, fts.clone());
    let def = dd_fill_dict_table(new).map_err(convert_error)?;
    if is_first {
        fts_init_new(thd, &def, aux)?;
    } else {
        fts_add_aux(&def, aux)?;
        fts_load_stopword(&def, &stopword_choice(thd)).map_err(convert_error)?;
    }
    let id = new.indexes[index].se_private_data.get::<index_id_t>("id");
    let index = def
        .fts_indexes
        .iter()
        .find(|i| Some(i.id) == id)
        .ok_or(HaError::CRASHED)?;
    build_fulltext_index(thd, &def, index)?;
    Ok(fts)
}

/// Puts the words of all rows into the tables of the index, which are empty.
fn build_fulltext_index(thd: &mut Thd, def: &dict_table_t, index: &fts_index_t) -> HaResult<()> {
    let shared = thd.shared.clone();
    let is_killed = move || shared.killed() != session::KilledState::NotKilled;
    let build = || {
        let suffix = |n| fts_open_aux(def, &fts_index_suffix(index.id, n));
        let tables = (0..FTS_NUM_AUX_INDEX).map(suffix).collect::<DbResult<Vec<_>>>()?;
        let stopwords = def.fts()?.lock.lock().stopword_info.clone();
        let most = ddl_build_fts_index(def, index, &tables, &stopwords, &is_killed)?;
        match most {
            0 => Ok(()),
            _ => fts_update_next_doc_id(def, most.max(def.next_doc_id().saturating_sub(1))),
        }
    };
    build().map_err(|e| convert_error_code_to_mysql(e, def.flags, thd))
}

/// The end of an in-place rebuild, which has copied the rows
pub(crate) fn build_fulltext_indexes(thd: &mut Thd, table: &dict_table_t) -> HaResult<()> {
    if table.has_fts() && table.fts().map_err(convert_error)?.is_rebuild.swap(false, Relaxed) {
        for index in &table.fts_indexes {
            build_fulltext_index(thd, table, index)?;
        }
        dict_stats_forget_copied_rows(table);
    }
    Ok(())
}

/// `fts_drop_index` for the indexes that the new table has no more
fn drop_fulltext_indexes(thd: &mut Thd, table: &dict_table_t, old: &DdTable, new: &DdTable) -> HaResult<()> {
    let id = |i: &dd::Index| i.se_private_data.get::<index_id_t>("id");
    let kept: Vec<_> = new.indexes.iter().map(id).collect();
    if has_fulltext(old) && !has_fulltext(new) && !has_hidden_doc_id(old) {
        return fts_drop_tables(thd, old, "");
    }
    for i in old.indexes.iter().filter(|i| is_fulltext(i) && !kept.contains(&id(i))) {
        fts_drop_tables(thd, old, &format!("{:016x}_", id(i).unwrap_or(0)))?;
    }
    if has_fulltext(old) && !has_fulltext(new) {
        fts_empty_common_tables(table).map_err(convert_error)?;
    }
    Ok(())
}

/// `innobase_rec_to_mysql`, `print_keydup_error`: the value that is there twice
fn report_duplicate(thd: &mut Thd, info: &AlterInplaceInfo, new: &DdTable, entry: &dtuple_t, index: usize) -> Reported {
    let share = &info.new_share;
    let name = &new.indexes[index].name;
    let mut table = handler::Table::new(share.clone());
    let key = share.keys.iter().find(|k| k.name == *name);
    for (part, n) in key.iter().flat_map(|k| k.user_parts()).zip(0..) {
        let f = &share.fields[part.field_index as usize];
        store_entry_field(f, &mut table.record[0], entry, n);
    }
    table.print_keydup_error(thd, key, None)
}

/// `innobase_fts_check_doc_id_col`, and the warning that a column will be added
fn check_doc_id_col(thd: &mut Thd, info: &AlterInplaceInfo, new: &DdTable) -> HaResult<()> {
    if let Some(f) = info.new_share.fields.iter().find(|f| is_doc_id(&f.field_name)) {
        let is_number = f.field_type() == FieldType::Longlong && !f.is_nullable() && f.is_unsigned();
        let error = match (f.field_name == FTS_DOC_ID, is_number && !f.is_virtual_gcol()) {
            (false, _) => ER_WRONG_COLUMN_NAME,
            (true, false) => ER_INNODB_FT_WRONG_DOCID_COLUMN,
            (true, true) => return Ok(()),
        };
        let _ = thd.my_error(error, &[(&f.field_name).into()]);
        return Err(HaError::GENERIC);
    }
    let old: Option<&DdTable> = info.old_share.dd_table.as_ref().and_then(|d| d.downcast_ref());
    if !has_hidden_doc_id(new) && old.is_some_and(|old| !has_hidden_doc_id(old)) {
        let text = b"InnoDB rebuilding table to add column FTS_DOC_ID".to_vec();
        thd.push_warning_text(Severity::Warning, HaError::WRONG_INDEX.0 as u32, text);
    }
    Ok(())
}

/// The part of `prepare_inplace_alter_table_impl` about the options
pub fn prepare_inplace_alter_table(thd: &mut Thd, info: &AlterInplaceInfo, new: &DdTable) -> HaResult<()> {
    refuse_geographic_rtrees(thd, new)?;
    let flags = info.handler_flags & !INNOBASE_INPLACE_IGNORE;
    let instant = ADD_VIRTUAL_COLUMN | DROP_VIRTUAL_COLUMN | ALTER_COLUMN_NAME;
    let adds_column = flags & (ADD_STORED_BASE_COLUMN | DROP_STORED_COLUMN) != 0;
    if flags & !instant != 0 && (info.rebuilds || !adds_column) {
        let mut options = create_table_info_t::new(thd, info.create_info, true);
        if flags & CHANGE_CREATE_OPTION != 0
            && let Some(option) = options.create_options_are_invalid(None)
        {
            let _ = thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &["InnoDB".into(), option.into()]);
            return Err(HaError::GENERIC);
        }
        let made = options.innobase_table_flags(new, &info.new_share);
        let made = made.map_err(|_| HaError::GENERIC)?;
        if info.rebuilds && made.is_compressed {
            return Err(HaError::UNSUPPORTED);
        }
    }
    if adds_column {
        check_column_names(thd, &info.new_share)?;
    }
    if info.rebuilds || adds_column {
        create_table_info_t::new(thd, info.create_info, true).warn_of_wrong_compression();
    }
    let only_options = info.handler_flags & INNOBASE_ALTER_DATA == CHANGE_CREATE_OPTION && !info.rebuilds;
    if info.any(INNOBASE_ALTER_DATA) && !only_options && has_fulltext(new) {
        check_doc_id_col(thd, info, new)?;
    }
    let all = info.new_share.keys.iter().zip(&info.indexes);
    let added = all.filter(|(k, from)| k.flags & HA_FULLTEXT != 0 && (info.rebuilds || from.is_none()));
    if added.count() > 1 {
        let _ = thd.my_error(ER_INNODB_FT_LIMIT, &[]);
        return Err(HaError::GENERIC);
    }
    Ok(())
}

/// `inplace_alter_table` with `prepare_…` and `commit_…`
pub fn inplace_alter_table(thd: &mut Thd, info: &AlterInplaceInfo, old: &DdTable, new: &mut DdTable) -> HaResult<()> {
    if info.any(ADD_FOREIGN_KEY) && has_fk_on_s_base_col(new, &info.new_share) {
        let _ = thd.my_error(ER_CANNOT_ADD_FOREIGN_BASE_COL_STORED, &[]);
        return Err(HaError::GENERIC);
    }
    check_index_names(thd, new)?;
    let table = open_dict_table(old).map_err(convert_error)?;
    check_index_col_length(new, table.flags).map_err(|e| {
        let _ = convert_error_code_to_mysql(e, table.flags, thd);
        HaError::GENERIC
    })?;
    let _ = dict_stats_update_before_ddl(&table);
    let kind = instant_type(thd, info, &table).map_err(|_| HaError::GENERIC)?;
    copy_private(old, new, info);
    // `commit_get_autoinc`: a number that the table has is passed over when it is opened again.
    let next = (info.auto_increment_value).unwrap_or_else(|| *table.state.autoinc.enter());
    if next > 0 && info.new_share.found_next_number_field.is_some() {
        dd_set_autoinc(&mut new.se_private_data, next);
    }
    let flags = table.flags;
    let pairs = index_pairs(old, new, info);
    if kind == InstantType::AddDropColumn {
        instant_add_drop(thd, &table, old, new, info).map_err(|e| convert_error_code_to_mysql(e, flags, thd))?;
        // MySQL has another `dict_table_t` from here on, which nobody has changed yet.
        table.state.update_time.store(0, Relaxed);
    }
    if let Err((e, entry)) = add_indexes(thd, &table, new, &pairs) {
        if let Some((entry, i)) = entry.filter(|_| e == dberr_t::DB_DUPLICATE_KEY) {
            report_duplicate(thd, info, new, &entry, i);
            return Err(HaError::GENERIC);
        }
        if let Some((code, text)) = crate::vcol::take_error().filter(|_| e == dberr_t::DB_COMPUTE_VALUE_FAILED) {
            let _ = thd.my_message(code, text);
        }
        return Err(convert_error_code_to_mysql(e, flags, thd));
    }
    let fulltext = pairs
        .iter()
        .find(|(to, from)| from.is_none() && is_fulltext(&new.indexes[*to]));
    let fts = match fulltext {
        Some((i, _)) => Some(add_fulltext_index(thd, &table, old, new, *i)?),
        None => None,
    };
    drop_fulltext_indexes(thd, &table, old, new)?;
    // What is dropped goes when the dictionary has forgotten it.
    for (i, ix) in old.indexes.iter().enumerate() {
        if !pairs.iter().any(|(_, from)| *from == Some(i)) {
            let p = &ix.se_private_data;
            let (Some(root), Some(id)) = (p.get("root").filter(|r| *r != FIL_NULL), p.get("id")) else {
                continue;
            };
            ddl::drop_tree_log(thd, table.space, root, id);
        }
    }
    dict_persist_evict(table.id);
    if let Some(fts) = fts {
        dict_sys().set_fts(table.id, fts);
    }
    ddl::write_remove_cache_log(thd, table.id);
    Ok(())
}
