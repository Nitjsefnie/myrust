// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (THD::decide_logging_format, issue_unsafe_warnings, is_dml_gtid_compatible, is_ddl_gtid_compatible).

//! Whether the log gets the text of a statement or the rows it changes, and what it may not do because of the log.

use crate::handler::{ha_default_handlerton, ha_resolve_by_name};
use crate::prelocking::{self, Prelocked};
use crate::sql_foreign_key_constraint::is_referenced_by_foreign_key;
use crate::xa::in_xa;
use binlog::gtid_mode;
use binlog::rpl_filter::db_ok;
pub(crate) use binlog::session_log::BINLOG_FORMAT_ROW;
use binlog::session_log::{self, SessionLog};
use binlog_event::gtid::GtidSpecification;
use errors::*;
use handler::*;
use parser::{CreateTableDefinition, PtCreateTableOption, Statement, TableType};
use query::Resolver;
use session::{GLOBAL, Reported, Severity, Slot, Sqlcom, Thd, my_micro_time};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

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

// The bits that no parser sets
const UNSAFE_SYSTEM_TABLE: u32 = 1 << 1;
const UNSAFE_AUTOINC_COLUMNS: u32 = 1 << 2;
const UNSAFE_NONTRANS_AFTER_TRANS: u32 = 1 << 6;
const UNSAFE_MIXED_STATEMENT: u32 = 1 << 8;
const UNSAFE_INSERT_IGNORE_SELECT: u32 = 1 << 9;
const UNSAFE_INSERT_SELECT_UPDATE: u32 = 1 << 10;
const UNSAFE_WRITE_AUTOINC_SELECT: u32 = 1 << 11;
const UNSAFE_REPLACE_SELECT: u32 = 1 << 12;
pub(crate) const UNSAFE_CREATE_IGNORE_SELECT: u32 = 1 << 13;
pub(crate) const UNSAFE_CREATE_REPLACE_SELECT: u32 = 1 << 14;
pub(crate) const UNSAFE_CREATE_SELECT_AUTOINC: u32 = 1 << 15;
const UNSAFE_UPDATE_IGNORE: u32 = 1 << 16;
const UNSAFE_INSERT_TWO_KEYS: u32 = 1 << 17;
const UNSAFE_AUTOINC_NOT_FIRST: u32 = 1 << 18;
const UNSAFE_FULLTEXT_PLUGIN: u32 = 1 << 19;
const UNSAFE_XA: u32 = 1 << 22;
const UNSAFE_ACL_TABLE_READ: u32 = 1 << 24;

// `enum_stmt_accessed_table`, as bits
const READS_TRANS: u32 = 1;
const READS_NON_TRANS: u32 = 1 << 1;
const READS_TEMP_TRANS: u32 = 1 << 2;
const READS_TEMP_NON_TRANS: u32 = 1 << 3;
const WRITES_TRANS: u32 = 1 << 4;
const WRITES_NON_TRANS: u32 = 1 << 5;
const WRITES_TEMP_TRANS: u32 = 1 << 6;
const WRITES_TEMP_NON_TRANS: u32 = 1 << 7;

/// When two kinds of access make a statement unsafe: with `binlog_direct_non_transactional_updates` and without it, and whether only after the
/// transaction has something in the log. `binlog_unsafe_map_init`
const UNSAFE_PAIRS: [(u32, u32, [bool; 2], bool); 13] = [
    (WRITES_TRANS, WRITES_NON_TRANS, [true, true], false),
    (WRITES_TRANS, READS_NON_TRANS, [true, true], false),
    (WRITES_NON_TRANS, WRITES_TEMP_TRANS, [true, true], false),
    (WRITES_TEMP_TRANS, READS_NON_TRANS, [true, true], false),
    (WRITES_TRANS, WRITES_TEMP_NON_TRANS, [true, false], false),
    (WRITES_TRANS, READS_TEMP_NON_TRANS, [true, false], false),
    (WRITES_TEMP_TRANS, WRITES_TEMP_NON_TRANS, [true, false], false),
    (WRITES_TEMP_TRANS, READS_TEMP_NON_TRANS, [true, false], false),
    (WRITES_NON_TRANS, READS_TRANS, [true, true], true),
    (WRITES_NON_TRANS, READS_TEMP_TRANS, [true, true], true),
    (WRITES_TEMP_NON_TRANS, READS_TRANS, [true, false], true),
    (WRITES_TEMP_NON_TRANS, READS_TEMP_TRANS, [true, false], true),
    (WRITES_TEMP_NON_TRANS, READS_NON_TRANS, [false, true], true),
];

