// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (THD::decide_logging_format, issue_unsafe_warnings, is_dml_gtid_compatible, is_ddl_gtid_compatible).

//! Whether the log gets the text of a statement or the rows it changes, and what it may not do because of the log.

use crate::handler::{ha_default_handlerton, ha_resolve_by_name};
use crate::prelocking::{self, Prelocked};
use binlog::gtid_mode;
use binlog::session_log::{self, SessionLog};
use binlog_event::gtid::GtidSpecification;
use errors::*;
use handler::*;
use parser::{CreateTableDefinition, PtCreateTableOption, Statement, TableType};
use query::Resolver;
use session::{GLOBAL, Reported, Severity, Slot, Sqlcom, Thd};

/// `binlog_format`
const BINLOG_FORMAT_MIXED: u64 = 0;
pub(crate) const BINLOG_FORMAT_STMT: u64 = 1;

/// `binlog_unsafe_warning_flags`: told when the text is written.
#[derive(Default)]
struct UnsafeFlags(u32);

impl Slot for UnsafeFlags {}

/// `LEX::binlog_stmt_unsafe_errcode`, by the bit
const BINLOG_STMT_UNSAFE_ERRCODE: [u32; 26] = [
    ER_BINLOG_UNSAFE_LIMIT,
    ER_BINLOG_UNSAFE_SYSTEM_TABLE,
    ER_BINLOG_UNSAFE_AUTOINC_COLUMNS,
    ER_BINLOG_UNSAFE_UDF,
    ER_BINLOG_UNSAFE_SYSTEM_VARIABLE,
    ER_BINLOG_UNSAFE_SYSTEM_FUNCTION,
    ER_BINLOG_UNSAFE_NONTRANS_AFTER_TRANS,
    ER_BINLOG_UNSAFE_MULTIPLE_ENGINES_AND_SELF_LOGGING_ENGINE,
    ER_BINLOG_UNSAFE_MIXED_STATEMENT,
    ER_BINLOG_UNSAFE_INSERT_IGNORE_SELECT,
    ER_BINLOG_UNSAFE_INSERT_SELECT_UPDATE,
    ER_BINLOG_UNSAFE_WRITE_AUTOINC_SELECT,
    ER_BINLOG_UNSAFE_REPLACE_SELECT,
    ER_BINLOG_UNSAFE_CREATE_IGNORE_SELECT,
    ER_BINLOG_UNSAFE_CREATE_REPLACE_SELECT,
    ER_BINLOG_UNSAFE_CREATE_SELECT_AUTOINC,
    ER_BINLOG_UNSAFE_UPDATE_IGNORE,
    ER_BINLOG_UNSAFE_INSERT_TWO_KEYS,
    ER_BINLOG_UNSAFE_AUTOINC_NOT_FIRST,
    ER_BINLOG_UNSAFE_FULLTEXT_PLUGIN,
    ER_BINLOG_UNSAFE_SKIP_LOCKED,
    ER_BINLOG_UNSAFE_NOWAIT,
    ER_BINLOG_UNSAFE_XA,
    ER_BINLOG_UNSAFE_DEFAULT_EXPRESSION_IN_SUBSTATEMENT,
    ER_BINLOG_UNSAFE_ACL_TABLE_READ_IN_DML_DDL,
    ER_CREATE_SELECT_WITH_GIPK_DISALLOWED_IN_SBR,
];

// The bits that the tables of a statement bring, where the parser has not
const UNSAFE_SYSTEM_TABLE: u32 = 1 << 1;
const UNSAFE_NONTRANS_AFTER_TRANS: u32 = 1 << 6;
const UNSAFE_MIXED_STATEMENT: u32 = 1 << 8;
const UNSAFE_WRITE_AUTOINC_SELECT: u32 = 1 << 11;
const UNSAFE_INSERT_TWO_KEYS: u32 = 1 << 17;
const UNSAFE_AUTOINC_NOT_FIRST: u32 = 1 << 18;

/// What the tables of the statement say
#[derive(Default)]
struct Seen {
    write_all: u64,
    writes: bool,
    writes_trans: bool,
    writes_non_trans: bool,
    non_trans_are_tmp: bool,
    reads_non_trans: bool,
    reads_trans: bool,
    reads_tmp: bool,
    not_replicated: u32,
    replicated: u32,
}

