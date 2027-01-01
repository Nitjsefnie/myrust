// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_load.cc.

//! LOAD DATA and LOAD XML, of a file on the server or of the client.

mod read_info;

use crate::select_into::{path_of_file, separator};
use crate::sql_data_change::{CopyInfo, Duplicates};
use crate::sql_insert::{InsertTarget, ThroughView, column_numbers, end_scans, fill_record, validate_gc_assignment};
use crate::sql_select::SqlCmdDml;
use crate::thread_tables::unique_table;
use errors::*;
use handler::*;
use item::item_func_var::ItemFuncSetUserVar;
use item::{CachedValue, EvalContext, Item, ItemId, ItemKind, TableId};
use parser::{FileType, LoadDataLock, LoadSourceType, OnDuplicate, PtExprKind, PtLoadTable};
use protocol::{CLIENT_LOCAL_FILES, Protocol};
use query::{ColumnPos, Executor, NewTable, ParseContext, Resolver, field_for_view_update};
use read_info::{Format, ReadInfo, Source};
use session::auth_acls::{DELETE_ACL, INSERT_ACL};
use session::sql_mode::MODE_NO_BACKSLASH_ESCAPES;
use session::{CheckFields, GLOBAL, Reported, Severity, Thd};
use std::fs::File;
use std::os::unix::fs::FileTypeExt;
use strings::SqlString;

/// Where a field of the file goes.
#[derive(Clone, Copy)]
enum Place {
    Column(ItemId),
    /// The assignment to a variable, and the parameter that is its value.
    Variable {
        set: ItemId,
        value: ItemId,
    },
}

/// `Sql_cmd_load_table`
struct SqlCmdLoadTable {
    /// The table, or the one below the view
    table: TableId,
    view: ThroughView,
    tree: PtLoadTable,
    places: Vec<Place>,
    set_columns: Vec<ItemId>,
    set_exprs: Vec<ItemId>,
}

/// `Sql_cmd_load_table::execute`, up to the tables
pub fn precheck(thd: &mut Thd, protocol: &Protocol, tree: &PtLoadTable) -> Result<(), Reported> {
    let wrong = match tree.is_bulk_operation {
        true => return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["Bulk Load".into()])),
        false if tree.file_count > 0 => Some("multiple files"),
        false if tree.source_type == LoadSourceType::Url => Some("URI/URL source"),
        false if tree.compression_algorithm.as_ref().is_some_and(|name| !name.is_empty()) => {
            Some("COMPRESSION specified!")
        }
        false if matches!(json::parse(&tree.filename), Ok(json::JsonDom::Object(_))) => {
            Some("JSON object specified as filename!")
        }
        false => None,
    };
    if let Some(wrong) = wrong {
        return Err(thd.my_error(
            ER_WRONG_USAGE,
            &["LOAD DATA without BULK Algorithm".into(), wrong.into()],
        ));
    }
    let may_be_local = protocol.has_client_capability(CLIENT_LOCAL_FILES) && GLOBAL.local_infile.get();
    if tree.is_local_file && !may_be_local {
        return Err(thd.my_error(ER_CLIENT_LOCAL_FILES_DISABLED, &[]));
    }
    Ok(())
}