/// `is_mixed_stmt_unsafe`
fn is_mixed_stmt_unsafe(accessed: u32, multi: bool, direct: bool, trx_cache_used: bool, tx_isolation: u64) -> bool {
    const ISO_REPEATABLE_READ: u64 = 2;
    let has = |bits: u32| accessed & bits == bits;
    let pairs = UNSAFE_PAIRS.iter();
    multi
        && pairs
            .filter(|(a, b, ..)| has(a | b))
            .any(|&(_, _, with_direct, after_trx)| with_direct[usize::from(!direct)] && (trx_cache_used || !after_trx))
        || tx_isolation < ISO_REPEATABLE_READ
            && accessed & (WRITES_NON_TRANS | WRITES_TEMP_NON_TRANS) != 0
            && has(READS_TRANS)
}

/// `Engine_combination_tracker`: the first engine that the transaction has written to, with the table, until the warning about a second one
#[derive(Default)]
pub(crate) struct KnownEngine(Option<[String; 3]>, bool);

impl Slot for KnownEngine {}

/// `check_and_emit_warning_for_non_composable_engines`
fn warn_of_non_composable_engines(r: &mut Resolver) {
    static LAST_WARNING: AtomicU64 = AtomicU64::new(0);
    const PERIOD: u64 = 120;
    for &t in &r.lex.query_tables {
        let Some(table) = r.tables.tables[t.0 as usize].as_deref() else {
            return;
        };
        if table.lock_type < ThrLockType::WriteAllowWrite || r.thd.slot::<KnownEngine>().1 {
            return;
        }
        let engine = table.file.table_type().to_owned();
        if ["PERFORMANCE_SCHEMA", "TempTable"].contains(&&*engine) {
            continue;
        }
        let here = [engine, table.share.db.clone(), table.share.table_name.clone()];
        let KnownEngine(known, warned) = r.thd.slot::<KnownEngine>();
        let Some(first) = known else {
            *known = Some(here);
            continue;
        };
        let composable = [["MyISAM", "MRG_MYISAM"], ["InnoDB", "BLACKHOLE"]];
        let together = composable
            .iter()
            .any(|pair| pair.contains(&&*here[0]) && pair.contains(&&*first[0]));
        if here[0] == first[0] || together {
            continue;
        }
        *warned = true;
        let first = first.clone();
        let args = [
            &here[0], &first[0], &here[0], &here[1], &here[2], &first[0], &first[1], &first[2],
        ];
        if r.thd.system_thread == session::ThreadType::NonSystem {
            let args = args.map(|a| a.into());
            r.thd
                .push_warning(Severity::Warning, ER_DEPRECATE_NON_COMPOSABLE_MULTIPLE_ENGINE, &args);
        }
        let now = my_micro_time() / 1_000_000;
        if now.saturating_sub(LAST_WARNING.load(Relaxed)) >= PERIOD {
            LAST_WARNING.store(now, Relaxed);
            let [a, b, c, d, e, f, g, h] = args;
            let code = ER_LOG_DEPRECATE_NON_COMPOSABLE_MULTIPLE_ENGINE;
            error_log::log_err!(error_log::WARNING_LEVEL, code, a, b, c, d, e, f, g, h);
        }
    }
}

/// What the tables of the statement say
#[derive(Default)]
struct Seen {
    write_all: u64,
    writes: bool,
    writes_trans: bool,
    writes_non_trans: bool,
    writes_innodb: bool,
    non_trans_are_tmp: bool,
    /// `stmt_accessed_table_flag`
    accessed: u32,
    /// `sql_command` is CREATE TABLE, whose new table is not read.
    creates: bool,
    not_replicated: u32,
    replicated: u32,
}