/// `decide_logging_format`, when the tables are locked
pub fn decide_logging_format(r: &mut Resolver, prelocked: &mut Prelocked) -> Result<(), Reported> {
    if !session_log::logs(r.thd) {
        return Ok(());
    }
    let sql_command = r.lex.sql_command;
    let format = r.thd.variables.binlog_format;
    let has_query = matches!(sql_command, Sqlcom::InsertSelect | Sqlcom::ReplaceSelect);
    let mut flags = r.lex.binlog_stmt_flags;
    let mut seen = Seen {
        write_all: HA_BINLOG_ROW_CAPABLE | HA_BINLOG_STMT_CAPABLE,
        non_trans_are_tmp: true,
        ..Seen::default()
    };
    let mut write_tables = Vec::new();
    let own = r.tables.tables.iter().flatten().map(|t| &**t);
    for table in own.chain(prelocking::tables_to_lock(prelocked).map(|(_, table)| &**table)) {
        let writes = table.lock_type >= ThrLockType::WriteAllowWrite;
        if table.no_replicate && table.share.tmp_table == TmpTableType::NoTmpTable {
            flags |= UNSAFE_SYSTEM_TABLE;
            if writes {
                seen.not_replicated += 1;
                continue;
            }
        }
        seen.replicated += 1;
        let engine = table.state.cached_table_flags;
        let trans = engine & HA_NO_TRANSACTIONS == 0;
        let tmp = table.share.tmp_table != TmpTableType::NoTmpTable;
        if !writes {
            seen.reads_trans |= trans;
            seen.reads_non_trans |= !trans;
            seen.reads_tmp |= tmp;
            continue;
        }
        seen.writes = true;
        seen.writes_trans |= trans;
        seen.writes_non_trans |= !trans;
        seen.non_trans_are_tmp &= trans || tmp;
        seen.write_all &= engine;
        let auto_increment = table.share.found_next_number_field.is_some();
        if format != 2 && auto_increment {
            if has_query {
                flags |= UNSAFE_WRITE_AUTOINC_SELECT;
            }
            if table.share.next_number_keypart != 0 {
                flags |= UNSAFE_AUTOINC_NOT_FIRST;
            }
        }
        // HA_NOSAME
        let unique = table.share.keys.iter().filter(|k| k.flags & 1 != 0).count();
        if sql_command == Sqlcom::Insert && r.lex.on_duplicate_update && unique > 1 {
            flags |= UNSAFE_INSERT_TWO_KEYS;
        }
        if !tmp {
            write_tables.push((table.share.clone(), trans || sql_command == Sqlcom::CreateTable));
        }
    }
    let thd = &mut *r.thd;
    let multi = sql_command != Sqlcom::CreateTable && thd.in_multi_stmt_transaction_mode();
    let trans_table = multi && session_log::has_updated_trans_table(thd);
    let direct = thd.variables.binlog_direct_non_transactional_updates;
    if multi && !direct {
        // `binlog_unsafe_map`: a table without transactions is read or written beside one with them.
        let mixed = seen.writes_non_trans && (seen.writes_trans || seen.reads_trans)
            || seen.writes_trans && seen.reads_non_trans && trans_table;
        if mixed {
            flags |= UNSAFE_MIXED_STATEMENT;
        } else if trans_table && seen.writes_non_trans {
            flags |= UNSAFE_NONTRANS_AFTER_TRANS;
        }
    }
    let can_be_statement = seen.write_all & HA_BINLOG_STMT_CAPABLE != 0;
    let can_be_rows = seen.write_all & HA_BINLOG_ROW_CAPABLE != 0;
    let rows = match format {
        _ if !can_be_rows && !can_be_statement => {
            return Err(thd.my_error(ER_BINLOG_ROW_ENGINE_AND_STMT_ENGINE, &[]));
        }
        BINLOG_FORMAT_STMT => {
            if !can_be_statement && seen.writes {
                return Err(thd.my_error(ER_BINLOG_STMT_MODE_AND_ROW_ENGINE, &["".into()]));
            }
            false
        }
        BINLOG_FORMAT_MIXED => can_be_rows && (flags != 0 || !can_be_statement || seen.reads_tmp),
        _ => true,
    };
    if !rows && seen.writes {
        thd.slot::<UnsafeFlags>().0 |= flags;
    }
    let only_hidden = seen.not_replicated > 0 && (seen.replicated == 0 || !seen.writes);
    if seen.not_replicated > 0 && !only_hidden && !rows {
        return Err(thd.my_error(ER_BINLOG_STMT_MODE_AND_NO_REPL_TABLES, &[]));
    }
    if seen.writes_non_trans && (seen.writes_trans || trans_table) && !(seen.non_trans_are_tmp && rows) {
        let codes = (
            ER_GTID_UNSAFE_NON_TRANSACTIONAL_TABLE,
            ER_RPL_GTID_UNSAFE_STMT_ON_NON_TRANS_TABLE,
        );
        handle_gtid_consistency_violation(thd, codes)?;
    }
    let mut dbs: Vec<Vec<u8>> = Vec::new();
    if seen.writes && !rows {
        let names = r.tables.tables.iter().flatten().map(|t| t.share.db.as_bytes().to_vec());
        dbs.extend(names.filter(|db| !db.is_empty()));
        dbs.sort();
        dbs.dedup();
    }
    let thd = &mut *r.thd;
    session_log::set_write_tables(thd, write_tables);
    let log = thd.slot::<SessionLog>();
    log.row_format = rows;
    log.local_stmt_filter = only_hidden;
    log.accessed_dbs = dbs;
    Ok(())
}

