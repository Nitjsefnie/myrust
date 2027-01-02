// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_base.cc (DML_prelocking_strategy, process_table_fks, open_and_process_routine), sql/sp_head.cc (merge_table_list,
// add_used_tables_to_table_list), sql/sp.cc (sp_add_used_routine), sql/trigger.cc (add_tables_and_routines).

//! Prelocking: the tables that the functions, triggers and foreign keys of a statement use, and those of the functions and triggers below them, are opened
//! and locked with the tables of the statement, before it runs. A statement of a function or trigger takes its tables from there.

use crate::lock_tables;
use crate::sp::sp_find_routine;
use crate::sp_head::SpHead;
use crate::sql_foreign_key_constraint::{FkTableRef, skip_foreign_key_checks, tables_of_foreign_keys};
use crate::sql_parse::command_of;
use crate::sql_timer;
use crate::sql_trigger::{TRG_DELETE, TRG_UPDATE, has_triggers_of, triggers_of_events};
use crate::table::{TableName, same_ident};
use crate::thread_tables::{close_table_of_statement, is_wanted, open_one, statement_events};
use ::handler::{MdlType, Table, ThrLockType, TmpTableType};
use errors::{ER_NO_SUCH_TABLE, ER_WRONG_MRG_TABLE};
use item::{Items, OpenTables, TableId};
use parser::{CreateTableDefinition, EnumSpType, SpInstrKind, Statement, TableType};
use query::{Lex, ParseContext, Resolver, RoutineType, Sroutine, TableRef, same_table_name};
use session::{DiagnosticsArea, InternalErrorHandler, Reported, Severity, Slot, SqlCondition, Sqlcom, Thd};
use std::rc::Rc;
use std::sync::Arc;

/// `SP_TABLE`: a table that the statements of a program use.
#[derive(Clone, Debug)]
struct SpTable {
    db: Arc<[u8]>,
    table_name: Arc<[u8]>,
    alias: Arc<[u8]>,
    /// The strongest lock that a statement wants.
    lock_type: ThrLockType,
    /// How often one statement names it at most.
    lock_count: u32,
    query_lock_count: u32,
    trg_event_map: u8,
    /// The program makes it: there is nothing to lock.
    temp: bool,
}

/// `sp_head::m_sptabs`, `m_sroutines`
#[derive(Debug, Default)]
pub struct UsedByProgram {
    tables: Vec<SpTable>,
    routines: Vec<Sroutine>,
    /// `MODIFIES_DATA`: one of its statements does.
    modifies_data: bool,
}

impl UsedByProgram {
    /// `merge_table_list`: the tables of one more statement.
    fn merge(&mut self, lex: &Lex, tables: &[TableId], makes_temporary: Option<TableId>) {
        self.tables.iter_mut().for_each(|t| t.query_lock_count = 0);
        for &id in tables {
            let t = &lex[id];
            if !is_wanted(lex, id) {
                continue;
            }
            let same = |known: &&mut SpTable| {
                known.db == t.db && known.table_name == t.table_name && (known.temp || known.alias == t.alias)
            };
            let trg_event_map = match t.lock_type >= ThrLockType::WriteAllowWrite {
                true => statement_events(lex),
                false => 0,
            };
            match self.tables.iter_mut().find(same) {
                Some(known) => {
                    known.lock_type = known.lock_type.max(t.lock_type);
                    known.query_lock_count += 1;
                    known.lock_count = known.lock_count.max(known.query_lock_count);
                    known.trg_event_map |= trg_event_map;
                }
                None => self.tables.push(SpTable {
                    db: t.db.clone(),
                    table_name: t.table_name.clone(),
                    alias: t.alias.clone(),
                    lock_type: t.lock_type,
                    lock_count: 1,
                    query_lock_count: 1,
                    trg_event_map,
                    temp: makes_temporary == Some(id),
                }),
            }
        }
        for routine in &lex.sroutines {
            add_routine(&mut self.routines, routine);
        }
    }
}