/// `PT_load_table::make_cmd`
pub fn make_cmd(r: &mut Resolver, mut tree: PtLoadTable) -> Result<Box<dyn SqlCmdDml>, Reported> {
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
            let mut set = Item::func(Box::new(ItemFuncSetUserVar::new(name)), [value]);
            set.base.item_name.set(name);
            let set = r.items.add(set);
            r.lex.set_var_list.push(set);
            places.push(Place::Variable { set, value });
        } else {
            places.push(Place::Column(r.itemize(&mut pc, expr)?));
        }
    }
    let set_columns = r.itemize_all(&mut pc, std::mem::take(&mut tree.set_list.set_vars))?;
    let set_exprs = r.itemize_all(&mut pc, std::mem::take(&mut tree.set_list.set_exprs))?;
    Ok(Box::new(SqlCmdLoadTable {
        table,
        view: ThroughView::default(),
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
        let (block, named) = (r.lex.current(), self.table);
        r.setup_tables_of(block, &[named])?;
        let is_view = r.lex[named].is_view;
        if is_view {
            self.find_table_of_view(r)?;
        }
        let table = self.table;
        r.lex[table].inserted = true;
        let others: Vec<_> = r.lex.query_tables.iter().copied().filter(|&t| t != named).collect();
        if unique_table(r, table, &others, false).is_some() {
            let name = r.lex[named].table_name.clone();
            return Err(r.thd.my_error(ER_UPDATE_TABLE_USED, &[(&name[..]).into()]));
        }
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
                Place::Variable { set, .. } => r.fix_fields(set)?,
            }
        }
        r.setup_columns(&mut self.set_columns, true)?;
        r.setup_values(&self.set_columns, &mut self.set_exprs)?;
        let is_empty = |s: &Option<parser::PtString>| s.as_ref().is_some_and(|s| s.str.is_empty());
        let has_no_term = is_empty(&self.tree.field_separators.field_term);
        let columns = column_numbers(r.items, &self.own_columns());
        let has_blob = columns.iter().any(|&c| share.fields[c as usize].flags & BLOB_FLAG != 0);
        if has_blob && has_no_term && is_empty(&self.tree.line_separators.line_term) {
            return Err(r.thd.my_error(ER_BLOBS_AND_NO_TERMINATED, &[]));
        }
        let encloses = separator(&self.tree.field_separators.enclosed, b"").first().is_some();
        if columns.len() < self.places.len() && has_no_term && !encloses {
            return Err(r.thd.my_error(ER_LOAD_FROM_FIXED_SIZE_ROWS_TO_VAR, &[]));
        }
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
        let set_columns = column_numbers(r.items, &self.set_columns);
        let mut changed = column_numbers(r.items, &self.own_columns());
        changed.extend(&set_columns);
        let duplicates = match self.tree.on_duplicate {
            OnDuplicate::ReplaceDup => Duplicates::Replace,
            _ => Duplicates::Error,
        };
        r.thd.num_truncated_fields = 0;
        let table = &mut r.tables[self.table];
        let info = CopyInfo::insert(changed, true, duplicates);
        let mut target = InsertTarget::new(self.table, table, info);
        target.view.clone_from(&self.view);
        target.start_create(r.thd, table, r.lex.ignore)?;
        let name = self.file_name(r);
        let source = match self.tree.is_local_file {
            true => request_file(r.thd, protocol, &self.tree.filename),
            false => open_file(r.thd, &name),
        };
        let (mut file, loaded) = match source {
            Ok(source) => (ReadInfo::new(source, self.format(r)), Ok(())),
            Err(reported) => (ReadInfo::new(Source::Ended, self.format(r)), Err(reported)),
        };
        r.thd.check_for_truncated_fields = CheckFields::Warn;
        let executor = Executor::new(r.lex);
        let cx = &mut EvalContext {
            thd: r.thd,
            items: r.items,
            tables: r.tables,
            services: &executor,
        };
        let loaded = loaded.and_then(|()| {
            let mut load = Load {
                cmd: self,
                file: &mut file,
                target: &mut target,
                set_columns: &set_columns,
                skip_lines: self.tree.ignore_lines,
                name: &name,
            };
            load.read_rows(cx)
        });
        end_scans(cx.tables);
        let ended = target.end(cx, loaded);
        cx.thd.check_for_truncated_fields = CheckFields::Ignore;
        if ended.is_err() {
            file.skip_data_till_eof();
        }
        ended?;
        let stats = target.info.stats;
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

/// `net_request_file`
fn request_file<'a>(thd: &mut Thd, protocol: &'a mut Protocol, name: &[u8]) -> Result<Source<'a>, Reported> {
    const LOCAL_FILE: u8 = 251;
    let asked = protocol.net.write(&[&[LOCAL_FILE], name].concat());
    asked
        .and_then(|()| protocol.net.flush())
        .map_err(|error| error.report(thd))?;
    Ok(Source::Client(protocol))
}

