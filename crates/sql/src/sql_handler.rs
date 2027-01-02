// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_handler.cc, sql/parse_tree_handler.cc.

//! HANDLER: a table that the session keeps open, and reads from where the statement before has stopped.

use crate::auth::precheck::check_statement;
use crate::lock::table_lock;
use crate::lock_tables::tables_of_ddl;
use crate::mdl::{MdlContext, MdlDuration, MdlKey};
use crate::sql_admin;
use crate::sql_base::{close_table, is_current};
use crate::sql_parse::Command;
use crate::table::{TableName, same_ident, table_name};
use crate::thread_tables::{close_thread_tables, lock_tables, open_one};
use crate::transaction::statement_ends;
use crate::xa::check_xa_idle;
use auth::GrantInfo;
use error_log::{ERROR_LEVEL, log_err};
use errors::*;
use handler::*;
use item::{Item, ItemId, Items, OpenTables, Place, QueryBlockId, Saving, TableId};
use parser::{
    Args, CreateTableDefinition, Expr, HaReadMode, HaRkeyFunction, HandlerStatement, LexString, PtLimitClause,
    Statement, TableIdent,
};
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS};
use query::{Lex, MarkColumns, NewTable, ParseContext, ParsingContext, QueryResult, QueryResultSend, Resolver};
use session::{Reported, Slot, Sqlcom, Thd};

/// A table that HANDLER has opened (`Table_ref` in `handler_tables_hash`).
struct HandlerTable {
    alias: Vec<u8>,
    name: TableName,
    key: MdlKey,
    grant: GrantInfo,
    /// `None`: it was closed since, and the next READ opens it again.
    table: Option<Box<Table>>,
}

impl HandlerTable {
    fn is_temporary(&self) -> bool {
        let table = self.table.as_ref();
        table.is_some_and(|t| t.share.tmp_table != TmpTableType::NoTmpTable)
    }
}

/// `THD::handler_tables_hash`
#[derive(Default)]
struct HandlerTables(Vec<HandlerTable>);

impl Slot for HandlerTables {}

fn find(thd: &mut Thd, alias: &[u8]) -> Option<usize> {
    let alias = String::from_utf8_lossy(alias);
    let same = |t: &HandlerTable| same_ident(&String::from_utf8_lossy(&t.alias), &alias);
    thd.slot::<HandlerTables>().0.iter().position(same)
}

/// The name under which HANDLER has the temporary table open.
pub fn alias_of(thd: &mut Thd, name: &TableName) -> Option<Vec<u8>> {
    let open = &thd.slot::<HandlerTables>().0;
    let is_it = |t: &&HandlerTable| t.is_temporary() && t.name.is(&name.db, &name.table_name);
    open.iter().find(is_it).map(|t| t.alias.clone())
}

/// `mysql_ha_close_table`
fn close(thd: &mut Thd, place: usize) {
    let own = &mut thd.slot::<HandlerTables>().0[place];
    let (is_temporary, key) = (own.is_temporary(), own.key.clone());
    let Some(mut table) = own.table.take() else { return };
    let _ = table.ha_index_or_rnd_end();
    close_table(thd, table);
    if !is_temporary {
        MdlContext::release_explicit_lock(thd, &key);
    }
}

fn close_where(thd: &mut Thd, forgets: bool, which: impl Fn(&HandlerTable) -> bool) {
    for place in (0..thd.slot::<HandlerTables>().0.len()).rev() {
        if which(&thd.slot::<HandlerTables>().0[place]) {
            close(thd, place);
            if forgets {
                thd.slot::<HandlerTables>().0.remove(place);
            }
        }
    }
}

/// `mysql_ha_rm_tables`
pub fn mysql_ha_rm_tables(thd: &mut Thd, tables: &[TableName]) {
    close_where(thd, true, |own| {
        tables.iter().any(|t| own.name.is(&t.db, &t.table_name))
    });
}

/// `mysql_ha_cleanup`
pub fn mysql_ha_cleanup(thd: &mut Thd) {
    close_where(thd, true, |_| true);
}

