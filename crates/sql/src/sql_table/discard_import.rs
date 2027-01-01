// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_discard_or_import_tablespace).

//! ALTER TABLE … DISCARD TABLESPACE, IMPORT TABLESPACE, for a table or some of its partitions.

use super::build_table_filename;
use crate::handler::{open_as, table_storage_engine};
use crate::lock::lock_table_names;
use crate::sql_base::find_temporary_table;
use crate::table::TableName;
use dd::dd_table_share::open_table_def;
use dd::{AbstractTable, DictionaryClient, Table};
use errors::*;
use parser::LexString;
use session::{Reported, Thd};
use std::sync::Arc;

/// `names` is there if the statement says PARTITION; `None` in it is ALL.
pub(super) fn discard_or_import_tablespace(
    thd: &mut Thd,
    name: &TableName,
    discard: bool,
    names: Option<Option<Vec<LexString>>>,
) -> Result<(), Reported> {
    if find_temporary_table(thd, &name.db, &name.table_name).is_some() {
        return Err(thd.my_error(ER_CANNOT_DISCARD_TEMPORARY_TABLE, &[]));
    }
    lock_table_names(thd, std::slice::from_ref(name), true, false)?;
    let db_and_name = [(&name.db).into(), (&name.table_name).into()];
    let old = match DictionaryClient::acquire_abstract_table(thd, &name.db, &name.table_name)? {
        Some(AbstractTable::Table(table)) => table,
        Some(AbstractTable::View(_)) => {
            let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
            return Err(thd.my_error(ER_WRONG_OBJECT, &args));
        }
        None => return Err(thd.my_error(ER_NO_SUCH_TABLE, &db_and_name)),
    };
    let hton = table_storage_engine(thd, &old)?;
    let path = build_table_filename(&name.db, &name.table_name, "", 0);
    let share = open_table_def(thd, &old, &open_as(&name.db, &name.table_name, &path), hton.clone())?;
    let mut numbers = Vec::new();
    match (&share.part_info, names) {
        (None, None) => (),
        (None, Some(_)) => return Err(thd.my_error(ER_PARTITION_MGMT_ON_NONPARTITIONED, &[])),
        (Some(info), None | Some(None)) => numbers.extend(0..info.get_tot_partitions()),
        (Some(info), Some(Some(names))) => {
            for part in names.iter().map(|n| String::from_utf8_lossy(n).into_owned()) {
                let Some(found) = info.find_name(&part) else {
                    return Err(thd.my_error(ER_UNKNOWN_PARTITION, &[(&part).into(), (&name.table_name).into()]));
                };
                numbers.extend(found);
            }
            numbers.sort_unstable();
            numbers.dedup();
        }
    }
    let mut new = Table::clone(&old);
    if let Err(e) = hton.discard_or_import_tablespace(thd, &path, &mut new, discard, &numbers) {
        return Err(handler::Table::new(Arc::new(share)).print_error(thd, e));
    }
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}
