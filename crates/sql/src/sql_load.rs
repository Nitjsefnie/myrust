// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_load.cc.

//! LOAD DATA of a file on the server, or of one that the client sends.
//! shortcut: XML and the bulk loader are refused, port READ_INFO::read_xml for the first.

use crate::decide_logging_format::BINLOG_FORMAT_STMT;
use crate::select_into::{path_of_file, separator};
use crate::sql_data_change::{CheckOption, CopyInfo, Duplicates};
use crate::sql_insert::{InsertTarget, column_numbers, end_scans, fill_record, validate_gc_assignment};
use crate::sql_select::SqlCmdDml;
use crate::sql_show::append_identifier;
use crate::statement_log::{cache_of_text, warn_of_unsafe};
use binlog::session_log;
use binlog_event::statement_events::LoadQuery;
use errors::*;
use handler::*;
use item::item_func_var::{ItemFuncSetUserVar, resolve_out_param};
use item::{CachedValue, EvalContext, Item, ItemId, ItemKind, TableId};
use parser::{FileType, LexString, LoadDataLock, LoadSourceType, OnDuplicate, PtExprKind, PtLoadTable, PtString};
use protocol::mysql_com::CLIENT_LOCAL_FILES;
use protocol::{Net, NetError, Protocol};
use query::{ColumnPos, Executor, NewTable, ParseContext, Resolver, field_for_view_update};
use session::auth_acls::{DELETE_ACL, INSERT_ACL};
use session::sql_mode::MODE_NO_BACKSLASH_ESCAPES;
use session::{CheckFields, GLOBAL, Reported, Severity, Thd};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use strings::{CharsetInfo, SqlString};

/// Where a field of the file goes.
#[derive(Clone)]
enum Place {
    Column(ItemId),
    /// The assignment to a variable, and the parameter that is its value.
    Variable {
        set: ItemId,
        value: ItemId,
        name: LexString,
    },
}

/// `Sql_cmd_load_table`
struct SqlCmdLoadTable {
    /// The table, or the view
    named: TableId,
    /// The table, or the one below the view
    table: TableId,
    check_option: Option<CheckOption>,
    tree: PtLoadTable,
    places: Vec<Place>,
    set_columns: Vec<ItemId>,
    set_exprs: Vec<ItemId>,
}

/// `PT_load_table::make_cmd`
pub fn make_cmd(r: &mut Resolver, mut tree: PtLoadTable) -> Result<Box<dyn SqlCmdDml>, Reported> {
    let unsupported = [
        (tree.filetype == FileType::Xml, "LOAD XML"),
        (tree.source_type != LoadSourceType::File, "LOAD DATA from a URL"),
        (tree.is_bulk_operation, "LOAD DATA ... ALGORITHM = BULK"),
    ];
    if let Some((_, what)) = unsupported.iter().find(|u| u.0) {
        return Err(r.not_supported(what));
    }
    // "We can't give an error in the middle when using LOCAL files"
    if tree.is_local_file && tree.on_duplicate == OnDuplicate::Error {
        tree.on_duplicate = OnDuplicate::IgnoreDup;
    }
    r.lex.ignore = tree.on_duplicate == OnDuplicate::IgnoreDup;
    r.lex.replaces = tree.on_duplicate == OnDuplicate::ReplaceDup;
    r.lex.insert_privilege = INSERT_ACL | if r.lex.replaces { DELETE_ACL } else { 0 };
    r.lex.is_local_load = tree.is_local_file;
    let block = r.lex.current();
    let mut pc = ParseContext::new(block);
    let lock_type = match tree.lock_type {
        LoadDataLock::WriteDefault => ThrLockType::WriteDefault,
        LoadDataLock::WriteConcurrentInsert => ThrLockType::WriteConcurrentInsert,
        LoadDataLock::WriteLowPriority => ThrLockType::WriteLowPriority,
    };
    let new = NewTable {
        name: Some(tree.table.clone()),
        lock_type,
        mdl_type: MdlType::SharedWrite,
        updating: true,
        ..Default::default()
    };
    let table = r.add_table_to_list(block, new)?;
    r.lex[table].partition_names = crate::thread_tables::partition_names(tree.opt_partitions.clone());
    let mut places = Vec::new();
    for expr in std::mem::take(&mut tree.fields_or_vars) {
        if let PtExprKind::UserVarAsOutParam { name } = &expr.kind {
            let value = r.items.add(Item::param(0));
            let base = &mut r.items[value].base;
            base.set_data_type_string_32(u32::from(u16::MAX));
            base.fixed = true;
            let set = Item::func(Box::new(ItemFuncSetUserVar::new(name)), [value]);
            let set = r.items.add(set);
            r.lex.set_var_list.push(name.as_bytes().into());
            let name = name.clone();
            places.push(Place::Variable { set, value, name });
        } else {
            places.push(Place::Column(r.itemize(&mut pc, expr)?));
        }
    }
    let set_columns = r.itemize_all(&mut pc, std::mem::take(&mut tree.set_list.set_vars))?;
    let set_exprs = r.itemize_all(&mut pc, std::mem::take(&mut tree.set_list.set_exprs))?;
    if tree.is_local_file && (r.thd.client_capabilities & CLIENT_LOCAL_FILES == 0 || !GLOBAL.local_infile.get()) {
        return Err(r.thd.my_error(ER_CLIENT_LOCAL_FILES_DISABLED, &[]));
    }
    Ok(Box::new(SqlCmdLoadTable {
        named: table,
        table,
        check_option: None,
        tree,
        places,
        set_columns,
        set_exprs,
    }))
}