/// `mysql_ha_flush`: closes the tables that somebody waits for, or that were flushed since.
pub fn mysql_ha_flush(thd: &mut Thd) {
    for place in 0..thd.slot::<HandlerTables>().0.len() {
        let own = &thd.slot::<HandlerTables>().0[place];
        let Some(table) = own.table.as_ref().filter(|_| !own.is_temporary()) else {
            continue;
        };
        if !is_current(&table.share) || MdlContext::has_pending_conflicting_lock(&own.key, MdlType::Shared) {
            close(thd, place);
        }
    }
}

/// `CF_HA_CLOSE`: DDL and the statements that check or repair a table close it first.
pub fn before_statement(thd: &mut Thd, statement: &Statement) {
    if thd.slot::<HandlerTables>().0.is_empty() {
        return;
    }
    let mut tables = tables_of_ddl(statement);
    match statement {
        Statement::CreateTable(s) => {
            tables.push(s.table_name.clone());
            if let CreateTableDefinition::Like(source) = &s.definition {
                tables.push(source.clone());
            }
        }
        Statement::DropTable { tables: of, .. } => tables.extend(of.iter().cloned()),
        Statement::RenameTable(pairs) => tables.extend(pairs.iter().map(|(_, to)| to.clone())),
        other => tables.extend(sql_admin::tables_of(other)),
    }
    let names: Vec<_> = tables.iter().filter_map(|t| name_of(thd, t)).collect();
    mysql_ha_rm_tables(thd, &names);
}

/// The name, if it is one: the statement itself tells what is wrong with it.
fn name_of(thd: &Thd, ident: &TableIdent) -> Option<TableName> {
    let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
    let db = match &ident.db {
        Some(db) => text(db),
        None => text(thd.db()?),
    };
    let table_name = text(&ident.table);
    Some(TableName { db, table_name })
}

/// `HANDLER`
pub fn execute(command: Command, statement: HandlerStatement) -> Result<(), Reported> {
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        sql_command: sql_command(&statement),
        param_values: command.params,
        ..Default::default()
    };
    let mut r = Resolver {
        thd: command.thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    match statement {
        HandlerStatement::Open { table, opt_table_alias } => {
            let alias = opt_table_alias.as_ref().map(|a| a.as_bytes().into());
            let result = open(&mut r, block, *table, alias);
            close_thread_tables(r.thd, r.tables);
            result
        }
        HandlerStatement::Close { name } => close_handler(r.thd, &name),
        HandlerStatement::TableScan {
            name,
            mode,
            opt_where_clause,
            opt_limit_clause,
        } => Read {
            name,
            index: None,
            mode: mode.into(),
            values: None,
            where_: opt_where_clause,
            limit: opt_limit_clause,
        }
        .execute(&mut r, block, command.protocol),
        HandlerStatement::IndexScan {
            name,
            index,
            mode,
            opt_where_clause,
            opt_limit_clause,
        } => Read {
            name,
            index: Some(index),
            mode: mode.into(),
            values: None,
            where_: opt_where_clause,
            limit: opt_limit_clause,
        }
        .execute(&mut r, block, command.protocol),
        HandlerStatement::IndexRangeScan {
            name,
            index,
            mode,
            keypart_values,
            opt_where_clause,
            opt_limit_clause,
        } => Read {
            name,
            index: Some(index),
            mode: ReadMode::Key(mode),
            values: Some(keypart_values),
            where_: opt_where_clause,
            limit: opt_limit_clause,
        }
        .execute(&mut r, block, command.protocol),
    }
}

pub fn sql_command(statement: &HandlerStatement) -> Sqlcom {
    match statement {
        HandlerStatement::Open { .. } => Sqlcom::HaOpen,
        HandlerStatement::Close { .. } => Sqlcom::HaClose,
        _ => Sqlcom::HaRead,
    }
}

fn check_not_locked(thd: &mut Thd) -> Result<(), Reported> {
    match thd.under_lock_tables {
        true => Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[])),
        false => Ok(()),
    }
}