/// `sp_add_used_routine`
fn add_routine(routines: &mut Vec<Sroutine>, routine: &Sroutine) {
    let same = |known: &Sroutine| {
        known.routine_type == routine.routine_type
            && known.db == routine.db
            && query::same_name(&known.name, &routine.name)
    };
    if !routines.iter().any(same) {
        routines.push(routine.clone());
    }
}

/// What the program uses, found by taking each of its statements apart once. What is wrong with one is told when it runs.
fn used_by_program(thd: &mut Thd, sp: &SpHead) -> Rc<UsedByProgram> {
    if let Some(used) = sp.used.get() {
        return used.clone();
    }
    let caller_db = thd.db().cloned();
    thd.set_db(Some(sp.db.as_bytes().into()));
    let caller_ctx = sp.creation_ctx.set(thd);
    let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, sp.sql_mode);
    thd.push_diagnostics_area(DiagnosticsArea::default());
    let mut used = UsedByProgram::default();
    for instr in &sp.program.instructions {
        merge_instr(thd, sp, &instr.kind, &mut used);
    }
    thd.pop_diagnostics_area();
    thd.variables.sql_mode = caller_mode;
    caller_ctx.set(thd);
    thd.set_db(caller_db);
    sp.used.get_or_init(|| Rc::new(used)).clone()
}

fn merge_instr(thd: &mut Thd, sp: &SpHead, kind: &SpInstrKind, used: &mut UsedByProgram) {
    type Make<'a> = Box<dyn FnOnce(&mut Resolver) -> Result<(), Reported> + 'a>;
    let (mut sql_command, mut temporary) = (Sqlcom::Select, None);
    let changes = matches!(kind, SpInstrKind::Stmt { statement, .. } if matches!(
        &**statement,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::LoadTable(_) | Statement::CreateTable(_)
    ));
    let expressions = |exprs: Vec<parser::Expr>| -> Make {
        Box::new(move |r| {
            let block = r.new_top_level_query()?;
            r.itemize_all(&mut ParseContext::new(block), exprs).map(|_| ())
        })
    };
    let make: Make = match kind {
        SpInstrKind::Set { value: Some(e), .. }
        | SpInstrKind::SetTriggerField { value: e, .. }
        | SpInstrKind::JumpIfNot { expr: e, .. }
        | SpInstrKind::SetCaseExpr { expr: e, .. }
        | SpInstrKind::JumpCaseWhen { expr: e, .. }
        | SpInstrKind::Freturn(e) => expressions(vec![e.expr.clone()]),
        SpInstrKind::Cpush { select, .. } => Box::new(|r| {
            r.new_top_level_query()?;
            r.contextualize_select((**select).clone())
        }),
        SpInstrKind::Stmt { statement, .. } => match &**statement {
            Statement::DropTable { .. } => {
                used.modifies_data = true;
                return;
            }
            Statement::Call {
                proc_name,
                opt_expr_list,
            } => {
                let db = proc_name.db.as_deref().unwrap_or(sp.db.as_bytes());
                let name = Sroutine {
                    routine_type: RoutineType::Procedure,
                    db: db.into(),
                    name: proc_name.name.as_bytes().into(),
                };
                add_routine(&mut used.routines, &name);
                expressions(opt_expr_list.to_vec())
            }
            Statement::Set(set) => expressions(crate::sp_check::values_of_set(set)),
            Statement::CreateTable(create) if create.table_type == TableType::Temporary => {
                temporary = Some(create.table_name.clone());
                let query = match &create.definition {
                    CreateTableDefinition::Elements(elements) => elements.opt_query_expression.clone(),
                    CreateTableDefinition::Like(_) => None,
                };
                Box::new(|r| {
                    let Some(query) = query else { return Ok(()) };
                    let block = r.new_top_level_query()?;
                    r.contextualize_query(&mut ParseContext::new(block), query)
                })
            }
            other => match command_of(other.clone()) {
                Ok((sqlcom, make_cmd)) => {
                    sql_command = sqlcom;
                    Box::new(|r| {
                        r.new_top_level_query()?;
                        make_cmd(r).map(|_| ())
                    })
                }
                Err(_) => return,
            },
        },
        _ => return,
    };
    let mut lex = Lex {
        text: sp.text.clone(),
        sql_command,
        ..Lex::default()
    };
    if let Some(table) = temporary {
        let db = table.db.as_deref().unwrap_or(sp.db.as_bytes());
        let id = lex.add_table_ref(TableRef {
            db: db.into(),
            table_name: table.table.as_bytes().into(),
            alias: table.table.as_bytes().into(),
            ..TableRef::default()
        });
        used.merge(&lex, &[id], Some(id));
    }
    let _ = make(&mut Resolver {
        thd,
        items: &mut Items::default(),
        tables: &mut OpenTables::default(),
        lex: &mut lex,
    });
    used.modifies_data |= changes;
    used.merge(&lex, &lex.query_tables, None);
}

