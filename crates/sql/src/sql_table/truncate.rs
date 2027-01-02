// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_truncate.cc.

//! TRUNCATE TABLE.

use super::build_table_filename;
use super::create::create_temporary_table;
use super::drop::drop_temporary_table;
use super::like::without_engine_data;
use crate::handler::{ha_create_table, ha_delete_table, note_atomicity, open_as, table_storage_engine};
use crate::lock::lock_table_names;
use crate::sql_alter::HA_LEX_CREATE_TMP_TABLE;
use crate::sql_base::{TemporaryTables, find_temporary_table};
use crate::statement_log;
use crate::table::{TableName, table_name};
use dd::dd_table::get_implicit_tablespace_options;
use dd::{AbstractTable, DictionaryClient, Table};
use errors::*;
use handler::*;
use parser::TableIdent;
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{Reported, Thd};
use std::sync::Arc;

/// `Sql_cmd_truncate_table::execute`
pub fn truncate_table(thd: &mut Thd, ident: &TableIdent) -> Result<(), Reported> {
    let name = table_name(thd, ident)?;
    if let Some(place) = find_temporary_table(thd, &name.db, &name.table_name) {
        match statement_log::logs_temporary(thd) {
            true => binlog::session_log::add_to_accessed_dbs(thd, name.db.as_bytes()),
            false => statement_log::is_not_logged(thd),
        }
        let result = truncate_temporary(thd, &name, place);
        return super::create::end_statement(thd, result);
    }
    lock_table_names(thd, std::slice::from_ref(&name), true, false)?;
    let no_table = |thd: &mut Thd| {
        let args = [(&name.db).into(), (&name.table_name).into()];
        Err(thd.my_error(ER_NO_SUCH_TABLE, &args))
    };
    let def = match DictionaryClient::acquire_abstract_table(thd, &name.db, &name.table_name)? {
        Some(AbstractTable::Table(def)) => def,
        _ => return no_table(thd),
    };
    let hton = table_storage_engine(thd, &def)?;
    // fk_truncate_illegal_if_parent
    if thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS == 0 {
        for fk in DictionaryClient::fetch_foreign_key_parents(thd, &name.db, &name.table_name)? {
            if !name.is(&fk.child_schema_name, &fk.child_table_name) {
                let text = format!(
                    "`{}`.`{}`, CONSTRAINT `{}`",
                    fk.child_schema_name, fk.child_table_name, fk.fk_name
                );
                return Err(thd.my_error(ER_TRUNCATE_ILLEGAL_FK, &[(&text).into()]));
            }
        }
    }
    let path = build_table_filename(&name.db, &name.table_name, "", 0);
    let mut new = Table::clone(&def);
    let result = if hton.flags() & HTON_CAN_RECREATE != 0 {
        // The table is made again; its number stays.
        let autoextend_size = get_implicit_tablespace_options(thd, &def)?;
        // It may fail, so it comes before the first change.
        let share = dd::dd_table_share::open_table_def(thd, &def, &open_as(&name.db, &def.name, &path), hton.clone())?;
        let deleted = ha_delete_table(thd, &hton, &path, &name.db, &name.table_name, &def, false);
        without_engine_data(&mut new);
        // The engine keeps the columns and indexes that it has added, but for columns that are gone (`dd_clear_instant_table`).
        let is_there = |c: &&dd::Column| !c.se_private_data.exists("version_dropped");
        new.columns = def.columns.iter().filter(is_there).cloned().collect();
        new.columns
            .iter_mut()
            .for_each(|c| c.se_private_data = Default::default());
        new.indexes = def.indexes.clone();
        for index in &mut new.indexes {
            (index.se_private_data, index.tablespace_id) = Default::default();
        }
        // It stays where it is, whatever `innodb_file_per_table` says by now.
        (new.id, new.tablespace_id) = (def.id, def.tablespace_id);
        for (to, from) in new.partitions.iter_mut().zip(&def.partitions) {
            to.tablespace_id = from.tablespace_id;
            for (to, from) in to.subpartitions.iter_mut().zip(&from.subpartitions) {
                to.tablespace_id = from.tablespace_id;
            }
        }
        let is_explicit = def.options.get_bool("explicit_tablespace").unwrap_or(false);
        let info = HaCreateInfo {
            db_type: Some(hton.clone()),
            tablespace: share
                .tablespace
                .clone()
                .filter(|_| is_explicit)
                .or(Some("innodb_file_per_table".into())),
            row_type: share.real_row_type,
            autoextend_size,
            ..HaCreateInfo::default()
        };
        match deleted {
            Err(e) => Err(handler::Table::new(Arc::new(share)).print_error(thd, e)),
            Ok(()) => ha_create_table(thd, &path, &name.db, &info, &hton, &mut new),
        }
    } else {
        note_atomicity(thd, &hton);
        handler_truncate(thd, &name.db, &path, &hton, &def, &mut new)
    };
    if result.is_ok() {
        DictionaryClient::update(thd, Arc::new(new));
    }
    super::create::end_statement(thd, result)
}

/// `truncate_temporary`
fn truncate_temporary(thd: &mut Thd, name: &TableName, place: usize) -> Result<(), Reported> {
    let hton = thd.slot::<TemporaryTables>().tables[place].share.db_type.clone();
    if hton.flags() & HTON_CAN_RECREATE == 0 {
        let mut list = thd.take_slot::<TemporaryTables>();
        let table = list.tables[place].table.as_mut().expect("no statement has it");
        let emptied = table.ha_delete_all_rows(thd);
        let result = emptied.map_err(|e| table.print_error(thd, e));
        thd.put_slot(list);
        return result;
    }
    let mut def = thd.slot::<TemporaryTables>().tables[place].tmp_table_def.clone();
    without_engine_data(&mut def);
    let old = &thd.slot::<TemporaryTables>().tables[place];
    let (path, binlog_drop) = (old.share.normalized_path.clone(), old.binlog_drop);
    let row_type = old.share.real_row_type;
    drop_temporary_table(thd, name);
    let info = HaCreateInfo {
        db_type: Some(hton.clone()),
        options: HA_LEX_CREATE_TMP_TABLE,
        row_type,
        ..HaCreateInfo::default()
    };
    let mut made = create_temporary_table(thd, name, &path, &info, &hton, def)?;
    made.binlog_drop = binlog_drop;
    thd.slot::<TemporaryTables>().tables.insert(place, made);
    Ok(())
}

/// `handler_truncate`: the engine empties the table that is open.
fn handler_truncate(
    thd: &mut Thd,
    db: &str,
    path: &str,
    hton: &Arc<dyn Handlerton>,
    def: &Arc<Table>,
    new: &mut Table,
) -> Result<(), Reported> {
    let share = dd::dd_table_share::open_table_def(thd, def, &open_as(db, &def.name, path), hton.clone())?;
    let mut table = handler::Table::open(thd, Arc::new(share), 0)?;
    let (file, mut cx, _) = table.parts(thd);
    let truncated = file.truncate(&mut cx, new);
    let result = truncated.map_err(|e| table.print_error(thd, e));
    let _ = table.close();
    result
}