impl SqlCmdDml for SqlCmdLoadTable {
    /// `Sql_cmd_load_table::execute_inner`, up to the file.
    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let (field, line) = (&self.tree.field_separators, &self.tree.line_separators);
        let given = [
            &field.escaped,
            &field.enclosed,
            &field.field_term,
            &line.line_term,
            &line.line_start,
        ];
        let is_long = |s: &Option<parser::PtString>| s.as_ref().is_some_and(|s| s.str.len() > 1);
        if is_long(&field.escaped) || is_long(&field.enclosed) {
            return Err(r.thd.my_error(ER_WRONG_FIELD_TERMINATORS, &[]));
        }
        if given.iter().any(|s| s.as_ref().is_some_and(|s| !s.str.is_ascii())) {
            r.thd
                .push_warning(Severity::Warning, WARN_NON_ASCII_SEPARATOR_NOT_IMPLEMENTED, &[]);
        }
        let (block, named) = (r.lex.current(), self.named);
        r.setup_tables_of(block, &[named], false)?;
        let is_view = r.lex[named].is_view;
        if is_view {
            self.find_table_of_view(r)?;
        }
        let table = self.table;
        r.lex[table].inserted = true;
        let share = r.tables[table].share.clone();
        if self.places.is_empty() && is_view {
            for column in r.lex[named].field_translation.clone().unwrap_or_default() {
                let item = r.items.slot(column.slot);
                if field_for_view_update(r.items, item).is_none() {
                    return Err(r.thd.my_error(ER_NONUPDATEABLE_COLUMN, &[(&column.name[..]).into()]));
                }
                self.places.push(Place::Column(r.items.real_item(item)));
            }
            r.tables[table].write_set.set_all();
        } else if self.places.is_empty() {
            for field in share.fields.iter().filter(|f| !f.is_hidden()) {
                let column = r.create_column_item(ColumnPos::Table(table, field.field_index));
                self.places.push(Place::Column(column));
            }
            r.tables[table].write_set.set_all();
        }
        for place in &mut self.places {
            match place {
                Place::Column(column) => r.setup_columns(std::slice::from_mut(column), true)?,
                Place::Variable { set, name, .. } => {
                    let cs = file_charset(&self.tree, r.thd);
                    resolve_out_param(r.thd, name, cs)?;
                    r.fix_fields(set)?;
                }
            }
        }
        r.setup_columns(&mut self.set_columns, true)?;
        r.setup_values(&self.set_columns, &mut self.set_exprs)?;
        validate_gc_assignment(r, table, &self.set_columns, &self.set_exprs)?;
        r.apply_local_transforms(block)?;
        let unit = r.lex.unit.expect("the statement has a query");
        r.lex[unit].prepared = true;
        Ok(())
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let block = r.lex.current();
        for inner in r.lex[block].inner_query_expressions.clone() {
            r.optimize_expression(inner)?;
        }
        let source = match self.tree.is_local_file {
            true => Source::Client(&mut protocol.net),
            false => Source::File(self.open_file(r.thd)?),
        };
        let query = self.load_query(r);
        let mut file = self.read_info(r, source);
        let own = self.places.iter().filter_map(|p| match p {
            Place::Column(column) => Some(*column),
            Place::Variable { .. } => None,
        });
        let own: Vec<ItemId> = own.collect();
        let set_columns = column_numbers(r.items, &self.set_columns);
        let mut changed = column_numbers(r.items, &own);
        changed.extend(&set_columns);
        let duplicates = match self.tree.on_duplicate {
            OnDuplicate::ReplaceDup => Duplicates::Replace,
            _ => Duplicates::Error,
        };
        r.thd.num_truncated_fields = 0;
        let table = &mut r.tables[self.table];
        let info = CopyInfo::insert(changed, true, duplicates);
        let mut target = InsertTarget::new(self.table, table, info);
        target.check_option.clone_from(&self.check_option);
        target.start_create(r.thd, table, r.lex.ignore)?;
        r.thd.check_for_truncated_fields = CheckFields::Warn;
        let executor = Executor::new(r.lex);
        let cx = &mut EvalContext {
            thd: r.thd,
            items: r.items,
            tables: r.tables,
            services: &executor,
        };
        let loaded = file
            .request(cx.thd, &self.tree.filename)
            .and_then(|()| self.read_rows(cx, &mut file, &mut target, &set_columns));
        file.skip_data_till_eof();
        end_scans(cx.tables);
        let ended = target.end(cx, loaded);
        cx.thd.check_for_truncated_fields = CheckFields::Ignore;
        let stats = target.info.stats;
        log_load(cx.thd, file.kept.as_deref().unwrap_or_default(), query, ended.is_ok())?;
        ended?;
        warn_of_unsafe(cx.thd);
        let warnings = cx.thd.da().current_statement_cond_count;
        let args = [
            stats.records.into(),
            stats.deleted.into(),
            (stats.records - stats.copied).into(),
            warnings.into(),
        ];
        let text = format(text_in(ER_LOAD_INFO, cx.thd.message_language), &args);
        cx.thd.my_ok(stats.copied + stats.deleted, 0, &text);
        Ok(())
    }
}

