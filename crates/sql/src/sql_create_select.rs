// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_insert.cc (Query_result_create, create_table_from_items), sql/sql_cmd_ddl_table.cc (execute,
// populate_table), sql/sql_tmp_table.cc (create_tmp_field, generate_create_field), sql/item.cc (make_string_field and kin).

//! CREATE TABLE ... SELECT: the columns of a query become those of the table, and its rows the table's.

use crate::auth::precheck::check_ddl;
use crate::decide_logging_format::{
    UNSAFE_CREATE_IGNORE_SELECT, UNSAFE_CREATE_REPLACE_SELECT, UNSAFE_CREATE_SELECT_AUTOINC,
};
use crate::error_handler::IgnoreErrorHandler;
use crate::sql_alter::{AlterInfo, CreateInfo};
use crate::sql_base::{OpenedTable, open_table, tdc_remove_table};
use crate::sql_data_change::{CopyInfo, Duplicates};
use crate::sql_insert::{InsertTarget, insert_query};
use crate::sql_parse::{Command, Params};
use crate::sql_prepare;
use crate::sql_table::{self, DropTables, mysql_create_table};
use crate::statement_log;
use crate::table::TableName;
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use crate::value_generator::StatementItems;
use dd::DictionaryClient;
use errors::*;
use handler::*;
use item::{ItemId, ItemKind, Items, OpenTables, SpFrame, Sumfunctype, TableId};
use mysys::my_decimal::{my_decimal_length_to_precision, my_decimal_precision_to_length};
use parser::{CreateTableDefinition, OnDuplicate, PtCreateTableStmt, QueryExpressionBody, Statement};
use query::{Lex, ParseContext, Resolver, TableRef};
use session::query_options::SELECT_NO_UNLOCK;
use session::{Reported, Severity, Sqlcom, Thd};
use std::sync::Arc;

/// `CONVERT_IF_BIGGER_TO_BLOB`
const CONVERT_IF_BIGGER_TO_BLOB: u32 = 512;
const MY_INT32_NUM_DECIMAL_DIGITS: u32 = 11;
const DECIMAL_MAX_SCALE: u8 = 30;
const DECIMAL_MAX_PRECISION: u32 = 65;

/// A CREATE TABLE with a query, taken apart but for that.
pub struct CreateSelect<'a> {
    pub name: &'a TableName,
    pub create_info: &'a mut CreateInfo,
    pub alter_info: &'a mut AlterInfo,
    pub items: &'a mut StatementItems,
    pub if_not_exists: bool,
    pub on_duplicate: OnDuplicate,
}

fn lex_of(text: Arc<[u8]>, params: Params, on_duplicate: OnDuplicate) -> Lex {
    Lex {
        text,
        param_positions: params.list,
        param_values: params.values,
        sql_command: Sqlcom::CreateTable,
        ignore: on_duplicate == OnDuplicate::IgnoreDup,
        ..Default::default()
    }
}

/// `Sql_cmd_create_table::prepare`: resolves the query, for PREPARE.
pub fn prepare(command: Command, stmt: PtCreateTableStmt) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let statement = Statement::CreateTable(Box::new(stmt));
    check_ddl(thd, &statement)?;
    let Statement::CreateTable(stmt) = statement else {
        unreachable!("just made");
    };
    let CreateTableDefinition::Elements(elements) = stmt.definition else {
        unreachable!("the caller asked for its query");
    };
    let query = elements.opt_query_expression.expect("the caller asked for it");
    let params = Params {
        list: command.param_list,
        values: command.params,
    };
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = lex_of(command.text, params, elements.on_duplicate);
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let answer = command.only_prepare.flatten();
    let done = contextualize(&mut r, query)
        .map(|()| r.lex.update_hint_vars(r.thd))
        .and_then(|()| open_tables(&mut r))
        .and_then(|()| resolve(&mut r))
        .and_then(|()| sql_prepare::end_prepare(&mut r, protocol, answer));
    r.lex.restore_hint_vars(r.thd);
    close_thread_tables(thd, &mut tables);
    done
}

fn contextualize(r: &mut Resolver, query: QueryExpressionBody) -> Result<(), Reported> {
    let block = r.new_top_level_query()?;
    let mut pc = ParseContext::new(block);
    r.contextualize_query(&mut pc, query)?;
    r.finalize_query_expression(&mut pc)
}