impl Seen {
    /// One table that the log knows; gives what makes the statement unsafe.
    fn note(&mut self, table: &Table, on_duplicate_update: bool, using_match: bool) -> u32 {
        self.replicated += 1;
        let mut flags = 0;
        let engine = table.state.cached_table_flags;
        let trans = engine & HA_NO_TRANSACTIONS == 0;
        let tmp = table.share.tmp_table != TmpTableType::NoTmpTable;
        let kind = |bits: [u32; 4]| bits[usize::from(tmp) * 2 + usize::from(!trans)];
        let writes = table.lock_type >= ThrLockType::WriteAllowWrite;
        if writes {
            self.writes = true;
            self.accessed |= kind([WRITES_TRANS, WRITES_NON_TRANS, WRITES_TEMP_TRANS, WRITES_TEMP_NON_TRANS]);
            self.writes_trans |= trans;
            self.writes_non_trans |= !trans;
            self.writes_innodb |= table.file.table_type() == "InnoDB";
            self.non_trans_are_tmp &= trans || tmp;
            self.write_all &= engine;
            // HA_NOSAME
            let unique = table.share.keys.iter().filter(|k| k.flags & 1 != 0).count();
            if on_duplicate_update && unique > 1 {
                flags |= UNSAFE_INSERT_TWO_KEYS;
            }
        }
        // `fulltext_unsafe_set`
        if (writes || using_match) && table.share.keys.iter().any(|k| k.parser_name.is_some()) {
            flags |= UNSAFE_FULLTEXT_PLUGIN;
        }
        if !(self.creates && writes) {
            self.accessed |= kind([READS_TRANS, READS_NON_TRANS, READS_TEMP_TRANS, READS_TEMP_NON_TRANS]);
        }
        flags
    }
}

/// What makes the statement unsafe by its kind and by the keys of its tables, but for the format ROW
fn unsafe_by_statement<'a>(
    lex: &query::Lex,
    own: impl Iterator<Item = &'a Table> + Clone,
    others: impl Iterator<Item = &'a Table>,
) -> u32 {
    let mut flags = match lex.sql_command {
        Sqlcom::InsertSelect if lex.ignore => UNSAFE_INSERT_IGNORE_SELECT,
        Sqlcom::InsertSelect if lex.on_duplicate_update => UNSAFE_INSERT_SELECT_UPDATE,
        Sqlcom::ReplaceSelect => UNSAFE_REPLACE_SELECT,
        Sqlcom::Update if lex.ignore => UNSAFE_UPDATE_IGNORE,
        _ => 0,
    };
    let writes = |t: &&Table| t.lock_type >= ThrLockType::WriteAllowWrite;
    let counts = |t: &Table| t.share.found_next_number_field.is_some();
    let all = own.clone();
    if all.clone().any(|t| t.lock_type <= ThrLockType::ReadNoInsert) && all.filter(writes).any(counts) {
        flags |= UNSAFE_WRITE_AUTOINC_SELECT;
    }
    if own
        .filter(writes)
        .any(|t| counts(t) && t.share.next_number_keypart != 0)
    {
        flags |= UNSAFE_AUTOINC_NOT_FIRST;
    }
    if others.filter(writes).any(counts) {
        flags |= UNSAFE_AUTOINC_COLUMNS;
    }
    let reads_accounts = lex.query_tables.iter().map(|&t| &lex[t]).any(|t| {
        t.lock_type == ThrLockType::ReadDefault
            && *t.db == *b"mysql"
            && crate::auth::is_acl_table(&String::from_utf8_lossy(&t.table_name))
    });
    if reads_accounts {
        flags |= UNSAFE_ACL_TABLE_READ;
    }
    flags
}

