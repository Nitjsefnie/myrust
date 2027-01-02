// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc (Item_func_sp).

//! The call of a stored function. The program itself belongs to a crate above, which tells how to find and to run one.

use crate::*;
use errors::*;
use handler::{Field, FieldType, Record, TableShare};
use session::{InternalErrorHandler, Reported, SecurityContext, Severity, SqlCondition, Thd};
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};
use strings::my_charset_bin;

/// What a stored function is to an expression.
pub struct FunctionDefinition {
    /// Its value is the only column (`sp_head::create_result_field`).
    pub result: Arc<TableShare>,
    pub is_deterministic: bool,
    /// How many arguments it takes.
    pub param_count: u32,
    pub qname: String,
}

/// `View_error_handler`: the error of something in the query of a view tells only that the view is invalid.
pub struct ViewErrorHandler(SqlCondition);

impl ViewErrorHandler {
    /// `db` and `name` are those of the topmost view.
    pub fn of(thd: &Thd, db: &[u8], name: &[u8]) -> Box<ViewErrorHandler> {
        let text = session::message(ER_VIEW_INVALID, thd.message_language, &[db.into(), name.into()]);
        Box::new(ViewErrorHandler(SqlCondition::new(
            ER_VIEW_INVALID,
            Severity::Error,
            text,
        )))
    }
}

impl InternalErrorHandler for ViewErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if matches!(
            condition.mysql_errno,
            ER_BAD_FIELD_ERROR
                | ER_SP_DOES_NOT_EXIST
                | ER_PROCACCESS_DENIED_ERROR
                | ER_COLUMNACCESS_DENIED_ERROR
                | ER_TABLEACCESS_DENIED_ERROR
                | ER_NO_SUCH_TABLE
        ) {
            *condition = self.0.clone();
        }
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `sp_find_routine`, `sp_head::execute_function`
pub trait StoredFunctions: Sync {
    /// The error is reported if there is none, or if the session may not call it.
    /// `item_name` is what warnings call its value.
    fn find(
        &self,
        thd: &mut Thd,
        db: &[u8],
        name: &[u8],
        item_name: Option<&[u8]>,
    ) -> Result<FunctionDefinition, Reported>;
    /// Leaves its value in `result`.
    fn execute(
        &self,
        cx: &mut EvalContext,
        db: &[u8],
        name: &[u8],
        args: &[ItemId],
        result: (&Field, &RefCell<Record>),
    ) -> Result<(), Reported>;
}

static STORED_FUNCTIONS: OnceLock<&'static dyn StoredFunctions> = OnceLock::new();

/// The crate above says once how stored functions are called.
pub fn set_stored_functions(functions: &'static dyn StoredFunctions) {
    let _ = STORED_FUNCTIONS.set(functions);
}

fn stored_functions() -> &'static dyn StoredFunctions {
    *STORED_FUNCTIONS.get().expect("the server has set it at its start")
}

/// `Item_func_sp`
#[derive(Clone)]
pub struct ItemFuncSp {
    db: Box<[u8]>,
    name: Box<[u8]>,
    /// `m_explicit_name`: the database was written.
    is_explicit: bool,
    /// `sp_result_field`, and the row it lies in.
    result: Option<Arc<TableShare>>,
    row: RefCell<Record>,
    is_deterministic: bool,
    /// `m_name_resolution_ctx->view_error_handler_arg`: the topmost view that it stands in.
    view: Option<(Box<[u8]>, Box<[u8]>)>,
    context: Option<u32>,
    /// `m_name_resolution_ctx->security_ctx`: as whom the view runs it
    security_ctx: Option<Arc<SecurityContext>>,
}

impl ItemFuncSp {
    pub fn new(
        db: &[u8],
        name: &[u8],
        is_explicit: bool,
        view: Option<(Box<[u8]>, Box<[u8]>)>,
        context: Option<u32>,
    ) -> ItemFuncSp {
        ItemFuncSp {
            db: db.into(),
            name: name.into(),
            is_explicit,
            result: None,
            row: RefCell::default(),
            is_deterministic: false,
            view,
            context,
            security_ctx: None,
        }
    }

    /// `func_name`, as messages have it
    pub fn quoted_name(&self) -> String {
        let quoted = |name: &[u8]| format!("`{}`", String::from_utf8_lossy(name).replace('`', "``"));
        match self.is_explicit {
            true => format!("{}.{}", quoted(&self.db), quoted(&self.name)),
            false => quoted(&self.name),
        }
    }

    /// Runs `f` with the error handler of the view.
    fn in_view<R>(&self, cx: &mut Thd, f: impl FnOnce(&mut Thd) -> R) -> R {
        let Some((db, name)) = &self.view else {
            return f(cx);
        };
        cx.push_internal_handler(ViewErrorHandler::of(cx, db, name));
        let result = f(cx);
        cx.pop_internal_handler();
        result
    }