fn file_charset(tree: &PtLoadTable, thd: &Thd) -> &'static CharsetInfo {
    let default = thd.variables.collation_database.get();
    tree.opt_charset.or(default).unwrap_or(strings::my_charset_bin)
}

/// The file and the statement come into a log that has no rows. After an error they do if something is left of the statement.
fn log_load(thd: &mut Thd, data: &[u8], (query, name): (Vec<u8>, [usize; 2]), done: bool) -> Result<(), Reported> {
    let Some(trx) = cache_of_text(thd).filter(|_| !data.is_empty()) else {
        return Ok(());
    };
    let file_id = session_log::write_loaded_file(thd, data, trx)?;
    if !done && !thd.cannot_safely_rollback_stmt {
        return session_log::write_delete_file(thd, file_id, trx);
    }
    let dup_handling = if query[name[0]..name[1]].ends_with(b" REPLACE INTO") {
        2
    } else {
        u8::from(query[name[0]..name[1]].ends_with(b" IGNORE INTO"))
    };
    let load = LoadQuery {
        file_id,
        fn_pos_start: name[0] as u32,
        fn_pos_end: name[1] as u32,
        dup_handling,
    };
    let error_code = thd.da().error().map_or(0, |e| e.mysql_errno as u16);
    session_log::write_query_of(thd, &query, trx, false, error_code, Some(load))
}

/// `pretty_print_str`
fn quoted(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'\'');
    for &c in text {
        match c {
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            8 => out.extend(b"\\b"),
            b'\t' => out.extend(b"\\t"),
            0 => out.extend(b"\\0"),
            b'\\' | b'\'' => out.extend([b'\\', c]),
            _ => out.push(c),
        }
    }
    out.push(b'\'');
}

