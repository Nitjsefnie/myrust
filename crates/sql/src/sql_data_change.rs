// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_data_change.h, sql/sql_data_change.cc.

//! What a statement that changes rows writes, and how many it has.

use handler::{Bitmap, FieldType, HaResult, Record, Table, TableShare};
use item::{EvalContext, ItemId, Items, TableId};
use query::{AccessPath, AccessPathKind, Executor, Lex, QueryResult, Resolver};
use session::query_options::OPTION_SAFE_UPDATES;
use session::{Reported, Thd};

/// `enum_duplicates`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Duplicates {
    #[default]
    Error,
    Replace,
    Update,
}

/// `COPY_INFO::operation_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationType {
    Insert,
    Update,
}

/// `COPY_INFO::Statistics`
#[derive(Clone, Copy, Debug, Default)]
pub struct Statistics {
    pub records: u64,
    pub deleted: u64,
    pub updated: u64,
    pub copied: u64,
    pub touched: u64,
}

/// `COPY_INFO`
#[derive(Debug)]
pub struct CopyInfo {
    pub optype: OperationType,
    pub stats: Statistics,
    /// The columns that the statement gives values, by their number in the table, and for UPDATE the values.
    pub changed_columns: Vec<u16>,
    pub update_values: Vec<ItemId>,
    /// `m_manage_defaults`: columns without a value get the current time or the expression that is their default.
    manage_defaults: bool,
    pub handle_duplicates: Duplicates,
    function_default_columns: Bitmap,
}

impl CopyInfo {
    /// For INSERT, whose values come with each row.
    pub fn insert(changed_columns: Vec<u16>, manage_defaults: bool, handle_duplicates: Duplicates) -> CopyInfo {
        CopyInfo {
            optype: OperationType::Insert,
            stats: Statistics::default(),
            changed_columns,
            update_values: Vec::new(),
            manage_defaults,
            handle_duplicates,
            function_default_columns: Bitmap::default(),
        }
    }

    /// For UPDATE and ON DUPLICATE KEY UPDATE.
    pub fn update(changed_columns: Vec<u16>, update_values: Vec<ItemId>) -> CopyInfo {
        CopyInfo {
            optype: OperationType::Update,
            update_values,
            ..CopyInfo::insert(changed_columns, true, Duplicates::Error)
        }
    }

    /// `get_function_default_columns`
    fn get_function_default_columns(&mut self, table: &mut Table) {
        let share = table.share.clone();
        self.function_default_columns = Bitmap::new(share.fields.len() as u32);
        if !self.manage_defaults {
            return;
        }
        for field in &share.fields {
            let index = field.field_index.into();
            match self.optype {
                OperationType::Insert if field.has_insert_default_datetime_value_expression() => {
                    self.function_default_columns.set(index);
                }
                OperationType::Update if field.has_update_default_datetime_value_expression() => {
                    self.function_default_columns.set(index);
                }
                OperationType::Insert if field.has_insert_default_general_value_expression() => {
                    self.function_default_columns.set(index);
                    if let Some(default) = &field.default_val_expr {
                        table.read_set.union(&default.base_columns);
                    }
                }
                _ => {}
            }
        }
        for &column in &self.changed_columns {
            self.function_default_columns.clear(column.into());
        }
    }

    /// `add_function_default_columns`: they are written, too.
    pub fn add_function_default_columns(&mut self, table: &mut Table) {
        self.get_function_default_columns(table);
        table.write_set.union(&self.function_default_columns);
    }

    /// The same for another set of columns.
    pub fn add_function_default_columns_to(&self, columns: &mut Bitmap) {
        columns.union(&self.function_default_columns);
    }

    /// `function_defaults_apply`
    pub fn has_function_defaults(&self) -> bool {
        !self.function_default_columns.is_empty()
    }

    /// `function_defaults_apply_on_columns`
    pub fn function_defaults_apply_on_columns(&self, columns: &Bitmap) -> bool {
        self.function_default_columns.overlaps(columns)
    }