/// `Sql_cmd_handler_open::execute`
fn open(r: &mut Resolver, block: QueryBlockId, table: TableIdent, alias: Option<Box<[u8]>>) -> Result<(), Reported> {
    let new = NewTable {
        name: Some(table.clone()),
        alias,
        lock_type: ThrLockType::Read,
        mdl_type: MdlType::Shared,
        ..Default::default()
    };
    let t = r.add_table_to_list(block, new)?;
    check_not_locked(r.thd)?;
    let alias = r.lex[t].alias.to_vec();
    if find(r.thd, &alias).is_some() {
        return Err(r.thd.my_error(ER_NONUNIQ_TABLE, &[(&alias[..]).into()]));
    }
    let name = table_name(r.thd, &table)?;
    check_statement(r)?;
    let own = open_table(r, t, name, alias)?;
    r.thd.slot::<HandlerTables>().0.push(own);
    r.thd.my_ok(0, 0, b"");
    Ok(())
}

/// `mysql_ha_open_table`
fn open_table(r: &mut Resolver, t: TableId, name: TableName, alias: Vec<u8>) -> Result<HandlerTable, Reported> {
    // Who waits for a table of another handler may be who this one would wait for.
    mysql_ha_flush(r.thd);
    let savepoint = MdlContext::mdl_savepoint(r.thd);
    let opened = open_one(r, t).and_then(|()| {
        let Some(table) = r.tables.tables[t.0 as usize].take() else {
            let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
            let args = [(&db[..]).into(), (&name[..]).into(), "BASE TABLE".into()];
            return Err(r.thd.my_error(ER_WRONG_OBJECT, &args));
        };
        if r.lex[t].db[..] == *b"information_schema" {
            close_table(r.thd, table);
            let args = ["HANDLER OPEN".into(), "information_schema".into()];
            return Err(r.thd.my_error(ER_WRONG_USAGE, &args));
        }
        if table.file.table_flags(r.thd) & HA_CAN_SQL_HANDLER == 0 {
            close_table(r.thd, table);
            return Err(r.thd.my_error(ER_ILLEGAL_HA, &[(&alias[..]).into()]));
        }
        Ok(table)
    });
    let request = table_lock(&name.db, &name.table_name, MdlType::Shared, MdlDuration::Explicit);
    let own = opened.and_then(|table| {
        let own = HandlerTable {
            alias,
            name,
            key: request.key.clone(),
            grant: r.lex[t].grant,
            table: Some(table),
        };
        if !own.is_temporary() {
            // The statement holds the name already.
            MdlContext::acquire_lock(r.thd, &request)?;
        }
        Ok(own)
    });
    MdlContext::rollback_to_savepoint(r.thd, savepoint);
    own
}

/// `Sql_cmd_handler_close::execute`
fn close_handler(thd: &mut Thd, alias: &[u8]) -> Result<(), Reported> {
    check_not_locked(thd)?;
    let Some(place) = find(thd, alias) else {
        return Err(unknown_handler(thd, alias));
    };
    close(thd, place);
    thd.slot::<HandlerTables>().0.remove(place);
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn unknown_handler(thd: &mut Thd, alias: &[u8]) -> Reported {
    thd.my_error(ER_UNKNOWN_TABLE, &[alias.into(), "HANDLER".into()])
}

/// `enum_ha_read_modes`
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    First,
    Next,
    Prev,
    Last,
    Key(HaRkeyFunction),
    NextSame,
}

impl From<HaReadMode> for ReadMode {
    fn from(mode: HaReadMode) -> ReadMode {
        match mode {
            HaReadMode::First => ReadMode::First,
            HaReadMode::Next => ReadMode::Next,
            HaReadMode::Prev => ReadMode::Prev,
            HaReadMode::Last => ReadMode::Last,
        }
    }
}

/// `Sql_cmd_handler_read`
struct Read {
    name: LexString,
    index: Option<LexString>,
    mode: ReadMode,
    values: Option<Args>,
    where_: Option<Expr>,
    limit: Option<Box<PtLimitClause>>,
}

/// What the loop over the rows needs of the statement, resolved.
struct Scan<'a> {
    table: TableId,
    block: QueryBlockId,
    index: Option<(u32, &'a [u8])>,
    mode: ReadMode,
    values: Vec<ItemId>,
    cond: Option<ItemId>,
}