impl SqlCmdLoadTable {
    /// `updatable_base_table`: a view of one table that can be written through
    fn find_table_of_view(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let view = self.named;
        // MySQL knows the variables of the statement only later, and they would speak against merging.
        let variables = std::mem::take(&mut r.lex.set_var_list);
        let resolved = r.resolve_view_for_insert(r.lex.current(), view);
        r.lex.set_var_list = variables;
        resolved?;
        if !r.lex[view].updatable || r.is_multiple_tables(view) {
            let alias = r.lex[view].alias.clone();
            return Err(r
                .thd
                .my_error(ER_NON_UPDATABLE_TABLE, &[(&alias[..]).into(), "LOAD".into()]));
        }
        while let Some(&below) = r.lex[self.table].merge_underlying_list.first() {
            self.table = below;
        }
        r.prepare_check_option(view, false)?;
        self.check_option = CheckOption::of(r, view);
        Ok(())
    }

    /// `Load_query_generator::generate`: the statement with all it has left to the defaults, and where in it the name of the file stands
    fn load_query(&self, r: &Resolver) -> (Vec<u8>, [usize; 2]) {
        let (thd, tree) = (&*r.thd, &self.tree);
        let mut out = b"LOAD DATA ".to_vec();
        if tree.lock_type == LoadDataLock::WriteConcurrentInsert {
            out.extend(b"CONCURRENT ");
        }
        let start = out.len() - 1;
        out.extend(if tree.is_local_file {
            &b"LOCAL INFILE "[..]
        } else {
            b"INFILE "
        });
        quoted(&tree.filename, &mut out);
        out.extend(match tree.on_duplicate {
            OnDuplicate::ReplaceDup => &b" REPLACE INTO"[..],
            OnDuplicate::IgnoreDup => b" IGNORE INTO",
            _ => b" INTO",
        });
        let end = out.len();
        out.extend(b" TABLE ");
        let named = &r.lex[self.named];
        if thd.db().is_none_or(|db| db[..] != named.db[..]) {
            append_identifier(thd, &mut out, &named.db);
            out.push(b'.');
        }
        append_identifier(thd, &mut out, &named.table_name);
        if let Some(cs) = tree.opt_charset {
            out.extend([b" CHARACTER SET ", cs.csname.as_bytes()].concat());
        }
        let (field, line) = (&tree.field_separators, &tree.line_separators);
        let text = |given: &Option<PtString>, default: &'static [u8]| {
            given.as_ref().map_or(default.to_vec(), |s| s.str.to_vec())
        };
        out.extend(b" FIELDS TERMINATED BY ");
        quoted(&text(&field.field_term, b"\t"), &mut out);
        out.extend(if field.opt_enclosed {
            &b" OPTIONALLY  ENCLOSED BY "[..]
        } else {
            b" ENCLOSED BY "
        });
        quoted(&text(&field.enclosed, b""), &mut out);
        out.extend(b" ESCAPED BY ");
        quoted(&text(&field.escaped, b"\\"), &mut out);
        out.extend(b" LINES TERMINATED BY ");
        quoted(&text(&line.line_term, b"\n"), &mut out);
        let line_start = text(&line.line_start, b"");
        if !line_start.is_empty() {
            out.extend(b" STARTING BY ");
            quoted(&line_start, &mut out);
        }
        if tree.ignore_lines > 0 {
            out.extend(format!(" IGNORE {} LINES ", tree.ignore_lines).bytes());
        }
        for (i, place) in self.places.iter().enumerate() {
            out.extend(if i == 0 { &b" ("[..] } else { b", " });
            match place {
                Place::Column(column) => append_identifier(thd, &mut out, r.items[*column].base.item_name.as_bytes()),
                Place::Variable { name, .. } => {
                    out.push(b'@');
                    append_identifier(thd, &mut out, name);
                }
            }
        }
        out.extend(if self.places.is_empty() { &b""[..] } else { b")" });
        for (i, (column, text)) in self.set_columns.iter().zip(&tree.set_list.set_expr_strs).enumerate() {
            out.extend(if i == 0 { &b" SET "[..] } else { b", " });
            append_identifier(thd, &mut out, r.items[*column].base.item_name.as_bytes());
            out.extend_from_slice(text);
        }
        (out, [start, end])
    }

    /// A file of the server: a regular one or a pipe
    fn open_file(&self, thd: &mut Thd) -> Result<File, Reported> {
        let path = path_of_file(thd, &String::from_utf8_lossy(&self.tree.filename))?;
        let path = path.canonicalize().unwrap_or(path);
        let name = path.to_string_lossy().into_owned();
        let failed = |thd: &mut Thd, code, e: std::io::Error| {
            let number = e.raw_os_error().unwrap_or(0);
            let text = HaError(number).text();
            thd.my_error(code, &[(&name).into(), number.into(), (&text).into()])
        };
        let kind = path.metadata().map_err(|e| failed(thd, EE_STAT, e))?.file_type();
        if !kind.is_file() && !kind.is_fifo() {
            return Err(thd.my_error(ER_TEXTFILE_NOT_READABLE, &[(&name).into()]));
        }
        File::open(&path).map_err(|e| failed(thd, EE_FILENOTFOUND, e))
    }

    fn read_info<'a>(&self, r: &Resolver, source: Source<'a>) -> ReadInfo<'a> {
        let (field, line) = (&self.tree.field_separators, &self.tree.line_separators);
        let without_escapes = r.thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES != 0 && field.escaped.is_none();
        let field_term = separator(&field.field_term, b"\t");
        let mut line_term = separator(&line.line_term, b"\n");
        if field_term == line_term {
            line_term.clear();
        }
        let line_start = separator(&line.line_start, b"");
        let longest = field_term.len().max(line_term.len()).max(line_start.len());
        ReadInfo {
            source,
            data: Vec::new(),
            at: 0,
            ahead: longest + 8,
            ended: false,
            failed: None,
            kept: (r.thd.variables.binlog_format == BINLOG_FORMAT_STMT).then(Vec::new),
            cs: file_charset(&self.tree, r.thd),
            enclosed_char: separator(&field.enclosed, b"").first().copied(),
            escape_char: separator(&field.escaped, b"\\")
                .first()
                .copied()
                .filter(|_| !without_escapes),
            start_of_line: !line_start.is_empty(),
            line_start,
            field_term,
            line_term,
            found_end_of_line: false,
            eof: false,
            found_null: false,
            enclosed: false,
            line_truncated: false,
        }
    }

    /// `read_sep_field`
    fn read_rows(
        &self,
        cx: &mut EvalContext,
        file: &mut ReadInfo,
        target: &mut InsertTarget,
        set_columns: &[u16],
    ) -> Result<(), Reported> {
        let share = target.share.clone();
        let (table, items) = (self.table, cx.items);
        let has_enclosed = file.enclosed_char.is_some();
        if !file.line_term.is_empty() {
            for _ in 0..self.tree.ignore_lines {
                if file.next_line() {
                    return file.check_error(cx.thd);
                }
            }
        }
        loop {
            cx.thd.check_killed()?;
            cx.tables[table].restore_default_values();
            let mut nulls = Vec::new();
            let mut read = 0;
            for place in &self.places {
                let Some(text) = file.read_field() else { break };
                read += 1;
                let is_null = !file.enclosed && has_enclosed && text == b"NULL" || text.len() == 1 && file.found_null;
                match place {
                    Place::Column(item) => {
                        let column = column_numbers(items, &[*item])[0];
                        let field = &share.fields[column as usize];
                        let t = &mut cx.tables[table];
                        if field.is_gcol() {
                            continue;
                        }
                        if is_null {
                            set_null(cx, table, field, &mut nulls)?;
                            continue;
                        }
                        field.set_notnull(&mut t.record[0]);
                        if t.next_number_field == Some(column) {
                            t.autoinc_field_has_explicit_non_null_value.set(true);
                        }
                        let _ = field.store_str(cx.thd, &mut t.record[0], &text, file.cs);
                    }
                    Place::Variable { set, value, .. } => {
                        let text = (!is_null).then(|| SqlString::from_bytes(&text, file.cs));
                        assign(cx, *set, *value, text)?;
                    }
                }
            }
            cx.thd.check_error()?;
            file.check_error(cx.thd)?;
            if read == 0 && !self.places.is_empty() {
                return Ok(());
            }
            for place in &self.places[read..] {
                match place {
                    Place::Column(item) => {
                        let field = &share.fields[column_numbers(items, &[*item])[0] as usize];
                        let row = &mut cx.tables[table].record[0];
                        if field.reset(row) != TypeConversionStatus::Ok {
                            let args = [(&field.field_name).into(), cx.thd.da().current_row_for_condition.into()];
                            return Err(cx.thd.my_error(ER_WARN_NULL_TO_NOTNULL, &args));
                        }
                        if field.field_type() == FieldType::Timestamp && !field.is_nullable() {
                            field.store_now(cx.thd, row);
                        }
                        cx.thd.num_truncated_fields += 1;
                        let number = cx.thd.da().current_row_for_condition;
                        cx.thd
                            .push_warning(Severity::Warning, ER_WARN_TOO_FEW_RECORDS, &[number.into()]);
                        cx.thd.check_error()?;
                    }
                    Place::Variable { set, value, .. } => assign(cx, *set, *value, None)?,
                }
            }
            fill_record(cx, table, &share, set_columns, &self.set_exprs, true)?;
            target.invoke_before_insert_triggers(cx)?;
            for column in nulls.into_iter().filter(|c| !set_columns.contains(c)) {
                share.fields[column as usize].set_warning(cx.thd, Severity::Warning, ER_WARN_NULL_TO_NOTNULL, 1);
            }
            cx.thd.check_error()?;
            target.info.set_function_defaults(cx, table)?;
            target.check_and_write(cx)?;
            cx.tables[table].autoinc_field_has_explicit_non_null_value.set(false);
            if file.next_line() {
                return file.check_error(cx.thd);
            }
            if file.line_truncated {
                cx.thd.num_truncated_fields += 1;
                let number = cx.thd.da().current_row_for_condition;
                cx.thd
                    .push_warning(Severity::Warning, ER_WARN_TOO_MANY_RECORDS, &[number.into()]);
                cx.thd.check_error()?;
            }
            cx.thd.da().current_row_for_condition += 1;
        }
    }
}