/// `decide_logging_format`, when the tables are locked
pub fn decide_logging_format(r: &mut Resolver, prelocked: &mut Prelocked) -> Result<(), Reported> {
    warn_of_non_composable_engines(r);
    // The statement around a program has decided for the tables of both.
    if r.thd.in_sub_stmt != 0 {
        return Ok(());
    }
    let format = r.thd.variables.binlog_format;
    if !session_log::logs(r.thd) || format == BINLOG_FORMAT_STMT && !db_ok(r.thd.db().map(|db| &db[..])) {
        return Ok(());
    }
    let sql_command = r.lex.sql_command;
    let creates = sql_command == Sqlcom::CreateTable;
    let on_duplicate_update = sql_command == Sqlcom::Insert && r.lex.on_duplicate_update;
    let using_match = r.lex.using_match;
    let mut flags = r.lex.binlog_stmt_flags;
    let mut seen = Seen {
        write_all: HA_BINLOG_ROW_CAPABLE | HA_BINLOG_STMT_CAPABLE,
        non_trans_are_tmp: true,
        creates,
        ..Seen::default()
    };
    let own = r.tables.tables.iter().flatten().map(|t| &**t);
    let others: Vec<&Table> = prelocking::tables_to_lock(prelocked)
        .map(|(_, table)| &**table)
        .collect();
    if format != BINLOG_FORMAT_ROW {
        flags |= unsafe_by_statement(r.lex, own.clone(), others.iter().copied());
    }
    let mut write_tables = Vec::new();
    let mut blackholes: Vec<&str> = Vec::new();
    for table in own.chain(others) {
        let writes = table.lock_type >= ThrLockType::WriteAllowWrite;
        if table.no_replicate && table.share.tmp_table == TmpTableType::NoTmpTable {
            flags |= UNSAFE_SYSTEM_TABLE;
            if writes {
                seen.not_replicated += 1;
                continue;
            }
        }
        flags |= seen.note(table, on_duplicate_update, using_match);
        if writes && table.share.tmp_table == TmpTableType::NoTmpTable {
            let trans = table.state.cached_table_flags & HA_NO_TRANSACTIONS == 0;
            write_tables.push((table.share.clone(), trans || creates));
        }
        if writes && table.file.table_type() == "BLACKHOLE" {
            blackholes.push(&table.share.table_name);
        }
    }
    let blackholes = blackholes.join(",") + ".";
    let in_xa = in_xa(r.thd);
    let thd = &mut *r.thd;
    let multi = !creates && thd.in_multi_stmt_transaction_mode();
    let trans_table = session_log::has_updated_trans_table(thd);
    let direct = thd.variables.binlog_direct_non_transactional_updates;
    if is_mixed_stmt_unsafe(seen.accessed, multi, direct, trans_table, thd.tx_isolation) {
        flags |= UNSAFE_MIXED_STATEMENT;
    } else if multi && trans_table && !direct && seen.accessed & WRITES_NON_TRANS != 0 {
        flags |= UNSAFE_NONTRANS_AFTER_TRANS;
    }
    if seen.writes && in_xa {
        flags |= UNSAFE_XA;
    }
    let can_be_statement = seen.write_all & HA_BINLOG_STMT_CAPABLE != 0;
    let can_be_rows = seen.write_all & HA_BINLOG_ROW_CAPABLE != 0;
    let reads_tmp = seen.accessed & (READS_TEMP_TRANS | READS_TEMP_NON_TRANS) != 0;
    let rows = match format {
        _ if !can_be_rows && !can_be_statement => {
            return Err(thd.my_error(ER_BINLOG_ROW_ENGINE_AND_STMT_ENGINE, &[]));
        }
        BINLOG_FORMAT_ROW if !can_be_rows => {
            return Err(thd.my_error(ER_BINLOG_ROW_MODE_AND_STMT_ENGINE, &[]));
        }
        BINLOG_FORMAT_STMT => {
            if !can_be_statement && seen.writes {
                // It says so itself when it is locked: `ha_innobase::external_lock`.
                let why = match seen.writes_innodb {
                    true => {
                        " InnoDB is limited to row-logging when transaction isolation level is READ COMMITTED or READ UNCOMMITTED."
                    }
                    false => "",
                };
                return Err(thd.my_error(ER_BINLOG_STMT_MODE_AND_ROW_ENGINE, &[why.into()]));
            }
            false
        }
        BINLOG_FORMAT_MIXED => {
            let is_load = sql_command == Sqlcom::Load;
            can_be_rows && (flags != 0 || is_load || !can_be_statement || reads_tmp)
        }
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
    if format == BINLOG_FORMAT_ROW && blackholes.len() > 1 {
        let what = match sql_command {
            Sqlcom::Update | Sqlcom::UpdateMulti => Some("UPDATE"),
            Sqlcom::Delete | Sqlcom::DeleteMulti => Some("DELETE"),
            _ => None,
        };
        if let Some(what) = what {
            thd.push_warning(
                Severity::Warning,
                WARN_ON_BLOCKHOLE_IN_RBR,
                &[what.into(), (&blackholes).into()],
            );
        }
    }
    let mut dbs: Vec<Vec<u8>> = Vec::new();
    let tables = || r.tables.tables.iter().flatten();
    if seen.writes && tables().any(|t| is_referenced_by_foreign_key(&t.share)) {
        // What the keys do to other databases is not known.
        dbs.push(Vec::new());
    } else if seen.writes && !rows {
        let names = tables().map(|t| t.share.db.as_bytes().to_vec());
        dbs.extend(names.filter(|db| !db.is_empty()));
        dbs.sort_by(|a, b| b.cmp(a));
        dbs.dedup();
    }
    let thd = &mut *r.thd;
    session_log::set_write_tables(thd, write_tables, seen.writes.then_some(seen.writes_trans));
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