impl Read {
    /// `Sql_cmd_handler_read::execute`
    fn execute(mut self, r: &mut Resolver, block: QueryBlockId, protocol: &mut Protocol) -> Result<(), Reported> {
        let mut pc = ParseContext::new(block);
        let values = r.itemize_all(&mut pc, self.values.take().into_iter().flatten())?;
        // `any_db`: the handler knows the database.
        let ident = TableIdent {
            db: Some("*any*".into()),
            table: self.name.clone(),
        };
        let new = NewTable {
            name: Some(ident),
            lock_type: ThrLockType::Read,
            mdl_type: MdlType::SharedRead,
            ..Default::default()
        };
        let t = r.add_table_to_list(block, new)?;
        let cond = r.itemize_clause(&mut pc, self.where_.take(), ParsingContext::Where)?;
        match self.limit.take() {
            Some(limit) => r.contextualize_limit(&mut pc, *limit)?,
            None => r.lex[block].select_limit = Some(r.items.add(Item::int(1, false, 1))),
        }
        if !r.lex.sroutines.is_empty() {
            let what = "stored functions in HANDLER ... READ";
            return Err(r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
        }
        check_not_locked(r.thd)?;
        check_xa_idle(r.thd)?;
        r.resolve_limits(block)?;
        let unit = r.lex.unit.expect("the statement has a query");
        r.set_limit(unit, block)?;
        let context = r.lex[block].context.expect("every block has one");
        r.lex.resolve_in_table_list_only(context, Some(t));

        let (place, savepoint) = self.find_open(r, t)?;
        let own = &mut r.thd.slot::<HandlerTables>().0[place];
        r.lex[t].grant = own.grant;
        let table = own.table.take();
        r.tables.tables.resize_with(r.lex.table_refs.len(), || None);
        r.tables.tables[t.0 as usize] = table;
        let scan = Scan {
            table: t,
            block,
            index: None,
            mode: self.mode,
            values,
            cond,
        };
        let done = lock_tables(r).and_then(|()| {
            let mut send = QueryResultSend::new(protocol);
            self.read(r, scan, &mut send)
        });
        let result = statement_ends(r.thd, done);
        let mut table = r.tables.tables[t.0 as usize].take().expect("it was put there");
        if let Some(lock) = table.file.store_lock(r.thd, ThrLockType::Ignore) {
            lock.unlock();
        }
        if table.state.lock_type != ExternalLock::Unlock {
            let _ = table.ha_external_lock(r.thd, ExternalLock::Unlock);
        }
        r.thd.slot::<HandlerTables>().0[place].table = Some(table);
        MdlContext::rollback_to_savepoint(r.thd, savepoint);
        result
    }

    /// The place of the handler, whose table is open then and may be read. For who waits for the table it is closed, before the
    /// wait or as the victim of a deadlock, and opened again.
    fn find_open(&self, r: &mut Resolver, t: TableId) -> Result<(usize, (usize, usize)), Reported> {
        loop {
            let Some(place) = find(r.thd, &self.name) else {
                return Err(unknown_handler(r.thd, &self.name));
            };
            let own = &r.thd.slot::<HandlerTables>().0[place];
            let (name, alias, grant) = (own.name.clone(), own.alias.clone(), own.grant);
            if own.table.is_none() {
                let old = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
                r.lex[t].db = name.db.as_bytes().into();
                r.lex[t].table_name = name.table_name.as_bytes().into();
                r.lex[t].mdl_type = MdlType::Shared;
                let opened = open_table(r, t, name.clone(), alias);
                (r.lex[t].db, r.lex[t].table_name) = old;
                let opened = HandlerTable { grant, ..opened? };
                r.thd.slot::<HandlerTables>().0[place] = opened;
            }
            let savepoint = MdlContext::mdl_savepoint(r.thd);
            let own = &r.thd.slot::<HandlerTables>().0[place];
            if own.is_temporary() {
                return Ok((place, savepoint));
            }
            if MdlContext::has_pending_conflicting_lock(&own.key, MdlType::Shared) {
                close(r.thd, place);
                continue;
            }
            let request = table_lock(
                &name.db,
                &name.table_name,
                MdlType::SharedRead,
                MdlDuration::Transaction,
            );
            if MdlContext::acquire_lock_or_back_off(r.thd, &request)? {
                return Ok((place, savepoint));
            }
            close(r.thd, place);
        }
    }

    fn read<'a>(&'a self, r: &mut Resolver, mut scan: Scan<'a>, send: &mut QueryResultSend) -> Result<(), Reported> {
        let (t, block) = (scan.table, scan.block);
        r.setup_tables(block, true)?;
        r.lex.mark_used_columns = MarkColumns::Read;
        r.lex.want_privilege = 0;
        if let Some(cond) = &mut scan.cond {
            r.fix_fields(cond)?;
            r.check_cols(*cond, 1)?;
        }
        if let Some(index) = &self.index {
            let text = String::from_utf8_lossy(index);
            let keys = &r.tables[t].share.keys;
            let Some(keyno) = keys.iter().position(|k| same_ident(&k.name, &text)) else {
                let args = [index.as_bytes().into(), self.name.as_bytes().into()];
                return Err(r.thd.my_error(ER_KEY_DOES_NOT_EXITS, &args));
            };
            let state = &r.tables[t].state;
            if state.inited != Inited::Index || state.active_index != keyno as u32 {
                scan.mode = match scan.mode {
                    ReadMode::Next => ReadMode::First,
                    ReadMode::Prev => ReadMode::Last,
                    mode => mode,
                };
            }
            scan.index = Some((keyno as u32, index.as_bytes()));
        }
        let (db, alias) = (r.lex[t].db.clone(), r.lex[t].alias.clone());
        // The privileges are those of the table, whose name the statement does not say.
        let share = r.tables[t].share.clone();
        r.lex[t].db = share.db.as_bytes().into();
        let handler_name = std::mem::replace(&mut r.lex[t].table_name, share.table_name.as_bytes().into());
        let allowed = r.check_grant_all_columns(t, session::auth_acls::SELECT_ACL);
        (r.lex[t].db, r.lex[t].table_name) = (db.clone(), handler_name);
        allowed?;
        r.lex[block].fields = vec![ItemId(0)];
        r.insert_fields(block, Some(&db), Some(&alias), 0)?;
        let fields = r.lex[block].fields.clone();
        send.send_result_set_metadata(r.thd, r.items, &fields, SEND_NUM_ROWS | SEND_EOF)?;
        let (file, mut cx, _) = r.tables[t].parts(r.thd);
        file.init_table_handle_for_handler(&mut cx);
        scan.send_rows(r, &fields, send)?;
        send.send_eof(r.thd)
    }
}