/// `select_like_stmt_test`
fn resolve(r: &mut Resolver) -> Result<(), Reported> {
    let unit = r.lex.unit.expect("the statement has a query");
    r.check_secondary_engine()?;
    r.prepare_expression(unit, SELECT_NO_UNLOCK, 0)?;
    match r.lex.only_in_secondary_engine {
        Some(_) => Err(r.no_secondary_engine()),
        None => Ok(()),
    }
}

impl CreateSelect<'_> {
    /// `Sql_cmd_create_table::execute` with a query. It answers.
    pub fn execute(
        mut self,
        thd: &mut Thd,
        text: &[u8],
        params: Params,
        query: QueryExpressionBody,
    ) -> Result<(), Reported> {
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = lex_of(text.into(), params, self.on_duplicate);
        let mut r = Resolver {
            thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        if r.lex.ignore {
            r.lex.binlog_stmt_flags |= UNSAFE_CREATE_IGNORE_SELECT;
        } else if self.on_duplicate == OnDuplicate::ReplaceDup {
            r.lex.binlog_stmt_flags |= UNSAFE_CREATE_REPLACE_SELECT;
        }
        contextualize(&mut r, query)?;
        r.lex.update_hint_vars(r.thd);
        let mut created = false;
        let ignore = r.lex.ignore;
        // Constants are converted while the query is resolved, and only warn.
        r.thd.strict_error_handler = false;
        let done = self.prepare(&mut r).and_then(|exists| {
            if exists {
                r.thd.my_ok(0, 0, b"");
                return Ok(());
            }
            r.thd.strict_error_handler = !ignore && r.thd.is_strict_mode();
            r.thd.is_ignore = ignore;
            if ignore {
                r.thd.push_internal_handler(Box::new(IgnoreErrorHandler));
            }
            let done = self.populate_table(&mut r, &mut created);
            if ignore {
                r.thd.pop_internal_handler();
            }
            (r.thd.is_ignore, r.thd.strict_error_handler) = (false, false);
            done
        });
        r.lex.restore_hint_vars(r.thd);
        close_thread_tables(r.thd, r.tables);
        // The rows were read beside sessions that use the parents; the new foreign keys are shown to nobody who does.
        let done = done.and_then(|()| match created {
            true => crate::lock::upgrade_fk_parents(thd, &sql_table::new_parents(self.alter_info)),
            false => Ok(()),
        });
        let done = done.and_then(|()| DictionaryClient::commit_modified_objects(thd));
        if done.is_err() && created {
            self.drop_table(thd);
        }
        if done.is_err() {
            DictionaryClient::rollback_modified_objects(thd);
        }
        done
    }

    /// Opens the tables of the query and resolves it; `true`: the table is there already, which `IF NOT EXISTS` allows.
    fn prepare(&mut self, r: &mut Resolver) -> Result<bool, Reported> {
        let is_temporary = self.create_info.is_temporary();
        if !is_temporary {
            crate::lock::lock_new_table_name(r.thd, self.name)?;
        }
        open_tables(r)?;
        let name = self.name.table_name.as_str();
        if sql_table::table_exists(r.thd, self.name, is_temporary)? {
            if !self.if_not_exists {
                return Err(r.thd.my_error(ER_TABLE_EXISTS_ERROR, &[name.into()]));
            }
            r.thd
                .push_warning(Severity::Note, ER_TABLE_EXISTS_ERROR, &[name.into()]);
            statement_log::is_not_logged(r.thd);
            return Ok(true);
        }
        for &t in &r.lex.query_tables {
            let t = &r.lex[t];
            if t.lock_type >= ThrLockType::WriteAllowWrite {
                let args = [(&t.table_name[..]).into(), name.into()];
                return Err(r.thd.my_error(ER_CANT_UPDATE_TABLE_IN_CREATE_TABLE_SELECT, &args));
            }
        }
        resolve(r)?;
        sql_prepare::keep_types_of_columns(r);
        Ok(false)
    }

    /// `populate_table`
    fn populate_table(&mut self, r: &mut Resolver, created: &mut bool) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("the statement has a query");
        let fields = r.visible_fields(r.lex.global_parameters(unit));
        if !r.thd.variables.explicit_defaults_for_timestamp {
            sql_table::promote_first_timestamp_column(&mut self.alter_info.create_list);
        }
        for &item in &fields {
            let column = generate_create_field(r, item)?;
            let has_decimals = column.decimals != u32::from(DECIMAL_NOT_SPECIFIED);
            let flags = (column.flags & UNSIGNED_FLAG != 0, column.flags & ZEROFILL_FLAG != 0);
            sql_table::warn_on_deprecated_type(r.thd, column.sql_type, has_decimals, flags);
            self.alter_info.create_list.push(column);
        }
        self.create_info.select_field_count = fields.len();
        mysql_create_table(r.thd, self.name, self.create_info, self.alter_info, self.items, false)?;
        *created = true;
        let table = match open_table(r.thd, self.name, MdlType::SharedWrite)? {
            OpenedTable::Table(table) => table,
            OpenedTable::View(_) => unreachable!("a table was made"),
        };
        let id = self.add_table(r, table);
        let share = r.tables[id].share.clone();
        let shown = share.fields.iter().filter(|f| !f.is_field_for_functional_index());
        let field_count = shown.count();
        if field_count < fields.len() {
            return Err(r.thd.my_error(ER_WRONG_VALUE_COUNT_ON_ROW, &[1.into()]));
        }
        if share.found_next_number_field.is_some() {
            r.lex.binlog_stmt_flags |= UNSAFE_CREATE_SELECT_AUTOINC;
        }
        let table_fields = &share.fields[field_count - fields.len()..];
        if let Some(field) = table_fields
            .iter()
            .find(|f| f.is_gcol() && !f.is_field_for_functional_index())
        {
            let args = [(&field.field_name).into(), (&share.table_name).into()];
            return Err(r.thd.my_error(ER_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN, &args));
        }
        let columns: Vec<u16> = table_fields[..fields.len()].iter().map(|f| f.field_index).collect();
        lock_tables(r)?;
        statement_log::write_create_select(r.thd, &mut r.tables[id], self.create_info)?;
        r.optimize_expression(unit)?;
        let duplicates = match self.on_duplicate {
            OnDuplicate::ReplaceDup => Duplicates::Replace,
            _ => Duplicates::Error,
        };
        let table = &mut r.tables[id];
        columns.iter().for_each(|&c| table.write_set.set(c.into()));
        let mut target = InsertTarget::new(id, table, CopyInfo::insert(columns, true, duplicates));
        target.autoinc_value_of_last_inserted_row = Some(0);
        target.start_create(r.thd, table, r.lex.ignore)?;
        insert_query(r, target, None, false)
    }

    /// The new table takes part in the statement from now on: it is locked with the others and closed with them.
    fn add_table(&self, r: &mut Resolver, table: Box<Table>) -> TableId {
        let id = r.lex.add_table_ref(TableRef {
            db: self.name.db.as_bytes().into(),
            table_name: self.name.table_name.as_bytes().into(),
            alias: self.name.table_name.as_bytes().into(),
            lock_type: ThrLockType::Write,
            query_block: r.lex.current_query_block,
            ..Default::default()
        });
        r.lex.query_tables.push(id);
        r.tables.tables.resize_with(id.0 as usize + 1, || None);
        r.tables.tables[id.0 as usize] = Some(table);
        id
    }

    /// `Query_result_create::drop_open_table`
    fn drop_table(&self, thd: &mut Thd) {
        let how = DropTables {
            if_exists: true,
            drop_temporary: self.create_info.is_temporary(),
            drop_database: false,
        };
        let is_atomic = self.create_info.hton().flags() & HTON_SUPPORTS_ATOMIC_DDL != 0;
        if !self.create_info.is_temporary() {
            tdc_remove_table(&self.name.db, &self.name.table_name);
        }
        if self.create_info.is_temporary() || !is_atomic {
            let _ = sql_table::mysql_rm_table_no_locks(thd, std::slice::from_ref(self.name), how);
        }
    }
}