/// A table that was opened for the functions and triggers of the statement.
struct PrelockedTable {
    name: TableName,
    alias: Arc<[u8]>,
    lock_type: ThrLockType,
    fk_name: Option<Box<str>>,
    /// `None` while a statement or a foreign key has it: the address is that of the table.
    table: Option<Box<Table>>,
    address: usize,
}

/// `locked_tables_mode == LTM_PRELOCKED`, and the tables of `THD::open_tables` behind those of the statement itself.
#[derive(Default)]
pub struct Prelocked {
    tables: Vec<PrelockedTable>,
}

impl Slot for Prelocked {}

/// `No_such_table_error_handler`: the error comes if a statement wants the table.
#[derive(Default)]
struct NoSuchTableErrorHandler {
    handled: bool,
    unhandled: bool,
}

impl InternalErrorHandler for NoSuchTableErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if matches!(condition.mysql_errno, ER_NO_SUCH_TABLE | ER_WRONG_MRG_TABLE) {
            self.handled = true;
            return true;
        }
        self.unhandled |= condition.severity == Severity::Error;
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// The set that is being built: the tables lie in a statement of their own, where a view can put its tables behind it.
struct PrelockingSet<'a, 'b> {
    r: &'a mut Resolver<'b>,
    routines: Vec<Sroutine>,
    /// The triggers whose tables were added, by table and event.
    triggers: Vec<(u64, u8)>,
    foreign_keys: Vec<FkTableRef>,
    /// `some_routine_modifies_data`
    modifies_data: bool,
}

impl PrelockingSet<'_, '_> {
    fn add_used(&mut self, used: &UsedByProgram) {
        for routine in &used.routines {
            add_routine(&mut self.routines, routine);
        }
        let block = self.r.lex.current();
        for t in used.tables.iter().filter(|t| !t.temp) {
            for _ in 0..t.lock_count {
                let is_lock_tables = self.r.lex.sql_command == Sqlcom::LockTables;
                let mdl_type = match (t.lock_type >= ThrLockType::WriteAllowWrite, is_lock_tables) {
                    (true, true) => MdlType::SharedNoReadWrite,
                    (true, false) => MdlType::SharedWrite,
                    (false, true) => MdlType::SharedReadOnly,
                    (false, false) => MdlType::SharedRead,
                };
                let id = self.r.lex.add_table_ref(TableRef {
                    db: t.db.clone(),
                    table_name: t.table_name.clone(),
                    alias: t.alias.clone(),
                    query_block: Some(block),
                    lock_type: t.lock_type,
                    mdl_type,
                    trg_event_map: t.trg_event_map,
                    ..TableRef::default()
                });
                self.r.lex.query_tables.push(id);
            }
        }
    }