    /// `set_function_defaults`: the current time, or the value of the expression, into the columns that have such a default.
    pub fn set_function_defaults(&self, cx: &mut EvalContext, id: TableId) -> Result<(), Reported> {
        if self.function_default_columns.is_empty() {
            return Ok(());
        }
        let share = cx.tables[id].share.clone();
        for column in self.function_default_columns.iter() {
            let field = &share.fields[column as usize];
            let table = &mut cx.tables[id];
            if self.optype == OperationType::Update || field.has_insert_default_datetime_value_expression() {
                field.store_now(cx.thd, &mut table.record[0]);
            } else {
                store_default(cx.thd, table, column as u16)?;
            }
            cx.thd.check_error()?;
        }
        update_generated_write_fields(cx.thd, &mut cx.tables[id], None)
    }
}

/// The default of the column that is an expression.
pub fn store_default(thd: &mut Thd, table: &mut Table, column: u16) -> Result<(), Reported> {
    let Table { generators, record, .. } = table;
    let generators = generators.as_mut().expect("the table has such a default");
    generators.store_default(thd, &mut record[0], column)
}

/// `invoke_table_check_constraints`: `false`: the row breaks one, which IGNORE has made a warning of.
pub fn check_constraints(thd: &mut Thd, table: &mut Table, is_update: bool) -> Result<bool, Reported> {
    let Table {
        generators,
        record,
        write_set,
        ..
    } = table;
    let Some(generators) = generators else { return Ok(true) };
    let changed = is_update.then_some(&*write_set);
    let kept = generators.check_constraints(thd, &mut record[0], changed);
    if kept.is_err() {
        thd.check_error()?;
    }
    Ok(kept.is_ok())
}

/// `update_generated_write_fields`: the generated columns among `columns`, those that are written if none are given.
pub fn update_generated_write_fields(
    thd: &mut Thd,
    table: &mut Table,
    columns: Option<&Bitmap>,
) -> Result<(), Reported> {
    let Table {
        generators,
        record,
        write_set,
        share,
        fields_set_during_insert,
        ..
    } = table;
    if share.vfields == 0 {
        return Ok(());
    }
    let Some(generators) = generators else {
        return Err(thd.my_error(errors::ER_NOT_SUPPORTED_YET, &["generated columns".into()]));
    };
    let columns = columns.unwrap_or(write_set);
    generators.update_generated_columns(thd, &mut record[0], columns, false)?;
    if let Some(set) = fields_set_during_insert {
        for field in share.fields.iter().filter(|f| f.is_gcol()) {
            let index = field.field_index.into();
            if columns.is_set(index) {
                set.set(index);
            }
        }
    }
    Ok(())
}

/// `records_are_comparable`
pub fn records_are_comparable(table: &Table) -> bool {
    table.state.cached_table_flags & handler::HA_PARTIAL_COLUMN_READ == 0 || table.write_set.is_subset(&table.read_set)
}

/// `blob_fields + varchar_fields == 0`: two rows of the table are equal when their bytes are.
pub fn is_fixed_length(share: &TableShare) -> bool {
    share.blob_fields == 0 && !share.fields.iter().any(|f| f.real_type() == FieldType::Varchar)
}

/// `compare_records`: whether the row in `record[0]` is another than that in `record[1]`.
pub fn compare_records(table: &Table, fixed_length: bool) -> bool {
    let [new, old]: &[Record; 2] = &table.record;
    let share = &table.share;
    let differs = |i: u32| {
        let field = &share.fields[i as usize];
        field.is_nullable() && field.is_null(new) != field.is_null(old) || field.cmp_binary(new, old, u32::MAX).is_ne()
    };
    if table.state.cached_table_flags & handler::HA_PARTIAL_COLUMN_READ != 0 {
        // What the engine has not read cannot be compared.
        return table.write_set.iter().any(differs);
    }
    if fixed_length {
        return new.buf != old.buf;
    }
    let null_bytes = share.null_bytes as usize;
    new.buf[..null_bytes] != old.buf[..null_bytes] || table.write_set.iter().any(differs)
}