/// A column of a temporary table for an item, as the constructors of `Field_…` get it.
fn tmp_column(r: &Resolver, item: ItemId, field_type: FieldType, length: u32, decimals: u8) -> CreateField {
    let base = &r.items[item].base;
    let name = String::from_utf8_lossy(base.item_name.as_bytes()).into_owned();
    let mut column = CreateField::init_for_tmp_table(
        field_type,
        length,
        decimals.into(),
        base.nullable,
        base.unsigned_flag,
        0,
        &name,
    );
    column.charset = base.collation.collation;
    column.geom_type = r.items.geometry_type(item);
    column
}

/// `Item::make_string_field`
fn make_string_field(r: &Resolver, item: ItemId) -> CreateField {
    let base = &r.items[item].base;
    let mbmaxlen = base.collation.collation.mbmaxlen;
    let length = match &r.items[item].kind {
        ItemKind::Sum(sum) => sum.imp.string_field_length(base).unwrap_or(base.max_length),
        _ => base.max_length,
    };
    let is_type_holder = matches!(r.items[item].kind, ItemKind::TypeHolder(..));
    match base.data_type {
        FieldType::Json => tmp_column(r, item, FieldType::Json, length, 0),
        FieldType::Geometry => tmp_column(r, item, FieldType::Geometry, length, 0),
        _ if length / mbmaxlen > CONVERT_IF_BIGGER_TO_BLOB => blob_of_length(r, item, length),
        FieldType::String if is_type_holder => tmp_column(r, item, FieldType::String, length / mbmaxlen, 0),
        _ => tmp_column(r, item, FieldType::Varchar, length / mbmaxlen, 0),
    }
}