    /// `handle_table`. With `checks_fks` the tables that its foreign keys lead to as well.
    fn handle_table(&mut self, table: &Table, trg_event_map: u8, checks_fks: bool) -> Result<(), Reported> {
        self.add_triggers(table, trg_event_map)?;
        if checks_fks && table.share.tmp_table == TmpTableType::NoTmpTable {
            self.add_foreign_keys(table, trg_event_map)?;
        }
        Ok(())
    }

    /// `process_table_fks`, `add_fk_tables_to_table_list`
    fn add_foreign_keys(&mut self, table: &Table, trg_event_map: u8) -> Result<(), Reported> {
        let is_lock_tables = self.r.lex.sql_command == Sqlcom::LockTables;
        let block = self.r.lex.current();
        for t in tables_of_foreign_keys(&table.share, trg_event_map) {
            if t.is_self {
                // ON DELETE SET NULL runs its triggers for UPDATE.
                if trg_event_map & TRG_DELETE != 0 && t.trg_event_map & TRG_UPDATE != 0 {
                    self.add_triggers(table, TRG_UPDATE)?;
                }
                continue;
            }
            if self.foreign_keys.contains(&t) {
                continue;
            }
            let (lock_type, mdl_type) = match (t.trg_event_map != 0, is_lock_tables) {
                (true, true) => (ThrLockType::Write, MdlType::SharedNoReadWrite),
                (true, false) => (ThrLockType::Write, MdlType::SharedWrite),
                (false, true) => (ThrLockType::ReadWithSharedLocks, MdlType::SharedReadOnly),
                (false, false) => (ThrLockType::ReadWithSharedLocks, MdlType::SharedRead),
            };
            let id = self.r.lex.add_table_ref(TableRef {
                db: t.name.db.as_bytes().into(),
                table_name: t.name.table_name.as_bytes().into(),
                alias: t.name.table_name.as_bytes().into(),
                query_block: Some(block),
                lock_type,
                mdl_type,
                trg_event_map: t.trg_event_map,
                open_for_fk_name: Some(t.fk_name.as_str().into()),
                ..TableRef::default()
            });
            self.r.lex.query_tables.push(id);
            self.foreign_keys.push(t);
        }
        Ok(())
    }

    /// The triggers that run when the table is changed.
    fn add_triggers(&mut self, table: &Table, trg_event_map: u8) -> Result<(), Reported> {
        let key = (table.share.table_map_id, trg_event_map);
        if trg_event_map == 0 || self.triggers.contains(&key) {
            return Ok(());
        }
        self.triggers.push(key);
        for sp in triggers_of_events(self.r.thd, &table.share, trg_event_map)? {
            let used = used_by_program(self.r.thd, &sp);
            self.add_used(&used);
        }
        Ok(())
    }

    /// `open_tables` from the first table on that is not the statement's own.
    fn extend(&mut self) -> Result<(), Reported> {
        let (mut next_table, mut next_routine) = (0, 0);
        loop {
            if let Some(&t) = self.r.lex.query_tables.get(next_table) {
                next_table += 1;
                self.open(t)?;
                for routine in std::mem::take(&mut self.r.lex.sroutines) {
                    add_routine(&mut self.routines, &routine);
                }
            } else if let Some(routine) = self.routines.get(next_routine).cloned() {
                next_routine += 1;
                let type_ = match routine.routine_type {
                    RoutineType::Function => EnumSpType::Function,
                    RoutineType::Procedure => EnumSpType::Procedure,
                };
                let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
                let sp = sp_find_routine(self.r.thd, type_, &text(&routine.db), &text(&routine.name))?;
                if let Some(sp) = sp {
                    let used = used_by_program(self.r.thd, &sp);
                    self.modifies_data |= used.modifies_data;
                    self.add_used(&used);
                }
            } else {
                return Ok(());
            }
        }
    }