/// Reports an error of the engine and gives it back as the statement's; `Ok` where IGNORE has made a warning of it.
pub fn print_error(thd: &mut Thd, table: &mut Table, result: HaResult<()>) -> Result<(), Reported> {
    if let Err(error) = result {
        let _ = table.print_error(thd, error);
        thd.check_error()?;
    }
    Ok(())
}

/// The plan of a statement on one table, taken apart: UPDATE and DELETE test and count the rows themselves.
pub struct SingleTablePlan {
    pub condition: Option<ItemId>,
    pub limit: u64,
    pub is_sorted: bool,
}

/// Leaves of the plan what reads the table.
pub fn take_plan_apart(lex: &mut Lex) -> SingleTablePlan {
    let unit = lex.unit.expect("the statement has a query");
    let mut path = lex[unit].root_access_path.take().expect("it was optimized");
    let mut plan = SingleTablePlan {
        condition: None,
        limit: u64::MAX,
        is_sorted: false,
    };
    if let AccessPathKind::LimitOffset { child, limit, .. } = path.kind {
        plan.limit = limit;
        path = *child;
    }
    if let AccessPathKind::Filter { child, condition } = path.kind {
        plan.condition = Some(condition);
        path = *child;
    }
    plan.is_sorted = matches!(path.kind, AccessPathKind::Sort { .. });
    lex[unit].root_access_path = Some(path);
    plan
}

/// `CheckSqlSafeUpdate`: with `sql_safe_updates` a table that is changed is not read as a whole.
pub fn check_sql_safe_update(r: &mut Resolver) -> Result<(), Reported> {
    fn is_full_scan(lex: &Lex, path: &AccessPath) -> bool {
        match &path.kind {
            AccessPathKind::TableScan { table } | AccessPathKind::IndexScan { table, .. } => lex[*table].updating,
            AccessPathKind::NestedLoopJoin { outer, inner, .. } | AccessPathKind::HashJoin { outer, inner, .. } => {
                is_full_scan(lex, outer) || is_full_scan(lex, inner)
            }
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Sort { child, .. } => is_full_scan(lex, child),
            _ => false,
        }
    }
    let unit = r.lex.unit.expect("the statement has a query");
    let block = r.lex[unit].query_blocks[0];
    let path = r.lex[unit].root_access_path.as_ref().expect("it was optimized");
    let is_safe = r.thd.variables.option_bits & OPTION_SAFE_UPDATES != 0;
    if !is_safe || r.lex[block].has_limit() || !is_full_scan(r.lex, path) {
        return Ok(());
    }
    // `get_first_condition_message`
    let first = r.thd.da().conditions.first();
    let first = first.map_or(Vec::new(), |c| c.message_text.to_vec());
    let args = [(&first).into()];
    Err(r.thd.my_error(errors::ER_UPDATE_WITHOUT_KEY_IN_SAFE_MODE, &args))
}

/// The rows of a query on one table before any of them is changed: their positions.
struct RowPositions<'a> {
    table: TableId,
    plan: &'a SingleTablePlan,
    positions: Vec<Vec<u8>>,
}

impl QueryResult for RowPositions<'_> {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, _: &[ItemId]) -> Result<(), Reported> {
        if !holds(cx, self.table, self.plan.condition)? {
            return Ok(());
        }
        if !self.plan.is_sorted {
            cx.tables[self.table].position();
        }
        self.positions.push(cx.tables[self.table].position.clone());
        Ok(())
    }
    fn is_done(&self) -> bool {
        self.positions.len() as u64 >= self.plan.limit
    }
    fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
}

/// Whether the row read is one that is to be changed. One that was read without its lock is read again, with it.
pub fn holds(cx: &mut EvalContext, table: TableId, condition: Option<ItemId>) -> Result<bool, Reported> {
    let Some(condition) = condition else {
        return Ok(!cx.tables[table].file.was_semi_consistent_read());
    };
    let holds = cx.val_int(condition)?.unwrap_or(0) != 0;
    cx.thd.check_error()?;
    if !holds {
        cx.tables[table].file.unlock_row();
    }
    Ok(holds && !cx.tables[table].file.was_semi_consistent_read())
}