fn open_file(thd: &mut Thd, name: &str) -> Result<Source<'static>, Reported> {
    let path = path_of_file(thd, name)?;
    let wrong = |thd: &mut Thd, code, e: std::io::Error| {
        let number = e.raw_os_error().unwrap_or(0);
        let text = HaError(number).text();
        thd.my_error(code, &[name.into(), number.into(), (&text).into()])
    };
    let kind = match std::fs::metadata(&path) {
        Ok(about) => about.file_type(),
        Err(e) => return Err(wrong(thd, EE_STAT, e)),
    };
    if !kind.is_file() && !kind.is_fifo() {
        return Err(thd.my_error(ER_TEXTFILE_NOT_READABLE, &[name.into()]));
    }
    File::open(&path)
        .map(Source::File)
        .map_err(|e| wrong(thd, EE_FILENOTFOUND, e))
}

impl SqlCmdLoadTable {
    /// `updatable_base_table`: a view of one table that can be written through
    fn find_table_of_view(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let view = self.table;
        r.resolve_view_for_insert(r.lex.current(), view)?;
        if !r.lex[view].updatable || !r.lex[view].is_merged() || r.is_multiple_tables(view) {
            let alias = r.lex[view].alias.clone();
            return Err(r
                .thd
                .my_error(ER_NON_UPDATABLE_TABLE, &[(&alias[..]).into(), "LOAD".into()]));
        }
        while let Some(&below) = r.lex[self.table].merge_underlying_list.first() {
            self.table = below;
        }
        let duplicates = match self.tree.on_duplicate {
            OnDuplicate::ReplaceDup => Duplicates::Replace,
            _ => Duplicates::Error,
        };
        self.view = ThroughView::of(r, view, duplicates)?;
        Ok(())
    }

    /// The columns that the file fills
    fn own_columns(&self) -> Vec<ItemId> {
        let of = |p: &Place| match p {
            Place::Column(column) => Some(*column),
            Place::Variable { .. } => None,
        };
        self.places.iter().filter_map(of).collect()
    }

    /// The path of the file: a mere name lies in the database of the session, or else of the table.
    fn file_name(&self, r: &Resolver) -> String {
        let name = String::from_utf8_lossy(&self.tree.filename).into_owned();
        let db = r.thd.db().map_or(&r.lex[self.table].db[..], |db| &db[..]);
        let below = match name.contains('/') {
            true => name,
            false => format!("{}/{name}", String::from_utf8_lossy(db)),
        };
        let home = GLOBAL.datadir.get();
        let home = String::from_utf8_lossy(home.as_deref().unwrap_or_default()).into_owned();
        std::path::Path::new(&home).join(below).to_string_lossy().into_owned()
    }

    fn format(&self, r: &Resolver) -> Format {
        let (field, line) = (&self.tree.field_separators, &self.tree.line_separators);
        let without_escapes = r.thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES != 0 && field.escaped.is_none();
        let default = r.thd.variables.collation_database.get();
        let line_term = match (self.tree.filetype, &self.tree.opt_xml_rows_identified_by) {
            (FileType::Xml, Some(row)) => row.str.to_vec(),
            (FileType::Xml, None) => b"<row>".to_vec(),
            _ => separator(&line.line_term, b"\n"),
        };
        Format {
            cs: self.tree.opt_charset.or(default).unwrap_or(strings::my_charset_bin),
            enclosed: separator(&field.enclosed, b"").first().copied(),
            escape: separator(&field.escaped, b"\\")
                .first()
                .copied()
                .filter(|_| !without_escapes),
            field_term: separator(&field.field_term, b"\t"),
            line_term,
            line_start: separator(&line.line_start, b""),
        }
    }
}

/// What the loops over the rows have in common
struct Load<'a, 'f> {
    cmd: &'a SqlCmdLoadTable,
    file: &'a mut ReadInfo<'f>,
    target: &'a mut InsertTarget,
    set_columns: &'a [u16],
    skip_lines: u64,
    name: &'a str,
}

impl Load<'_, '_> {
    fn read_rows(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let (field, line) = (&self.cmd.tree.field_separators, &self.cmd.tree.line_separators);
        let is_xml = self.cmd.tree.filetype == FileType::Xml;
        if !is_xml && !separator(&line.line_term, b"\n").is_empty() {
            while self.skip_lines > 0 {
                self.skip_lines -= 1;
                if self.file.next_line() {
                    break;
                }
            }
        }
        let is_fixed = separator(&field.field_term, b"\t").is_empty() && separator(&field.enclosed, b"").is_empty();
        let read = match () {
            () if is_xml => self.read_xml_field(cx),
            () if is_fixed => self.read_fixed_length(cx),
            () => self.read_sep_field(cx),
        };
        read?;
        self.file.check(cx.thd, self.name)
    }