/// `Field_new_decimal::create_from_item`
fn decimal_from_item(r: &Resolver, item: ItemId) -> CreateField {
    let base = &r.items[item].base;
    let mut dec = base.decimals;
    let intg = base.decimal_precision() - u32::from(dec);
    let mut length = base.max_char_length();
    if dec > 0 {
        dec = dec.min(DECIMAL_MAX_SCALE);
        let required = my_decimal_precision_to_length(intg + u32::from(dec), dec, base.unsigned_flag);
        if required > length {
            dec = dec.saturating_sub((required - length).min(255) as u8);
        } else {
            length = required;
        }
    }
    let precision = my_decimal_length_to_precision(length, dec.into(), base.unsigned_flag).min(DECIMAL_MAX_PRECISION);
    let length = my_decimal_precision_to_length(precision, dec, base.unsigned_flag);
    tmp_column(r, item, FieldType::Newdecimal, length, dec)
}

/// `Item::tmp_table_field_from_field_type`
fn from_field_type(r: &Resolver, item: ItemId, fixed_length: bool) -> CreateField {
    let base = &r.items[item].base;
    let (length, decimals) = (base.max_length, base.decimals);
    match base.data_type {
        FieldType::Decimal | FieldType::Newdecimal => decimal_from_item(r, item),
        t @ (FieldType::Tiny
        | FieldType::Short
        | FieldType::Long
        | FieldType::Longlong
        | FieldType::Int24
        | FieldType::Float
        | FieldType::Double) => tmp_column(r, item, t, length, decimals),
        FieldType::Date | FieldType::Newdate => tmp_column(r, item, FieldType::Newdate, 10, 0),
        FieldType::Time => with_fraction(r, item, FieldType::Time2, 10),
        FieldType::Timestamp => with_fraction(r, item, FieldType::Timestamp2, 19),
        FieldType::Datetime => with_fraction(r, item, FieldType::Datetime2, 19),
        FieldType::Year => tmp_column(r, item, FieldType::Year, 4, 0),
        FieldType::Bit => tmp_column(r, item, FieldType::Bit, length, 0),
        FieldType::String | FieldType::Null if fixed_length && length <= CONVERT_IF_BIGGER_TO_BLOB => tmp_column(
            r,
            item,
            FieldType::String,
            length / base.collation.collation.mbmaxlen,
            0,
        ),
        FieldType::Vector => tmp_column(r, item, FieldType::Vector, length, 0),
        FieldType::TinyBlob | FieldType::MediumBlob | FieldType::LongBlob | FieldType::Blob => {
            if matches!(r.items[item].kind, ItemKind::TypeHolder(..)) {
                return blob_of_length(r, item, length);
            }
            tmp_column(r, item, FieldType::LongBlob, length, 0)
        }
        FieldType::Geometry | FieldType::Json => tmp_column(r, item, base.data_type, length, 0),
        _ => make_string_field(r, item),
    }
}

fn blob_of_length(r: &Resolver, item: ItemId, length: u32) -> CreateField {
    let blob = match length {
        0..=0xff => FieldType::TinyBlob,
        0x100..=0xffff => FieldType::Blob,
        0x1_0000..=0xff_ffff => FieldType::MediumBlob,
        _ => FieldType::LongBlob,
    };
    tmp_column(r, item, blob, length, 0)
}