/// Runs the query of the statement and gives `row` each row of the table that it finds. With `buffered` it finds all of them first.
pub fn for_each_row(
    r: &mut Resolver,
    table: TableId,
    plan: &SingleTablePlan,
    buffered: bool,
    row: &mut dyn FnMut(&mut EvalContext) -> Result<(), Reported>,
) -> Result<(), Reported> {
    struct Rows<'a> {
        table: TableId,
        plan: &'a SingleTablePlan,
        count: u64,
        row: &'a mut dyn FnMut(&mut EvalContext) -> Result<(), Reported>,
    }
    impl QueryResult for Rows<'_> {
        fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
            Ok(())
        }
        fn send_data(&mut self, cx: &mut EvalContext, _: &[ItemId]) -> Result<(), Reported> {
            if holds(cx, self.table, self.plan.condition)? {
                self.count += 1;
                (self.row)(cx)?;
            }
            Ok(())
        }
        fn is_done(&self) -> bool {
            self.count >= self.plan.limit
        }
        fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
            Ok(())
        }
    }
    if plan.limit == 0 {
        return Ok(());
    }
    if !buffered {
        let mut rows = Rows {
            table,
            plan,
            count: 0,
            row,
        };
        return Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut rows);
    }
    r.tables[table].prepare_for_position();
    let mut found = RowPositions {
        table,
        plan,
        positions: Vec::new(),
    };
    Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut found)?;
    let executor = Executor::new(r.lex);
    let cx = &mut EvalContext {
        thd: r.thd,
        items: r.items,
        tables: r.tables,
        services: &executor,
    };
    let done = rows_at(cx, table, &found.positions, &mut |cx, _| row(cx));
    crate::sql_insert::end_scans(cx.tables);
    done
}

/// Reads the rows at these positions one after the other, and gives the number of each with it (`SortFileIndirectIterator`).
pub fn rows_at(
    cx: &mut EvalContext,
    table: TableId,
    positions: &[Vec<u8>],
    row: &mut dyn FnMut(&mut EvalContext, usize) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let started = cx.tables[table].ha_rnd_init(cx.thd, false);
    started.map_err(|error| cx.tables[table].print_error(cx.thd, error))?;
    cx.thd.da().current_row_for_condition = 1;
    for (i, position) in positions.iter().enumerate() {
        cx.thd.check_killed()?;
        match cx.tables[table].ha_rnd_pos(cx.thd, 0, position) {
            Ok(()) => {}
            Err(errors::HaError::RECORD_DELETED | errors::HaError::KEY_NOT_FOUND) => continue,
            Err(error) => return Err(cx.tables[table].print_error(cx.thd, error)),
        }
        row(cx, i)?;
        cx.thd.da().current_row_for_condition += 1;
    }
    let _ = cx.tables[table].ha_rnd_end();
    Ok(())
}

/// `check_option` of the view that a statement writes through, with the view that the error names
#[derive(Clone)]
pub struct CheckOption {
    cond: ItemId,
    view: (Box<[u8]>, Box<[u8]>),
    ignore: bool,
}

impl CheckOption {
    /// Of a view for which `prepare_check_option` was called
    pub fn of(r: &Resolver, view: TableId) -> Option<CheckOption> {
        let cond = r.lex[view].check_option?;
        let top = &r.lex[r.lex.top_table(view)];
        Some(CheckOption {
            cond,
            view: (top.db.clone(), top.table_name.clone()),
            ignore: r.lex.ignore,
        })
    }
}

/// `view_check_option`: `false`: the view would not show the row, which IGNORE leaves out.
pub fn view_check_option(cx: &mut EvalContext, option: Option<&CheckOption>) -> Result<bool, Reported> {
    let Some(option) = option else { return Ok(true) };
    if cx.val_int(option.cond)?.unwrap_or(0) != 0 {
        return Ok(true);
    }
    let (db, name) = &option.view;
    let error = cx
        .thd
        .my_error(errors::ER_VIEW_CHECK_FAILED, &[(&db[..]).into(), (&name[..]).into()]);
    if option.ignore { Ok(false) } else { Err(error) }
}