    fn open(&mut self, t: TableId) -> Result<(), Reported> {
        let count = self.r.lex.table_refs.len();
        self.r.tables.tables.resize_with(count, || None);
        self.r
            .thd
            .push_internal_handler(Box::new(NoSuchTableErrorHandler::default()));
        let opened = open_one(self.r, t);
        let handler = self.r.thd.pop_internal_handler().as_any();
        let handler = handler
            .downcast::<NoSuchTableErrorHandler>()
            .expect("it was just pushed");
        if opened.is_err() && (!handler.handled || handler.unhandled) {
            return opened;
        }
        let lex = &self.r.lex;
        let events = match lex[t].trg_event_map {
            0 if lex[t].lock_type >= ThrLockType::WriteAllowWrite => lex[lex.top_table(t)].trg_event_map,
            events => events,
        };
        if let Some(table) = self.r.tables.tables.get_mut(t.0 as usize).and_then(Option::take) {
            let added = self.handle_table(&table, events, true);
            self.r.tables.tables[t.0 as usize] = Some(table);
            added?;
        }
        Ok(())
    }
}

/// Opens what the functions and triggers of the statement use, whose own tables are open. Nothing happens below another statement: what it
/// needs was opened with that one.
pub fn prelock(r: &mut Resolver) -> Result<(), Reported> {
    if r.thd.in_sub_stmt != 0 || r.thd.prelocked {
        return Ok(());
    }
    let events = statement_events(r.lex);
    // What a function or trigger sets is not known yet.
    let checks_fks = !skip_foreign_key_checks(r.thd) || r.lex.sql_command == Sqlcom::LockTables;
    let changes = |t: &&TableId| {
        let is_changed = r.lex[**t].lock_type >= ThrLockType::WriteAllowWrite && is_wanted(r.lex, **t);
        let table = r.tables.tables[t.0 as usize].as_ref();
        is_changed
            && table.is_some_and(|t| {
                has_triggers_of(&t.share, events)
                    || checks_fks && tables_of_foreign_keys(&t.share, events).next().is_some()
            })
    };
    let changed: Vec<TableId> = r.lex.query_tables.iter().filter(changes).copied().collect();
    if r.lex.sroutines.is_empty() && changed.is_empty() {
        return Ok(());
    }
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        sql_command: r.lex.sql_command,
        ..Lex::default()
    };
    let mut own = Resolver {
        thd: &mut *r.thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    own.new_top_level_query()?;
    let mut set = PrelockingSet {
        r: &mut own,
        routines: r.lex.sroutines.clone(),
        triggers: Vec::new(),
        foreign_keys: Vec::new(),
        modifies_data: false,
    };
    let mut done = Ok(());
    for t in changed {
        done = done.and_then(|()| set.handle_table(&r.tables[t], events, checks_fks));
    }
    let done = done.and_then(|()| set.extend());
    if set.modifies_data {
        sql_timer::is_not_read_only(own.thd);
    }
    own.thd.prelocked = true;
    let prelocked = own.thd.slot::<Prelocked>();
    for (i, table) in own.tables.tables.drain(..).enumerate() {
        let Some(table) = table else { continue };
        let t = &own.lex.table_refs[i];
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        prelocked.tables.push(PrelockedTable {
            name: TableName {
                db: text(&t.db),
                table_name: text(&t.table_name),
            },
            alias: t.alias.clone(),
            lock_type: t.lock_type,
            fk_name: t.open_for_fk_name.clone(),
            address: address_of(&table),
            table: Some(table),
        });
    }
    done
}

pub fn address_of(table: &Table) -> usize {
    std::ptr::from_ref(table) as usize
}

/// The tables that `lock_tables` has to lock with those of the statement, which asks for it.
pub fn tables_to_lock(prelocked: &mut Prelocked) -> impl Iterator<Item = (ThrLockType, &mut Box<Table>)> {
    let tables = prelocked.tables.iter_mut();
    tables.filter_map(|t| Some((t.lock_type, t.table.as_mut()?)))
}