fn with_fraction(r: &Resolver, item: ItemId, field_type: FieldType, width: u32) -> CreateField {
    let decimals = r.items[item].base.decimals.min(6);
    let length = width + if decimals > 0 { 1 + u32::from(decimals) } else { 0 };
    let mut column = tmp_column(r, item, field_type, length, decimals);
    column.decimals = decimals.into();
    column
}

/// `Item_func::tmp_table_field`
fn from_func(r: &Resolver, item: ItemId) -> CreateField {
    let base = &r.items[item].base;
    if matches!(&r.items[item].kind, ItemKind::Func(f) if f.imp.keeps_data_type()) {
        return from_field_type(r, item, false);
    }
    match r.items[item].result_type() {
        ItemResult::Int if base.data_type == FieldType::Year => tmp_column(r, item, FieldType::Year, 4, 0),
        ItemResult::Int if base.max_length > MY_INT32_NUM_DECIMAL_DIGITS => {
            tmp_column(r, item, FieldType::Longlong, base.max_length, 0)
        }
        ItemResult::Int => tmp_column(r, item, FieldType::Long, base.max_length, 0),
        ItemResult::Real => {
            let is_float = base.data_type == FieldType::Float;
            let t = if is_float { FieldType::Float } else { FieldType::Double };
            tmp_column(r, item, t, base.max_char_length(), base.decimals)
        }
        ItemResult::Decimal => decimal_from_item(r, item),
        _ => make_string_field(r, item),
    }
}

fn double(r: &Resolver, item: ItemId) -> CreateField {
    let base = &r.items[item].base;
    let mut column = tmp_column(r, item, FieldType::Double, base.max_length, base.decimals);
    column.is_unsigned = false;
    column
}

/// `create_tmp_field_from_item`
fn from_item(r: &Resolver, item: ItemId) -> CreateField {
    let base = &r.items[item].base;
    match r.items[item].result_type() {
        ItemResult::Real if base.data_type == FieldType::Float => {
            let mut column = tmp_column(r, item, FieldType::Float, base.max_length, base.decimals);
            column.is_unsigned = false;
            column
        }
        ItemResult::Real => double(r, item),
        ItemResult::Int if base.data_type == FieldType::Bit => from_field_type(r, item, true),
        ItemResult::Int if base.max_length >= MY_INT32_NUM_DECIMAL_DIGITS - 1 => {
            tmp_column(r, item, FieldType::Longlong, base.max_length, 0)
        }
        ItemResult::Int => tmp_column(r, item, FieldType::Long, base.max_length, 0),
        ItemResult::Decimal => decimal_from_item(r, item),
        _ if base.is_temporal() || matches!(base.data_type, FieldType::Geometry | FieldType::Json) => {
            from_field_type(r, item, true)
        }
        _ => make_string_field(r, item),
    }
}

/// `Item_sum::create_tmp_field`
fn from_sum(r: &Resolver, item: ItemId) -> CreateField {
    match r.items[item].result_type() {
        ItemResult::Real => double(r, item),
        ItemResult::Int => tmp_column(r, item, FieldType::Longlong, r.items[item].base.max_length, 0),
        ItemResult::Decimal => decimal_from_item(r, item),
        _ => make_string_field(r, item),
    }
}

/// `create_tmp_field_from_field`
fn from_field(thd: &mut Thd, field: &Field, name: &str, nullable: bool) -> Result<CreateField, Reported> {
    const KEPT: u32 = NOT_NULL_FLAG
        | BLOB_FLAG
        | UNSIGNED_FLAG
        | ZEROFILL_FLAG
        | BINARY_FLAG
        | ENUM_FLAG
        | SET_FLAG
        | NOT_SECONDARY_FLAG
        | NO_DEFAULT_VALUE_FLAG;
    let mut column = CreateField::from_field(thd, field, None)?;
    column.field_name = name.to_owned();
    column.flags &= KEPT;
    column.auto_flags = 0;
    column.gcol_info = None;
    column.field = None;
    if column.hidden == HiddenType::HiddenUser {
        column.hidden = HiddenType::Visible;
    }
    if nullable {
        column.flags &= !NOT_NULL_FLAG;
    }
    Ok(column)
}