/// A NULL of the file: a column that takes none keeps its empty value, and is noted.
fn set_null(cx: &mut EvalContext, table: TableId, field: &Field, nulls: &mut Vec<u16>) -> Result<(), Reported> {
    let row = &mut cx.tables[table].record[0];
    let _ = field.reset(row);
    if field.is_nullable() {
        field.set_null(cx.thd, row);
    } else if field.field_type() == FieldType::Timestamp {
        field.store_now(cx.thd, row);
    } else if cx.tables[table].next_number_field != Some(field.field_index) {
        nulls.push(field.field_index);
    }
    Ok(())
}

/// `Item_user_var_as_out_param::set_value`, `set_null_value`
fn assign(cx: &mut EvalContext, set: ItemId, value: ItemId, text: Option<SqlString>) -> Result<(), Reported> {
    if let ItemKind::Param(param) = &cx.items[value].kind {
        param.set(text.map_or(CachedValue::Null, CachedValue::String), false);
    }
    cx.val_native(set)?;
    cx.thd.check_error()
}

enum Source<'a> {
    File(File),
    /// Packets up to an empty one
    Client(&'a mut Net),
}

enum Failed {
    File(std::io::Error),
    Client(NetError),
    /// A byte that begins no character: what the field has before it
    Character(Vec<u8>),
}

