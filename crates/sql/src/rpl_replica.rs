// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (the statements of replication, check_database_filters, all_tables_not_ok).

//! The border to replication, which runs statements itself and so stands above this crate.

use crate::lock_tables::tables_of_ddl;
use crate::sql_parse::Command;
use crate::sql_trigger::table_of_trigger;
use errors::{ER_NOT_SUPPORTED_YET, ER_REPLICA_IGNORED_TABLE};
use parser::*;
use protocol::Protocol;
use session::{EnumServerCommand, Reported, Slot, Sqlcom, Thd};
use std::sync::{Arc, OnceLock};

/// `Rpl_filter`: what of a source is not for this server
pub trait Filter: Send + Sync {
    /// `of_database`: the statement makes, changes or drops it.
    fn db_ok(&self, db: &[u8], of_database: bool) -> bool;
    /// `None` when no rule speaks of tables, else whether a statement that changes these, as (database, table), is done
    fn tables_ok(&self, tables: &[(Vec<u8>, Vec<u8>)]) -> Option<bool>;
}

/// What a statement from the log of a source brings along. Only the threads that apply have it.
#[derive(Default)]
pub struct Replicated {
    pub filter: Option<Arc<dyn Filter>>,
    /// The tables that an UPDATE of several tables changes, a bit for each
    pub table_map_for_update: u64,
}

impl Slot for Replicated {}

pub trait Replication: Send + Sync {
    /// CHANGE REPLICATION SOURCE TO, CHANGE REPLICATION FILTER, START REPLICA, STOP REPLICA
    fn execute(&self, command: Command, statement: Statement) -> Result<(), Reported>;
    /// BINLOG
    fn binlog_statement(&self, thd: &mut Thd, argument: &[u8]) -> Result<(), Reported>;
    /// RESET REPLICA
    fn reset_replica(&self, thd: &mut Thd, channel: Option<&[u8]>, all: bool) -> Result<(), Reported>;
    /// FLUSH RELAY LOGS
    fn flush_relay_logs(&self, thd: &mut Thd, channel: Option<&[u8]>) -> Result<(), Reported>;
    /// SHOW REPLICA STATUS, SHOW REPLICAS, SHOW RELAYLOG EVENTS
    fn show(&self, command: Command, show: PtShow) -> Result<(), Reported>;
    /// COM_BINLOG_DUMP, COM_BINLOG_DUMP_GTID, COM_REGISTER_SLAVE
    fn other(&self, thd: &mut Thd, protocol: &mut Protocol, command: EnumServerCommand, packet: &[u8]) -> bool;
}

/// Brought by the program at the start
pub static REPLICATION: OnceLock<&'static dyn Replication> = OnceLock::new();

pub(crate) fn replication(thd: &mut Thd) -> Result<&'static dyn Replication, Reported> {
    match REPLICATION.get() {
        Some(replication) => Ok(*replication),
        None => Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["replication".into()])),
    }
}

/// What the filter of the channel says of a statement: `Ok(false)` passes over it, and so does `ER_REPLICA_IGNORED_TABLE`.
pub(crate) fn passes_filters(thd: &mut Thd, statement: &Statement) -> Result<bool, Reported> {
    use Sqlcom::*;
    let replicated = thd.slot::<Replicated>();
    let (Some(filter), map) = (replicated.filter.clone(), replicated.table_map_for_update) else {
        return Ok(true);
    };
    let command = thd.sql_command;
    let in_transaction = [Begin, Commit, Savepoint, Rollback, RollbackToSavepoint].contains(&command);
    let in_xa = [XaStart, XaEnd, XaCommit, XaRollback].contains(&command);
    let of_database = [CreateDb, AlterDb, DropDb].contains(&command);
    if let Some(db) = thd.db().filter(|_| !in_transaction && !in_xa)
        && !filter.db_ok(db, of_database)
    {
        return Ok(false);
    }
    if let Statement::DropTrigger { name, .. } = statement {
        // It may be missing because its table is not for this server.
        let Some((db, table)) = table_of_trigger(thd, name)? else {
            return Ok(false);
        };
        return check_tables(thd, &*filter, &[(db.into_bytes(), table.into_bytes())]);
    }
    let Some(tables) = updated_tables(statement, map) else {
        return Ok(true);
    };
    let current = thd.db().map_or(Vec::new(), |db| db.to_vec());
    let named = |t: TableIdent| (t.db.map_or(current.clone(), |db| db.to_vec()), t.table.to_vec());
    check_tables(thd, &*filter, &tables.into_iter().map(named).collect::<Vec<_>>())
}