/// `generate_create_field`: the column that a new table gets for an item of the query.
fn generate_create_field(r: &mut Resolver, item: ItemId) -> Result<CreateField, Reported> {
    let real = r.items.real_item(item);
    let base = r.items[item].base.clone();
    let name = String::from_utf8_lossy(base.item_name.as_bytes()).into_owned();
    let mut of_column = None;
    let mut no_default = !base.nullable && base.data_type == FieldType::Geometry;
    let is_direct = matches!(r.items[item].kind, ItemKind::Field(_));
    let strict = r.thd.is_strict_mode();
    let mut column = match &r.items[real].kind {
        ItemKind::Field(f) => {
            let table = &r.tables[f.table.expect("it is resolved")];
            let field = &table.share.fields[f.field_index as usize];
            let is_null_added = base.nullable && !(field.is_nullable() || table.nullable);
            if is_direct {
                of_column = Some((table.share.clone(), f.field_index));
            }
            if is_null_added && r.lex[f.table.unwrap()].nullable
                || !is_null_added && field.field_type() != FieldType::Bit
            {
                // `table->is_nullable()` is what the resolver knows of it.
                let share = table.share.clone();
                from_field(r.thd, &share.fields[f.field_index as usize], &name, base.nullable)?
            } else {
                from_item(r, item)
            }
        }
        ItemKind::TriggerField { field_index, .. } => {
            let frame = SpFrame::of(r.thd).expect("a trigger runs");
            let (share, _) = frame.trigger.as_ref().expect("a trigger runs");
            of_column = Some((share.clone(), *field_index));
            from_field(r.thd, &share.fields[*field_index as usize], &name, base.nullable)?
        }
        ItemKind::Func(_) if !is_direct && r.items[item].result_type() == ItemResult::String => {
            from_field_type(r, item, false)
        }
        ItemKind::Func(_) => from_func(r, item),
        ItemKind::Sum(s) if s.window.is_none() => {
            let of = s.args.first().copied();
            let hybrid = matches!(s.functype, Sumfunctype::Min | Sumfunctype::Max);
            let argument = of.filter(|_| hybrid);
            let field = argument.filter(|&a| matches!(r.items[a].kind, ItemKind::Field(_)));
            if let Some(field) = field.and_then(|a| r.items.field_of(a)).cloned() {
                from_field(r.thd, &field, &name, true)?
            } else if argument.is_some_and(|a| r.items[a].base.is_temporal() && base.data_type != FieldType::Year) {
                from_field_type(r, item, false)
            } else {
                from_sum(r, item)
            }
        }
        ItemKind::TypeHolder(..) => match base.data_type {
            FieldType::Null => make_string_field(r, item),
            _ => from_field_type(r, item, false),
        },
        _ => from_item(r, item),
    };
    column.interval = column.interval.or_else(|| r.items.typelib(item).cloned());
    let is_date = column.sql_type.is_temporal_with_date();
    if of_column.is_none() {
        no_default |= strict && !base.nullable && is_date;
    } else {
        no_default = false;
    }
    let default_val_expr = column.default_val_expr.take();
    let place = FieldPlace::default();
    let Some(mut field) = column.make_field(place) else {
        return Err(r.not_supported("a column of this type"));
    };
    field.flags |= column.flags;
    if no_default {
        field.flags |= NO_DEFAULT_VALUE_FLAG;
    }
    if base.nullable {
        field.flags &= !NOT_NULL_FLAG;
    }
    field.comment = column.comment.clone();
    let origin = of_column.as_ref().map(|(share, i)| {
        let field = &share.fields[*i as usize];
        (field, &share.default_values)
    });
    let mut new = CreateField::from_field(r.thd, &field, origin)?;
    new.field = None;
    new.has_charset = true;
    if default_val_expr.is_some() {
        new.auto_flags |= GENERATED_FROM_EXPRESSION;
        (new.constant_default, new.default_val_expr) = (None, default_val_expr);
    }
    if let Some((share, i)) = &of_column {
        new.is_explicit_collation = is_explicit_collation(r.thd, share, &share.fields[*i as usize])?;
    }
    Ok(new)
}

fn is_explicit_collation(thd: &mut Thd, share: &TableShare, field: &Field) -> Result<bool, Reported> {
    if share.db.is_empty() || share.tmp_table != TmpTableType::NoTmpTable {
        return Ok(false);
    }
    let def = DictionaryClient::acquire_table(thd, &share.db, &share.table_name)?;
    let column = def.as_ref().and_then(|t| t.get_column(&field.field_name));
    Ok(column.is_some_and(|c| c.is_explicit_collation))
}