    pub(crate) fn field(&self) -> &Field {
        &self.result.as_ref().expect("the function is resolved").fields[0]
    }

    /// `execute`: `Ok(false)` is NULL.
    fn execute(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<bool, Reported> {
        let field = self.field();
        if let Some((db, name)) = &self.view {
            let handler = ViewErrorHandler::of(cx.thd, db, name);
            cx.thd.push_internal_handler(handler);
        }
        let security_ctx = self.security_ctx.as_deref().cloned();
        let saved = security_ctx.map(|ctx| cx.thd.set_security_ctx(ctx));
        let done = stored_functions().execute(cx, &self.db, &self.name, args, (field, &self.row));
        if let Some(saved) = saved {
            cx.thd.restore_security_ctx(saved);
        }
        if self.view.is_some() {
            cx.thd.pop_internal_handler();
        }
        done?;
        Ok(!field.is_null(&self.row.borrow()))
    }
}

macro_rules! value_of_field {
    ($($name:ident($($arg:ident: $type:ty),*) -> $value:ty = |$field:ident, $thd:ident, $row:ident| $read:expr;)*) => {$(
        fn $name(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId], $($arg: $type),*) -> Val<$value> {
            if !self.execute(cx, args)? {
                return Ok(None);
            }
            let ($field, $thd, $row) = (self.field(), &mut *cx.thd, &*self.row.borrow());
            $read
        }
    )*};
}

impl FuncImpl for ItemFuncSp {
    fn func_name(&self) -> &'static str {
        "stored function"
    }
    fn functype(&self) -> Functype {
        Functype::FuncSp
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn init(&mut self, me: &mut ItemBase) {
        me.accum_properties |= PROP_STORED_PROGRAM;
        me.nullable = true;
    }
    fn initial_pseudo_tables(&self) -> TableMap {
        match self.is_deterministic {
            true => INNER_TABLE_BIT,
            false => RAND_TABLE_BIT,
        }
    }

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let item_name = me.item_name.name.as_deref();
        self.security_ctx = self.context.and_then(|context| cx.names.security_ctx(context));
        let definition = self.in_view(cx.thd, |thd| {
            thd.with_security_ctx(self.security_ctx.as_deref(), |thd| {
                stored_functions().find(thd, &self.db, &self.name, item_name)
            })
        })?;
        if args.len() as u32 != definition.param_count {
            let count = args.len() as u32;
            let args = [
                "FUNCTION".into(),
                (&definition.qname).into(),
                definition.param_count.into(),
                count.into(),
            ];
            return Err(cx.thd.my_error(ER_SP_WRONG_NO_OF_ARGS, &args));
        }
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        let field = &definition.result.fields[0];
        me.set_field_properties(field);
        me.nullable = true;
        me.used_tables |= match definition.is_deterministic {
            true => INNER_TABLE_BIT,
            false => RAND_TABLE_BIT,
        };
        self.is_deterministic = definition.is_deterministic;
        *self.row.get_mut() = definition.result.new_record();
        self.result = Some(definition.result);
        Ok(())
    }

    value_of_field! {
        val_int() -> i64 = |field, thd, row| field.val_int(thd, row).map(Some);
        val_real() -> f64 = |field, thd, row| field.val_real(thd, row).map(Some);
        val_decimal() -> MyDecimal = |field, thd, row| field.val_decimal(thd, row).map(Some);
        val_date(flags: u32) -> DateVal = |field, thd, row| field.val_date(thd, row, flags);
        val_datetime(flags: u32) -> DatetimeVal = |field, thd, row| field.val_datetime(thd, row, flags);
        val_time() -> TimeVal = |field, thd, row| field.val_time(thd, row);
    }
    fn val_str(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if !self.execute(cx, args)? {
            return Ok(None);
        }
        self.field().val_str_into(cx.thd, &self.row.borrow(), out)?;
        Ok(Some(()))
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _: &ItemBase,
        args: &[ItemId],
        buf: &'b mut SqlString,
    ) -> Val<json::JsonWrapper<'b>> {
        if !self.execute(cx, args)? {
            return Ok(None);
        }
        let (field, row) = (self.field(), &*self.row.borrow());
        field.val_json(cx.thd, row)?;
        buf.copy_from(field.blob_data(row), my_charset_bin);
        Ok(Some(json::parse_binary(buf.as_bytes()).into()))
    }

    fn print(&self, p: &mut Printer, _: &ItemBase, args: &[ItemId]) {
        if self.is_explicit {
            p.identifier(&self.db);
            p.text(".");
        }
        p.identifier(&self.name);
        p.text("(");
        p.args(args);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncSp>();
        other.is_some_and(|other| self.is_deterministic && self.db == other.db && self.name == other.name)
    }
    func_boilerplate!();
}