/// `is_ddl_gtid_compatible`, before the statement commits what it meets
pub fn is_ddl_gtid_compatible(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    if !session_log::logs(thd) {
        return Ok(());
    }
    let temporary = match statement {
        Statement::CreateTable(create) => {
            let temporary = create.table_type == TableType::Temporary;
            if let CreateTableDefinition::Elements(elements) = &create.definition
                && elements.opt_query_expression.is_some()
                && !temporary
                && !makes_tables_atomically(thd, &elements.opt_create_table_options)
            {
                let codes = (ER_GTID_UNSAFE_CREATE_SELECT, ER_RPL_GTID_UNSAFE_STMT_CREATE_SELECT);
                return handle_gtid_consistency_violation(thd, codes);
            }
            temporary
        }
        Statement::DropTable { drop_temporary, .. } => *drop_temporary,
        _ => false,
    };
    let in_transaction = thd.in_multi_stmt_transaction_mode() || thd.in_sub_stmt != 0;
    if temporary && thd.variables.binlog_format == BINLOG_FORMAT_STMT && in_transaction {
        let codes = (
            ER_CLIENT_GTID_UNSAFE_CREATE_DROP_TEMP_TABLE_IN_TRX_IN_SBR,
            ER_SERVER_GTID_UNSAFE_CREATE_DROP_TEMP_TABLE_IN_TRX_IN_SBR,
        );
        return handle_gtid_consistency_violation(thd, codes);
    }
    Ok(())
}

fn makes_tables_atomically(thd: &Thd, options: &[PtCreateTableOption]) -> bool {
    let named = options.iter().rev().find_map(|option| match option {
        PtCreateTableOption::Engine(name) => Some(String::from_utf8_lossy(name)),
        _ => None,
    });
    let hton = named.and_then(|name| ha_resolve_by_name(thd, &name, false));
    hton.or_else(|| ha_default_handlerton(thd))
        .is_some_and(|hton| hton.flags() & HTON_SUPPORTS_ATOMIC_DDL != 0)
}

/// `handle_gtid_consistency_violation`: what a log with GTIDs cannot tell in one transaction
pub fn handle_gtid_consistency_violation(thd: &mut Thd, (code, log_code): (u32, u32)) -> Result<(), Reported> {
    const MODE_ON: u64 = 1;
    const MODE_WARN: u64 = 2;
    let consistency = GLOBAL.enforce_gtid_consistency.get();
    let automatic = thd.gtid_next.is_automatic() && gtid_mode::get() >= gtid_mode::ON_PERMISSIVE;
    if automatic || matches!(thd.gtid_next, GtidSpecification::Assigned(_)) || consistency == MODE_ON {
        return Err(thd.my_error(code, &[]));
    }
    if consistency == MODE_WARN {
        error_log::log_err!(error_log::WARNING_LEVEL, log_code);
        thd.push_warning(Severity::Warning, code, &[]);
    }
    Ok(())
}

/// `issue_unsafe_warnings`
pub fn issue_unsafe_warnings(thd: &mut Thd) {
    let flags = std::mem::take(&mut thd.slot::<UnsafeFlags>().0);
    if flags == 0 || thd.in_stored_program {
        return;
    }
    for (bit, code) in BINLOG_STMT_UNSAFE_ERRCODE.into_iter().enumerate() {
        if flags >> bit & 1 == 0 {
            continue;
        }
        let why = text_in(code, thd.message_language);
        thd.push_warning(Severity::Note, ER_BINLOG_UNSAFE_STATEMENT, &[why.into()]);
        if GLOBAL.log_error_verbosity.get() > 1 && GLOBAL.log_statements_unsafe_for_binlog.get() {
            let text = format(
                text_in(ER_BINLOG_UNSAFE_STATEMENT, "eng"),
                &[text_in(code, "eng").into()],
            );
            let query = thd
                .query()
                .map_or(String::new(), |q| String::from_utf8_lossy(q).into_owned());
            let text = String::from_utf8_lossy(&text).into_owned();
            error_log::log_err!(
                error_log::WARNING_LEVEL,
                ER_BINLOG_UNSAFE_MESSAGE_AND_STATEMENT,
                &text,
                &query
            );
        }
    }
}

/// The statement is over without its text being written.
pub fn forget_unsafe(thd: &mut Thd) {
    thd.slot::<UnsafeFlags>().0 = 0;
}
