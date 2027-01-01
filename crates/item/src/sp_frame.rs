// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sp_rcontext.h (what items read of it), sql/item.cc (Item_sp_variable, Item_case_expr, Item_trigger_field).

//! What expressions see of the stored program that runs: its variables, the values of its CASE, and the rows of a trigger.

use crate::{EvalContext, INNER_TABLE_BIT, ItemId, ItemKind, Items, Place, Saving};
use handler::{Field, Record, TableShare, TypeConversionStatus};
use session::auth_acls::SELECT_ACL;
use session::{CheckFields, Reported, SqlCondition, Thd};
use std::cell::{Ref, RefCell};
use std::rc::Rc;
use std::sync::Arc;

/// `sp_rcontext`, as far as items read it. The session has the one of the innermost program (`Thd::sp_runtime_ctx`).
pub struct SpFrame {
    /// `m_var_table`: each variable is a column.
    pub share: Arc<TableShare>,
    pub variables: RefCell<Record>,
    /// `m_case_expr_holders`: a value with its type.
    pub case_exprs: RefCell<Vec<Option<(crate::ItemBase, crate::CachedValue)>>>,
    /// Of a trigger: its table, and the row after the change and the one before it.
    pub trigger: Option<(Arc<TableShare>, RefCell<[Record; 2]>)>,
    /// `Item_trigger_field::read_only`: the row is written already, or there is none.
    pub new_is_read_only: bool,
    /// The columns of `NEW` that the trigger has set (`TABLE::fields_set_during_insert`).
    pub columns_set: RefCell<Vec<u16>>,
    /// `m_return_value_fld`: the only column of its table.
    pub result: Option<(Arc<TableShare>, RefCell<Record>)>,
    /// `Handler_call_frame::sql_condition`: what each handler that is running was called for.
    pub raised: RefCell<Vec<SqlCondition>>,
}

impl SpFrame {
    /// `thd->sp_runtime_ctx`
    pub fn of(thd: &Thd) -> Option<Rc<SpFrame>> {
        thd.sp_runtime_ctx.clone()?.downcast().ok()
    }

    /// `setup_trigger_fields`: `CREATE TRIGGER` looks for the columns in the table.
    pub fn check_trigger_field(thd: &mut Thd, new_row: bool, name: &[u8]) -> Result<(), Reported> {
        let frame = SpFrame::of(thd);
        let fields = frame.as_ref().and_then(|frame| Some(&frame.trigger.as_ref()?.0.fields));
        match fields {
            Some(fields) if !fields.iter().any(|f| handler_name_is(f, name)) => {
                Err(unknown_trigger_field(thd, new_row, name))
            }
            _ => Ok(()),
        }
    }

    fn running(thd: &Thd) -> Rc<SpFrame> {
        SpFrame::of(thd).expect("only a stored program has variables")
    }

    fn trigger(&self) -> &(Arc<TableShare>, RefCell<[Record; 2]>) {
        self.trigger.as_ref().expect("NEW and OLD are only read in a trigger")
    }

    /// The column that a variable, `NEW.x` or `OLD.x` is, and its row.
    pub(crate) fn column(&self, kind: &ItemKind) -> (&Field, Ref<'_, Record>) {
        match kind {
            ItemKind::SpLocal { offset, .. } => (&self.share.fields[*offset as usize], self.variables.borrow()),
            ItemKind::TriggerField {
                new_row, field_index, ..
            } => {
                let (share, rows) = self.trigger();
                let row = Ref::map(rows.borrow(), |rows| &rows[!new_row as usize]);
                (&share.fields[*field_index as usize], row)
            }
            _ => unreachable!("no column of a stored program"),
        }
    }
}