    /// Before each row
    fn begin_row(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        cx.thd.check_killed()?;
        let table = &mut cx.tables[self.cmd.table];
        table.autoinc_field_has_explicit_non_null_value.set(false);
        table.restore_default_values();
        validate_default_values_of_unset_fields(cx.thd, table)
    }

    fn store(&self, cx: &mut EvalContext, item: ItemId, text: &[u8]) {
        let column = column_numbers(cx.items, &[item])[0];
        let field = &self.target.share.fields[column as usize];
        let t = &mut cx.tables[self.cmd.table];
        if field.is_gcol() {
            return;
        }
        field.set_notnull(&mut t.record[0]);
        if t.next_number_field == Some(column) {
            t.autoinc_field_has_explicit_non_null_value.set(true);
        }
        let _ = field.store_str(cx.thd, &mut t.record[0], text, self.file.cs);
    }

    fn warn(cx: &mut EvalContext, code: u32) -> Result<(), Reported> {
        cx.thd.num_truncated_fields += 1;
        let number = cx.thd.da().current_row_for_condition;
        cx.thd.push_warning(Severity::Warning, code, &[number.into()]);
        cx.thd.check_error()
    }

    /// The row with SET, triggers and constraints. `nulls`: columns without NULL for which the file had one. `false`: IGNORE has left it out.
    fn write(&mut self, cx: &mut EvalContext, nulls: Vec<u16>) -> Result<bool, Reported> {
        let (table, share) = (self.cmd.table, self.target.share.clone());
        fill_record(cx, table, &share, self.set_columns, &self.cmd.set_exprs, true)?;
        self.target.invoke_before_insert_triggers(cx)?;
        for column in nulls.into_iter().filter(|c| !self.set_columns.contains(c)) {
            share.fields[column as usize].set_warning(cx.thd, Severity::Warning, ER_WARN_NULL_TO_NOTNULL, 1);
        }
        cx.thd.check_error()?;
        self.target.info.set_function_defaults(cx, table)?;
        self.target.check_and_write(cx)
    }

    /// Goes on behind a row. `true`: it was the last one.
    fn end_row(&mut self, cx: &mut EvalContext, is_written: bool) -> Result<bool, Reported> {
        if self.file.next_line() {
            return Ok(true);
        }
        if is_written {
            if self.file.line_truncated {
                Self::warn(cx, ER_WARN_TOO_MANY_RECORDS)?;
            }
            cx.thd.da().current_row_for_condition += 1;
        }
        Ok(false)
    }

    /// `read_fixed_length`: rows of fixed size, something more, and a newline that may be missing
    fn read_fixed_length(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        const BLOB_LENGTH: usize = 4096;
        let share = self.target.share.clone();
        let items = self.cmd.own_columns();
        let columns = column_numbers(cx.items, &items);
        let length_of = |&c: &u16| match share.fields[c as usize].flags & BLOB_FLAG {
            0 => share.fields[c as usize].field_length as usize,
            _ => BLOB_LENGTH,
        };
        let length = columns.iter().map(length_of).sum();
        while self.file.read_fixed_length(length) {
            if self.skip_lines > 0 {
                cx.thd.check_killed()?;
                self.skip_lines -= 1;
                continue;
            }
            self.begin_row(cx)?;
            let row = self.file.field().to_vec();
            let mut rest = &row[..];
            for (&item, &column) in items.iter().zip(&columns) {
                let field = &share.fields[column as usize];
                if rest.is_empty() {
                    field.set_notnull(&mut cx.tables[self.cmd.table].record[0]);
                    Self::warn(cx, ER_WARN_TOO_FEW_RECORDS)?;
                    if field.field_type() == FieldType::Timestamp && !field.is_nullable() {
                        field.store_now(cx.thd, &mut cx.tables[self.cmd.table].record[0]);
                    }
                    continue;
                }
                let text;
                (text, rest) = rest.split_at(rest.len().min(field.field_length as usize));
                self.store(cx, item, text);
            }
            if !rest.is_empty() {
                Self::warn(cx, ER_WARN_TOO_MANY_RECORDS)?;
            }
            cx.thd.check_error()?;
            let is_written = self.write(cx, Vec::new())?;
            if self.end_row(cx, is_written)? {
                break;
            }
        }
        Ok(())
    }