fn check_tables(thd: &mut Thd, filter: &dyn Filter, tables: &[(Vec<u8>, Vec<u8>)]) -> Result<bool, Reported> {
    match filter.tables_ok(tables) {
        Some(false) => Err(thd.my_error(ER_REPLICA_IGNORED_TABLE, &[])),
        _ => Ok(true),
    }
}

/// The tables that are `updating`; `None` for a statement without tables, or one whose tables are not known from its text. `map`: which of those of an
/// UPDATE of several tables are.
fn updated_tables(statement: &Statement, map: u64) -> Option<Vec<TableIdent>> {
    Some(match statement {
        Statement::Insert(s) => vec![s.table_ident.clone()],
        Statement::LoadTable(s) => vec![s.table.clone()],
        Statement::CreateTable(s) => vec![s.table_name.clone()],
        Statement::DropTable {
            drop_temporary: true,
            drop_if_exists: true,
            ..
        } => return None,
        Statement::DropTable { tables, .. } | Statement::DropView { tables, .. } => tables.clone(),
        Statement::CreateView(s) => vec![s.table_ident.clone()],
        Statement::CreateTrigger(s) => vec![s.table_ident.clone()],
        Statement::AnalyzeTable { tables, .. }
        | Statement::OptimizeTable { tables, .. }
        | Statement::RepairTable { tables, .. } => tables.clone(),
        Statement::Update(s) => {
            let mut all = Vec::new();
            s.join_table_list.iter().for_each(|t| tables_of(t, &mut all));
            if all.len() == 1 {
                return Some(vec![all.remove(0).0]);
            }
            if map == 0 {
                return None;
            }
            let all = all.into_iter().enumerate();
            all.filter(|(i, _)| map & 1 << i != 0).map(|(_, (t, _))| t).collect()
        }
        Statement::Delete(s) => match &s.tables {
            DeleteTables::Single { table_ident, .. } => vec![table_ident.clone()],
            DeleteTables::Multi {
                table_list,
                join_table_list,
            } => {
                let mut all = Vec::new();
                join_table_list.iter().for_each(|t| tables_of(t, &mut all));
                let named = |t: &TableIdent| {
                    let alias = all.iter().find(|(_, alias)| alias.as_ref() == Some(&t.table));
                    alias.filter(|_| t.db.is_none()).map_or(t.clone(), |(t, _)| t.clone())
                };
                table_list.iter().map(named).collect()
            }
        },
        ddl => match tables_of_ddl(ddl) {
            tables if tables.is_empty() => return None,
            tables => tables,
        },
    })
}

/// The tables of a FROM clause in the order of the text, with their other names
fn tables_of(table: &PtTableReference, all: &mut Vec<(TableIdent, Option<LexString>)>) {
    match &table.kind {
        TableReferenceKind::TableFactorTableIdent(t) => all.push((t.table_ident.clone(), t.opt_table_alias.clone())),
        TableReferenceKind::TableReferenceListParens { table_list } => {
            table_list.iter().for_each(|t| tables_of(t, all))
        }
        TableReferenceKind::TableFactorJoinedTable { joined_table } => tables_of(joined_table, all),
        TableReferenceKind::JoinedTable(join) => {
            tables_of(&join.left, all);
            tables_of(&join.right, all);
        }
        TableReferenceKind::TableFactorFunction(_) | TableReferenceKind::DerivedTable(_) => {}
    }
}