/// `open_table` in prelocked mode: the table of this name that nobody uses, with the lock that comes nearest to what is wanted.
pub fn take(thd: &mut Thd, name: &TableName, alias: &[u8], lock_type: ThrLockType) -> Option<Box<Table>> {
    if thd.in_sub_stmt == 0 || !thd.prelocked {
        return None;
    }
    let fits = |t: &&mut PrelockedTable| {
        t.table.is_some()
            && t.name.db == name.db
            && t.name.table_name == name.table_name
            && same_table_name(&t.alias, alias)
    };
    let tables = thd.slot::<Prelocked>().tables.iter_mut().filter(fits);
    // A stronger lock will do, the weakest of them first.
    let nearest = tables.min_by_key(|t| {
        let distance = t.lock_type as i32 - lock_type as i32;
        (distance < 0, distance.abs())
    })?;
    let mut table = nearest.table.take()?;
    if nearest.fk_name.is_some() {
        // The foreign key left its columns.
        let _ = table.ha_reset();
        table.reset();
    }
    Some(table)
}

/// `find_fk_table_from_open_tables`: the table, and its place for `give_back_fk`.
pub fn take_fk(thd: &mut Thd, name: &TableName, fk_name: &str, is_write: bool) -> Option<(usize, Box<Table>)> {
    let fits = |t: &PrelockedTable| {
        t.table.is_some()
            && (t.lock_type == ThrLockType::Write || !is_write)
            && t.fk_name.as_ref().is_some_and(|k| same_ident(k, fk_name))
            && name.is(&t.name.db, &t.name.table_name)
    };
    let tables = &mut thd.slot::<Prelocked>().tables;
    let place = tables.iter().position(fits)?;
    Some((place, tables[place].table.take()?))
}

pub fn give_back_fk(thd: &mut Thd, place: usize, table: Box<Table>) {
    thd.slot::<Prelocked>().tables[place].table = Some(table);
}

pub fn is_taken(thd: &mut Thd, table: &Table) -> bool {
    if thd.in_sub_stmt == 0 || !thd.prelocked {
        return false;
    }
    let address = address_of(table);
    let mut tables = thd.slot::<Prelocked>().tables.iter();
    tables.any(|t| t.table.is_none() && t.address == address)
}

/// The statement is done with the table. Gives it back if it is none of these.
pub fn give_back(thd: &mut Thd, mut table: Box<Table>) -> Option<Box<Table>> {
    if thd.in_sub_stmt == 0 || !thd.prelocked {
        return Some(table);
    }
    table.close_clones(thd);
    let address = address_of(&table);
    let mut tables = thd.slot::<Prelocked>().tables.iter_mut();
    let Some(own) = tables.find(|t| t.table.is_none() && t.address == address) else {
        return Some(table);
    };
    let _ = table.ha_reset();
    table.reset();
    own.table = Some(table);
    None
}

/// LOCK TABLES keeps them with the tables that it names: name, alias, whether it is locked for writing, and the table.
pub fn take_all(thd: &mut Thd) -> impl Iterator<Item = (TableName, Arc<[u8]>, bool, Box<Table>)> {
    thd.prelocked = false;
    let prelocked = std::mem::take(thd.slot::<Prelocked>());
    prelocked.tables.into_iter().filter_map(|t| {
        let is_write = t.lock_type >= ThrLockType::WriteAllowWrite;
        Some((t.name, t.alias, is_write, t.table?))
    })
}

/// The statement of the client ends, and with it prelocked mode.
pub fn close(thd: &mut Thd) {
    if thd.in_sub_stmt != 0 || !thd.prelocked {
        return;
    }
    thd.prelocked = false;
    let prelocked = std::mem::take(thd.slot::<Prelocked>());
    for table in prelocked.tables.into_iter().filter_map(|t| t.table) {
        if let Some(table) = lock_tables::give_back(thd, table) {
            close_table_of_statement(thd, table);
        }
    }
}
