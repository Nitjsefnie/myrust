// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (discard_or_import_tablespace), storage/innobase/row/row0mysql.cc
// (row_discard_tablespace_for_mysql), storage/innobase/dict/dict0dd.cc (dd_table_discard_tablespace).

//! DISCARD TABLESPACE, IMPORT TABLESPACE.

use crate::create_table_info::printf_error;
use crate::ddl;
use crate::dict0dd::*;
use crate::ha_innodb::convert_error;
use crate::hton::{dd_set_autoinc, open_dict_table, thd_to_trx};
use dd::cache::Object;
use dd::{DictionaryClient, Kind, Table as DdTable};
use errors::*;
use handler::HaResult;
use innodb::db0err::*;
use innodb::dict0boot::*;
use innodb::dict0dict::*;
use innodb::dict0mem::*;
use innodb::dict0sdi::*;
use innodb::fil0fil::*;
use innodb::row0import::*;
use innodb::row0quiesce::cfg_path;
use innodb::univ::*;
use session::{Severity, Thd};
use std::sync::Arc;

/// `ut_strerr`, for what an import can end with
fn ut_strerr(e: dberr_t) -> &'static str {
    use dberr_t::*;
    match e {
        DB_CORRUPTION => "Data structure corruption",
        DB_TABLESPACE_NOT_FOUND | DB_NOT_FOUND => "Tablespace not found",
        DB_UNSUPPORTED => "Unsupported",
        DB_IO_ERROR => "I/O error",
        DB_TABLESPACE_EXISTS => "Tablespace already exists",
        DB_ERROR => "Generic error",
        _ => "Generic error",
    }
}

/// `dd_is_discarded`
pub(crate) fn is_discarded(t: &DdTable) -> bool {
    t.se_private_data.get_bool("discard").unwrap_or(false)
}

/// `dd_tablespace_set_state` of the table's own tablespace
fn set_state(thd: &mut Thd, t: &DdTable, state: &str) {
    let Some(id) = t.indexes.first().map(|i| i.tablespace_id.0) else {
        return;
    };
    if let Ok(Some(Object::Tablespace(mut space))) = DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id) {
        Arc::make_mut(&mut space).se_private_data.set("state", state);
        DictionaryClient::update(thd, space);
    }
}

/// `table->name` for a message
fn shown(name: &str) -> String {
    let (db, table) = name.split_once('/').unwrap_or(("", name));
    format!("`{db}`.`{table}`")
}