    /// `read_sep_field`
    fn read_sep_field(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let share = self.target.share.clone();
        let (cmd, table) = (self.cmd, self.cmd.table);
        let has_enclosed = !separator(&cmd.tree.field_separators.enclosed, b"").is_empty();
        loop {
            self.begin_row(cx)?;
            let (mut nulls, mut read) = (Vec::new(), 0);
            for place in &cmd.places {
                if !self.file.read_field() {
                    break;
                }
                read += 1;
                if self.skip_lines > 0 {
                    continue;
                }
                let text = self.file.field();
                let is_null =
                    !self.file.enclosed && has_enclosed && text == b"NULL" || text.len() == 1 && self.file.found_null;
                match *place {
                    Place::Column(item) if is_null => {
                        let field = &share.fields[column_numbers(cx.items, &[item])[0] as usize];
                        if !field.is_gcol() {
                            set_null(cx, table, field, &mut nulls)?;
                        }
                    }
                    Place::Column(item) => self.store(cx, item, self.file.field()),
                    Place::Variable { set, value } => {
                        let text = (!is_null).then(|| SqlString::from_bytes(text, self.file.cs));
                        assign(cx, set, value, text)?;
                    }
                }
            }
            self.file.check(cx.thd, self.name)?;
            if self.skip_lines > 0 {
                self.skip_lines -= 1;
                continue;
            }
            if read == 0 && !cmd.places.is_empty() {
                return Ok(());
            }
            for place in &cmd.places[read..] {
                match *place {
                    Place::Column(item) => {
                        let field = &share.fields[column_numbers(cx.items, &[item])[0] as usize];
                        let row = &mut cx.tables[table].record[0];
                        let _ = field.reset(row);
                        if field.field_type() == FieldType::Timestamp && !field.is_nullable() {
                            field.store_now(cx.thd, row);
                        }
                        Self::warn(cx, ER_WARN_TOO_FEW_RECORDS)?;
                    }
                    Place::Variable { set, value } => assign(cx, set, value, None)?,
                }
            }
            let is_written = self.write(cx, nulls)?;
            if self.end_row(cx, is_written)? {
                return Ok(());
            }
        }
    }

    /// `read_xml_field`
    fn read_xml_field(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let share = self.target.share.clone();
        let (cmd, table) = (self.cmd, self.cmd.table);
        while self.file.read_xml() {
            if self.skip_lines > 0 {
                cx.thd.check_killed()?;
                self.skip_lines -= 1;
                continue;
            }
            self.begin_row(cx)?;
            for place in &cmd.places {
                let item = match *place {
                    Place::Column(item) | Place::Variable { set: item, .. } => item,
                };
                let name = cx.items[item].base.item_name.as_bytes();
                let tag = self.file.taglist.iter().find(|tag| tag.field == name);
                match (*place, tag) {
                    (Place::Column(item), Some(tag)) => self.store(cx, item, &tag.value),
                    (Place::Column(item), None) => {
                        let field = &share.fields[column_numbers(cx.items, &[item])[0] as usize];
                        if field.is_gcol() {
                            continue;
                        }
                        let mut nulls = Vec::new();
                        set_null(cx, table, field, &mut nulls)?;
                        let t = &mut cx.tables[table];
                        if t.next_number_field == Some(field.field_index) {
                            t.autoinc_field_has_explicit_non_null_value.set(true);
                        }
                        if !nulls.is_empty() {
                            field.set_warning(cx.thd, Severity::Warning, ER_WARN_NULL_TO_NOTNULL, 1);
                        }
                    }
                    (Place::Variable { set, value }, tag) => {
                        let text = tag.map(|tag| SqlString::from_bytes(&tag.value, self.file.cs));
                        assign(cx, set, value, text)?;
                    }
                }
            }
            cx.thd.check_error()?;
            if self.write(cx, Vec::new())? {
                cx.thd.da().current_row_for_condition += 1;
            }
        }
        Ok(())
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
