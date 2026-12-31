// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_data_change.h, sql/sql_data_change.cc.

//! What a statement that changes rows writes, and how many it has.

use handler::{Bitmap, FieldType, HaResult, Record, Table, TableShare};
use item::{EvalContext, ItemId, TableId};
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
                return Err(cx
                    .thd
                    .my_error(errors::ER_NOT_SUPPORTED_YET, &["defaults that are expressions".into()]));
            }
            cx.thd.check_error()?;
        }
        update_generated_write_fields(cx.thd, &mut cx.tables[id], None)
    }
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
        ..
    } = table;
    if share.vfields == 0 {
        return Ok(());
    }
    let Some(generators) = generators else {
        return Err(thd.my_error(errors::ER_NOT_SUPPORTED_YET, &["generated columns".into()]));
    };
    generators.update_generated_columns(thd, &mut record[0], columns.unwrap_or(write_set), false)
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