/// `ha_innobase::discard_or_import_tablespace`, of a table or a partition as a table
pub(crate) fn discard_or_import(thd: &mut Thd, t: &mut DdTable, discard: bool) -> HaResult<()> {
    let table = open_dict_table(t).map_err(convert_error)?;
    if table.space == TRX_SYS_SPACE {
        let _ = thd.my_error(ER_TABLE_IN_SYSTEM_TABLESPACE, &[(&table.name).into()]);
        return Err(HaError::TABLE_NEEDS_UPGRADE);
    }
    if table.flags >> DICT_TF_POS_SHARED_SPACE & 1 != 0 || innodb::dict0crea::fsp_is_shared(table.space) {
        let text = format!(
            "InnoDB: Cannot {} table `{}` because it is in a general tablespace. It must be file-per-table.",
            if discard { "discard" } else { "import" },
            table.name
        );
        printf_error(thd, ER_NOT_ALLOWED_COMMAND, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    if discard {
        return discard_tablespace(thd, t, &table).map_err(convert_error);
    }
    if fil_space_get(table.space).is_some() {
        let _ = thd.my_error(ER_TABLESPACE_EXISTS, &[(&table.name).into()]);
        return Err(HaError::TABLE_EXIST);
    }
    import_tablespace(thd, t, &table)
}

/// `ib_senderrf` of a warning
pub(crate) fn warn(thd: &mut Thd, code: u32, text: &str) {
    thd.push_warning_text(Severity::Warning, code, format!("InnoDB: {text}").into_bytes());
}

/// `row_discard_tablespace_for_mysql`: the table gets another number, so that purge does not look for its old rows in a file that is
/// imported later. The file goes when the statement has ended.
fn discard_tablespace(thd: &mut Thd, t: &mut DdTable, table: &dict_table_t) -> DbResult<()> {
    match fil_space_get(table.space) {
        Some(space) => ddl::write_drop_space_log(thd, table.space, &space.path()),
        None => warn(
            thd,
            ER_TABLESPACE_MISSING,
            &format!("Tablespace is missing for table {}.", table.name),
        ),
    }
    let id = dict_hdr_get_new_table_id()?;
    ddl::write_remove_cache_log(thd, table.id);
    ddl::write_remove_cache_log(thd, id);
    t.se_private_id = id;
    for c in &mut t.columns {
        c.se_private_data.set("table_id", id);
    }
    for i in &mut t.indexes {
        i.se_private_data.set("root", FIL_NULL);
        i.se_private_data.set("table_id", id);
    }
    t.se_private_data.set_bool("discard", true);
    set_state(thd, t, "discarded");
    Ok(())
}

/// `row_import_for_mysql`, and what the dictionary keeps of it
fn import_tablespace(thd: &mut Thd, t: &mut DdTable, table: &dict_table_t) -> HaResult<()> {
    let id = t.indexes.first().map_or(0, |i| i.tablespace_id.0);
    let space = match DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id) {
        Ok(Some(Object::Tablespace(space))) => space,
        _ => return Err(HaError::TABLESPACE_MISSING),
    };
    let path = space.files.first().map(|f| f.filename.clone()).unwrap_or_default();
    let (mut cfg_missing, mut converts, mut messages) = (false, false, Messages::new());
    let done = row_import_for_mysql(table, &path, &mut cfg_missing, &mut converts, &mut messages);
    if cfg_missing {
        let text = format!(
            "IO Read error: (2, No such file or directory) Error opening '{}', will attempt to import without schema verification",
            cfg_path(&path)
        );
        warn(thd, ER_IO_READ_ERROR, &text);
    }
    for text in &messages {
        let _ = thd.my_error(ER_TABLE_SCHEMA_MISMATCH, &[text.into()]);
    }
    let name = shown(&table.name);
    let imported = match done {
        Ok(imported) => imported,
        Err(e) => {
            if converts {
                let text = format!("Cannot reset LSNs in table {name} : {}", ut_strerr(e));
                let _ = thd.my_error(ER_INTERNAL_ERROR, &[(&text).into()]);
            } else {
                // `row_import_error`
                let (number, text) = (e as u32, ut_strerr(e));
                let text = format!("ALTER TABLE {name} IMPORT TABLESPACE failed with error {number} : '{text}'");
                warn(thd, ER_INNODB_IMPORT_ERROR, &text);
            }
            if fil_space_get(table.space).is_some() {
                // The file stays, and is nobody's.
                innodb::buf0buf::buf_pool().LRU_remove_pages(table.space);
                fil_space_free(table.space);
            }
            return Err(convert_error(e));
        }
    };
    // `dd::sdi::drop_all_for_table`: what the other server has written about its table
    let own = |e: dberr_t| convert_error(e);
    let pool = innodb::buf0buf::buf_pool();
    let sdi = dict_sdi_read_all(&pool, table.space).map_err(own)?;
    for (kind, id, _) in sdi.into_iter().flatten() {
        dict_sdi_set(table.space, (kind, id), None, thd_to_trx(thd)).map_err(own)?;
    }
    for i in &mut t.indexes {
        let id = i.se_private_data.get::<index_id_t>("id");
        if let Some(root) = imported.roots.iter().find(|r| Some(r.0) == id) {
            i.se_private_data.set("root", root.1);
        }
    }
    t.se_private_data.remove("discard");
    set_state(thd, t, "normal");
    dict_sys().remove(table.id);
    ddl::write_remove_cache_log(thd, table.id);
    if t.columns.iter().any(|c| c.is_auto_increment) && imported.autoinc > 0 {
        dd_set_autoinc(&mut t.se_private_data, imported.autoinc);
    }
    let loaded = dd_fill_dict_table(t).map_err(own)?;
    row_import_set_sys_max_row_id(&loaded).map_err(own)?;
    Ok(())
}