/// `Item_sp_variable::fix_fields`, `Item_trigger_field::fix_fields`
pub(crate) fn fix_sp_variable(thd: &mut Thd, items: &mut Items, id: ItemId) -> Result<(), Reported> {
    let frame = SpFrame::running(thd);
    let item = &mut items[id];
    match &mut item.kind {
        ItemKind::CaseExpr { id } => {
            let held = frame.case_exprs.borrow();
            let (base, _) = held[*id as usize].as_ref().expect("CASE was evaluated");
            item.base = base.clone();
        }
        ItemKind::TriggerField {
            new_row,
            name,
            field_index,
        } => {
            let fields = &frame.trigger().0.fields;
            let same = |f: &Field| handler_name_is(f, name);
            let Some(place) = fields.iter().position(same) else {
                return Err(unknown_trigger_field(thd, *new_row, name));
            };
            *field_index = place as u16;
            item.base.set_field_properties(&fields[place]);
            check_trigger_column(thd, SELECT_ACL, &frame.trigger().0, &fields[place])?;
        }
        kind => {
            let (field, _) = frame.column(kind);
            item.base.set_field_properties(field);
            item.base.nullable = true;
        }
    }
    item.base.used_tables = INNER_TABLE_BIT;
    item.base.fixed = true;
    Ok(())
}

/// `Item_trigger_field::check_column_privileges`: the definer of a trigger needs them each time that it runs.
pub fn check_trigger_column(thd: &mut Thd, want: u64, table: &TableShare, column: &Field) -> Result<(), Reported> {
    if thd.security_ctx.skip_grants || thd.security_ctx.check_access(want) {
        return Ok(());
    }
    let (db, name) = (table.db.as_bytes(), table.table_name.as_bytes());
    let grant = auth::fill_effective_table_privileges(&thd.security_ctx, db, name);
    auth::check_grant_column(thd, want, grant, (db, name, column.field_name.as_bytes()))
}

fn unknown_trigger_field(thd: &mut Thd, new_row: bool, name: &[u8]) -> Reported {
    let row = if new_row { "NEW" } else { "OLD" };
    thd.my_error(errors::ER_BAD_FIELD_ERROR, &[name.into(), row.into()])
}

fn handler_name_is(field: &Field, name: &[u8]) -> bool {
    strings::my_charset_utf8mb3_general_ci.strcasecmp(field.field_name.as_bytes(), name) == 0
}

impl EvalContext<'_> {
    /// `Item_trigger_field::set_value`: `SET NEW.x = ...`. The value may read the row that it goes into.
    pub fn set_trigger_field(
        &mut self,
        item: ItemId,
        field: &Field,
        rows: &RefCell<[Record; 2]>,
    ) -> Result<(), Reported> {
        if let Some(frame) = SpFrame::of(self.thd) {
            frame.columns_set.borrow_mut().push(field.field_index);
        }
        // The row is taken as a cell of its own once the value is known.
        let mut value = crate::Buf::new();
        let to_store = self.value_to_save(item, field, &mut value);
        let check = std::mem::replace(&mut self.thd.check_for_truncated_fields, CheckFields::ErrorForNull);
        let strict = self.thd.strict_error_handler;
        self.thd.strict_error_handler = self.thd.is_strict_mode() && !self.thd.is_ignore;
        if let Ok(to_store) = to_store {
            let _ = to_store.store(self.thd, field, &mut rows.borrow_mut()[0], &value, Saving::default());
        }
        self.thd.strict_error_handler = strict;
        self.thd.check_for_truncated_fields = check;
        self.thd.check_error()
    }

    /// `sp_eval_expr`: stores the value of an expression in a variable, or in the value of a function. In strict mode a value that does not
    /// fit is an error, and the field is NULL then.
    pub fn sp_eval_expr(&mut self, item: ItemId, field: &Field, row: &RefCell<Record>) -> Result<(), Reported> {
        let check = std::mem::replace(&mut self.thd.check_for_truncated_fields, CheckFields::ErrorForNull);
        let unsafe_rollback = std::mem::take(&mut self.thd.cannot_safely_rollback_stmt);
        let strict = self.thd.strict_error_handler;
        self.thd.strict_error_handler = self.thd.is_strict_mode() && !self.thd.is_ignore;
        let _: TypeConversionStatus = self.save_in_field(item, field, Place::Cell(row), Saving::default());
        self.thd.strict_error_handler = strict;
        self.thd.check_for_truncated_fields = check;
        self.thd.cannot_safely_rollback_stmt = unsafe_rollback;
        let result = self.thd.check_error();
        if result.is_err() {
            field.set_null(self.thd, &mut row.borrow_mut());
        }
        result
    }
}