/// `READ_INFO`
struct ReadInfo<'a> {
    source: Source<'a>,
    /// The part of the file that is read now; `at` is the next byte.
    data: Vec<u8>,
    at: usize,
    /// So many bytes behind `at` are there, unless the file has `ended`.
    ahead: usize,
    ended: bool,
    failed: Option<Failed>,
    /// All that has been read, for the log.
    /// shortcut: it stays in memory until the end, write its blocks as they come if large files are loaded with binlog_format=STATEMENT.
    kept: Option<Vec<u8>>,
    cs: &'static CharsetInfo,
    enclosed_char: Option<u8>,
    escape_char: Option<u8>,
    field_term: Vec<u8>,
    line_term: Vec<u8>,
    line_start: Vec<u8>,
    start_of_line: bool,
    found_end_of_line: bool,
    eof: bool,
    found_null: bool,
    /// The last field stood in quotes.
    enclosed: bool,
    line_truncated: bool,
}

impl ReadInfo<'_> {
    /// `net_request_file`
    fn request(&mut self, thd: &mut Thd, name: &[u8]) -> Result<(), Reported> {
        let Source::Client(net) = &mut self.source else {
            return Ok(());
        };
        let sent = net.write(&[&[251], name].concat()).and_then(|()| net.flush());
        sent.map_err(|e| {
            self.ended = true;
            e.report(thd)
        })
    }

    /// `_my_b_read`, `_my_b_net_read`: what has been used goes, but for the last byte, to which the reader may return.
    fn fill(&mut self) {
        const BLOCK: u64 = 128 << 10;
        self.data.drain(..self.at.saturating_sub(1).min(self.data.len()));
        self.at = self.at.min(1);
        while !self.ended && self.data.len() < self.at + self.ahead {
            let start = self.data.len();
            let read = match &mut self.source {
                Source::File(file) => file.take(BLOCK).read_to_end(&mut self.data).map_err(Failed::File),
                Source::Client(net) => net.read().map_err(Failed::Client).map(|packet| {
                    self.data.extend_from_slice(&packet);
                    let length = packet.len();
                    net.recycle(packet);
                    length
                }),
            };
            self.ended = !matches!(read, Ok(1..));
            self.failed = read.err();
            if let Some(kept) = &mut self.kept {
                kept.extend_from_slice(&self.data[start..]);
            }
        }
    }

    /// The client does not listen before it has sent all.
    fn skip_data_till_eof(&mut self) {
        let Source::Client(net) = &mut self.source else { return };
        while !self.ended {
            self.ended = net.read().map_or(true, |packet| packet.is_empty());
        }
    }

    fn check_error(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        match self.failed.take() {
            None => Ok(()),
            Some(Failed::Client(e)) => Err(e.report(thd)),
            Some(Failed::Character(text)) => {
                let args = [self.cs.csname.into(), (&text).into()];
                Err(thd.my_error(ER_INVALID_CHARACTER_STRING, &args))
            }
            Some(Failed::File(e)) => {
                let number = e.raw_os_error().unwrap_or(0);
                let text = HaError(number).text();
                Err(thd.my_error(EE_READ, &["LOAD DATA".into(), number.into(), (&text).into()]))
            }
        }
    }

    fn get(&mut self) -> Option<u8> {
        if !self.ended && self.data.len() < self.at + self.ahead {
            self.fill();
        }
        let byte = self.data.get(self.at).copied();
        self.at += 1;
        byte
    }

    fn unescape(&mut self, byte: u8) -> u8 {
        match byte {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'0' => 0,
            b'Z' => 26,
            b'N' => {
                self.found_null = true;
                byte
            }
            _ => byte,
        }
    }

    /// `GET_MBCHARLEN`: how many bytes a character has that begins with this one, which has been read; 0: none does.
    fn mbcharlen(&self, byte: u8) -> usize {
        let length = match self.cs.mbcharlen(byte.into()) {
            // In gb18030 the second byte tells it.
            0 if self.cs.csname == "gb18030" => {
                (self.data.get(self.at)).map_or(0, |&next| self.cs.mbcharlen(u32::from(byte) << 8 | u32::from(next)))
            }
            length => length,
        };
        length as usize
    }

    /// `PUSH`: these are read next.
    fn push_back(&mut self, bytes: &[u8]) {
        self.data.splice(..self.at, bytes.iter().copied());
        self.at = 0;
    }

    /// `terminator`: the text, whose first byte has been read, is there; then it is passed.
    fn terminator(&mut self, text: &[u8]) -> bool {
        let found = !text.is_empty() && self.data[self.at - 1..].starts_with(text);
        if found {
            self.at += text.len() - 1;
        }
        found
    }

    /// `find_start_of_fields`: what stands before the start of a line is left out.
    fn find_start_of_fields(&mut self) -> bool {
        loop {
            let rest = self.data.get(self.at..).unwrap_or_default();
            let start = rest.windows(self.line_start.len()).position(|w| w == self.line_start);
            if let Some(start) = start {
                self.at += start + self.line_start.len();
                return true;
            }
            if self.ended {
                self.at = self.data.len();
                (self.found_end_of_line, self.eof) = (true, true);
                return false;
            }
            // Its first bytes may be there already.
            self.at = (self.data.len() + 1).saturating_sub(self.line_start.len()).max(self.at);
            self.fill();
        }
    }

    /// `read_field`; `None`: the line has no more.
    fn read_field(&mut self) -> Option<Vec<u8>> {
        self.found_null = false;
        if self.found_end_of_line {
            return None;
        }
        if std::mem::take(&mut self.start_of_line) && !self.find_start_of_fields() {
            return None;
        }
        let Some(first) = self.get() else {
            (self.found_end_of_line, self.eof) = (true, true);
            return None;
        };
        let (field_term, line_term) = (self.field_term.clone(), self.line_term.clone());
        let quote = Some(first).filter(|&c| Some(c) == self.enclosed_char);
        if quote.is_none() {
            self.at -= 1;
        }
        let mut out = Vec::new();
        self.enclosed = false;
        let mut escaped_mb = false;
        'file: while let Some(byte) = self.get() {
            if Some(byte) == self.escape_char {
                let Some(next) = self.get() else {
                    out.push(byte);
                    break;
                };
                if self.escape_char != self.enclosed_char || next == byte {
                    if self.mbcharlen(next) == 1 {
                        let meant = self.unescape(next);
                        out.push(meant);
                    } else {
                        // The export escapes the second byte of a character, too, when it is one that means something.
                        escaped_mb = true;
                        self.at -= 1;
                    }
                    continue;
                }
                self.at -= 1;
            }
            if quote.is_none() {
                if self.terminator(&line_term) {
                    self.found_end_of_line = true;
                    return Some(out);
                }
                if self.terminator(&field_term) {
                    return Some(out);
                }
            } else if Some(byte) == quote {
                let next = self.get();
                if next == quote {
                    out.push(byte);
                    continue;
                }
                if next.is_none() || self.terminator(&line_term) {
                    (self.enclosed, self.found_end_of_line) = (true, true);
                    return Some(out);
                }
                if self.terminator(&field_term) {
                    self.enclosed = true;
                    return Some(out);
                }
                self.at -= 1;
            }
            let length = self.mbcharlen(byte);
            if length == 0 {
                let text = quote.into_iter().chain(out).take_while(|&b| b != 0).collect();
                self.failed = Some(Failed::Character(text));
                return None;
            }
            out.push(byte);
            if length == 1 {
                continue;
            }
            let start = out.len() - 1;
            while out.len() < start + length {
                let Some(mut next) = self.get() else {
                    out.truncate(start);
                    break 'file;
                };
                if escaped_mb && Some(next) == self.escape_char {
                    next = self.get().map_or(u8::MAX, |next| self.unescape(next));
                }
                out.push(next);
            }
            escaped_mb = false;
            if self.cs.ismbchar(&out[start..]) == 0 {
                self.push_back(&out[start + 1..]);
                out.truncate(start + 1);
            }
        }
        // The file ends inside of quotes: they belong to the text.
        if let Some(quote) = quote {
            out.insert(0, quote);
        }
        (self.found_end_of_line, self.eof) = (true, true);
        Some(out)
    }

    /// `next_line`: goes behind the end of the line; `true` at the end of the file.
    fn next_line(&mut self) -> bool {
        self.line_truncated = false;
        self.start_of_line = !self.line_start.is_empty();
        if self.found_end_of_line || self.eof {
            self.found_end_of_line = false;
            return self.eof;
        }
        if self.line_term.is_empty() {
            return false;
        }
        let line_term = self.line_term.clone();
        loop {
            let Some(mut byte) = self.get() else {
                self.eof = true;
                return true;
            };
            let length = self.mbcharlen(byte);
            for _ in 1..length {
                let Some(next) = self.get() else {
                    self.eof = true;
                    return true;
                };
                byte = next;
            }
            if length > 1 && Some(byte) == self.escape_char {
                continue;
            }
            if Some(byte) == self.escape_char {
                self.line_truncated = true;
                if self.get().is_none() {
                    return true;
                }
                continue;
            }
            if self.terminator(&line_term) {
                return false;
            }
            self.line_truncated = true;
        }
    }
}