impl Scan<'_> {
    fn send_rows(mut self, r: &mut Resolver, fields: &[ItemId], send: &mut QueryResultSend) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("the statement has a query");
        let (limit, offset) = (r.lex[unit].select_limit_cnt, r.lex[unit].offset_limit_cnt);
        let mut key = Vec::new();
        let mut num_rows = 0;
        while num_rows < limit {
            match self.next_row(r, &mut key)? {
                Ok(()) => {}
                Err(HaError::RECORD_DELETED) => continue,
                Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => break,
                Err(error) => {
                    let table = &mut r.tables[self.table];
                    log_err!(ERROR_LEVEL, ER_SQL_HA_READ_FAILED, error.0, &table.share.table_name[..]);
                    return Err(table.print_error(r.thd, error));
                }
            }
            r.thd.examined_row_count += 1;
            let mut eval = r.items_context();
            let mut cx = eval.eval();
            if let Some(cond) = self.cond {
                let is_true = cx.val_int(cond)?.unwrap_or(0) != 0;
                cx.thd.check_error()?;
                if !is_true {
                    cx.thd.check_killed()?;
                    continue;
                }
            }
            if num_rows >= offset {
                send.send_data(&mut cx, fields)?;
            }
            num_rows += 1;
        }
        Ok(())
    }

    /// Reads a row as `mode` says, which then says how the next one is read.
    fn next_row(&mut self, r: &mut Resolver, key: &mut Vec<u8>) -> Result<HaResult<()>, Reported> {
        if let ReadMode::Key(mode) = self.mode {
            return self.read_key(r, mode, key);
        }
        let thd = &mut *r.thd;
        let table = &mut r.tables[self.table];
        let start = |thd: &mut Thd, table: &mut Table| {
            table.ha_index_or_rnd_end()?;
            match self.index {
                Some((keyno, _)) => table.ha_index_init(thd, keyno, true),
                None => table.ha_rnd_init(thd, true),
            }
        };
        let (is_index, inited) = (self.index.is_some(), table.state.inited);
        let (read, mode) = match self.mode {
            ReadMode::Next if is_index && inited == Inited::Index => (table.ha_index_next(thd), ReadMode::Next),
            ReadMode::Next if !is_index && inited == Inited::Rnd => (table.ha_rnd_next(thd), ReadMode::Next),
            ReadMode::Prev if inited == Inited::Index => (table.ha_index_prev(thd), ReadMode::Prev),
            ReadMode::NextSame => (table.ha_index_next_same(thd, key), ReadMode::NextSame),
            ReadMode::Prev | ReadMode::Last => {
                let read = start(thd, table).and_then(|()| table.ha_index_last(thd));
                (read, ReadMode::Prev)
            }
            _ => {
                let read = start(thd, table).and_then(|()| match is_index {
                    true => table.ha_index_first(thd),
                    false => table.ha_rnd_next(thd),
                });
                (read, ReadMode::Next)
            }
        };
        self.mode = mode;
        Ok(read)
    }

    /// `RKEY`: goes to the row by the values of the first columns of the index.
    fn read_key(
        &mut self,
        r: &mut Resolver,
        mode: HaRkeyFunction,
        key: &mut Vec<u8>,
    ) -> Result<HaResult<()>, Reported> {
        let (keyno, key_name) = self.index.expect("the grammar asks for one");
        let share = r.tables[self.table].share.clone();
        let index = &share.keys[keyno as usize];
        if self.values.len() > index.user_parts().len() {
            return Err(r
                .thd
                .my_error(ER_TOO_MANY_KEY_PARTS, &[index.user_defined_key_parts.into()]));
        }
        let wrong = |thd: &mut Thd| thd.my_error(ER_WRONG_ARGUMENTS, &["HANDLER ... READ".into()]);
        let mut key_len = 0;
        for (value, part) in self.values.iter_mut().zip(index.user_parts()) {
            r.fix_fields(value)?;
            r.check_cols(*value, 1)?;
            if r.items[*value].base.used_tables & !item::RAND_TABLE_BIT != 0 {
                return Err(wrong(r.thd));
            }
            let how = Saving {
                no_conversions: true,
                next_number: None,
            };
            let place = Place::Table(self.table, 0);
            let mut eval = r.items_context();
            let status = eval.eval().save_in_field(*value, part.field(&share.fields), place, how);
            match status {
                TypeConversionStatus::ErrBadValue => return Err(wrong(r.thd)),
                TypeConversionStatus::ErrNullConstraintViolation => {
                    return Err(r.thd.my_error(ER_BAD_NULL_ERROR, &[key_name.into()]));
                }
                _ => {}
            }
            key_len += u32::from(part.store_length);
        }
        let (thd, table) = (&mut *r.thd, &mut r.tables[self.table]);
        let (flag, next) = match mode {
            HaRkeyFunction::ReadKeyExact => (RkeyFunction::ReadKeyExact, ReadMode::NextSame),
            HaRkeyFunction::ReadKeyOrNext => (RkeyFunction::ReadKeyOrNext, ReadMode::Next),
            HaRkeyFunction::ReadKeyOrPrev => (RkeyFunction::ReadKeyOrPrev, ReadMode::Prev),
            HaRkeyFunction::ReadAfterKey => (RkeyFunction::ReadAfterKey, ReadMode::Next),
            HaRkeyFunction::ReadBeforeKey => (RkeyFunction::ReadBeforeKey, ReadMode::Prev),
        };
        self.mode = next;
        key.resize(key_len as usize, 0);
        key_copy(key, &table.record[0], &share.fields, index, key_len);
        let keypart_map = (1 << self.values.len()) - 1;
        let read = table
            .ha_index_or_rnd_end()
            .and_then(|()| table.ha_index_init(thd, keyno, true))
            .and_then(|()| table.ha_index_read(thd, KeyRange { key, keypart_map, flag }));
        Ok(read)
    }
}
