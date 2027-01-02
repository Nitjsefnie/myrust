// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc (udf_handler, Item_func_udf_str), sql/sql_udf.cc (udf_hash).

//! Loadable functions: those that parts of the server register under a name of their own.
// shortcut: each gives a text and none comes from a shared library; add the other results with the first function that has one.

use crate::*;
use handler::{FieldType, ItemResult};
use parking_lot::RwLock;
use session::{Reported, Thd};
use strings::{SqlString, my_charset_latin1};

/// What the function gets of an argument (`UDF_ARGS`).
pub struct UdfArg {
    pub type_: ItemResult,
    /// `None`: NULL, or not known yet when the function is initialized.
    pub value: Option<UdfValue>,
    /// That of the value, or the greatest there can be.
    pub length: usize,
}

pub enum UdfValue {
    Text(Vec<u8>),
    Int(i64),
    Real(f64),
}

impl UdfArg {
    pub fn text(&self) -> &[u8] {
        match &self.value {
            Some(UdfValue::Text(text)) => text,
            _ => b"",
        }
    }

    pub fn int(&self) -> Option<i64> {
        match self.value {
            Some(UdfValue::Int(value)) => Some(value),
            _ => None,
        }
    }
}

/// `udf_func`
#[derive(Clone, Copy)]
pub struct UdfFunc {
    pub name: &'static str,
    /// Looks at the arguments when the call is resolved: the message says why it cannot be made.
    pub init: fn(&mut Thd, &[UdfArg]) -> Result<(), &'static str>,
    pub func: fn(&mut Thd, &[UdfArg]) -> Result<String, Reported>,
}

/// `udf_hash`
static UDF_HASH: RwLock<Vec<UdfFunc>> = RwLock::new(Vec::new());

/// `mysql_udf_registration::udf_register`
pub fn register_udf(udf: UdfFunc) {
    UDF_HASH.write().push(udf);
}

pub fn find_udf(name: &[u8]) -> Option<UdfFunc> {
    let all = UDF_HASH.read();
    all.iter()
        .find(|udf| udf.name.as_bytes().eq_ignore_ascii_case(name))
        .copied()
}

pub fn udf_names() -> Vec<&'static str> {
    UDF_HASH.read().iter().map(|udf| udf.name).collect()
}

/// `Item_func_udf_str`
#[derive(Clone)]
pub struct ItemFuncUdfStr(pub UdfFunc);

/// `get_arguments`. `converts`: the function has asked for texts in latin1.
fn argument(cx: &mut EvalContext, arg: ItemId, converts: bool) -> Result<UdfArg, Reported> {
    let type_ = cx.items[arg].result_type();
    let value = match type_ {
        ItemResult::Int => cx.val_int(arg)?.map(UdfValue::Int),
        ItemResult::Real => cx.val_real(arg)?.map(UdfValue::Real),
        _ => {
            let mut text = Buf::new();
            let is_null = cx.val_str(arg, &mut text)?.is_none();
            if !is_null && converts && type_ == ItemResult::String {
                let mut converted = SqlString::default();
                if converted.copy_converted(text.as_bytes(), text.charset(), my_charset_latin1) != 0 {
                    return Err(cx.report_conversion_error(&text, my_charset_latin1));
                }
                text.copy_from(converted.as_bytes(), my_charset_latin1);
            }
            (!is_null).then(|| UdfValue::Text(text.as_bytes().to_vec()))
        }
    };
    let length = match &value {
        Some(UdfValue::Text(text)) => text.len(),
        _ => 0,
    };
    Ok(UdfArg { type_, value, length })
}

impl FuncImpl for ItemFuncUdfStr {
    fn func_name(&self) -> &'static str {
        self.0.name
    }
    fn functype(&self) -> Functype {
        Functype::Udf
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn null_on_null(&self) -> bool {
        false
    }
    fn nullable_in_strict_mode(&self) -> bool {
        false
    }

    /// `udf_handler::fix_fields`, `call_init_func`
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        let length = args.iter().map(|&arg| cx.items[arg].base.max_length).max();
        me.collation.set_collation(my_charset_latin1);
        me.set_data_type_string_32(length.unwrap_or(0));
        me.nullable = false;
        let is_unset = |items: &Items, id| matches!(&items[id].kind, ItemKind::Param(p) if p.data_type_actual() == FieldType::Invalid);
        if args
            .iter()
            .any(|&arg| cx.items.walk(arg, Walk::Postfix, &mut |items, id| is_unset(items, id)))
        {
            // The statement is only prepared.
            return Ok(());
        }
        let mut known = Vec::with_capacity(args.len());
        for &arg in &*args {
            let item = &cx.items[arg];
            let is_known = item.base.const_for_execution() && !item.base.has(PROP_SUBQUERY | PROP_STORED_PROGRAM);
            let is_param = matches!(item.kind, ItemKind::Param(_));
            known.push(match is_known {
                // `Item_param::str_value_ptr` is set after this, so that the text of a parameter is an empty one yet.
                true if is_param && item.result_type() == ItemResult::String => UdfArg {
                    type_: ItemResult::String,
                    value: Some(UdfValue::Text(Vec::new())),
                    length: 0,
                },
                true => argument(&mut cx.eval(), arg, false)?,
                false => UdfArg {
                    type_: item.result_type(),
                    value: None,
                    length: item.base.max_length as usize,
                },
            });
        }
        (self.0.init)(cx.thd, &known).map_err(|why| {
            let values = [self.0.name.into(), why.into()];
            cx.thd.my_error(errors::ER_CANT_INITIALIZE_UDF, &values)
        })
    }

    fn str_op(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let args = args.iter().map(|&arg| argument(cx, arg, true));
        let args = args.collect::<Result<Vec<_>, _>>()?;
        let text = (self.0.func)(cx.thd, &args)?;
        out.copy_from(text.as_bytes(), my_charset_latin1);
        Ok(Some(()))
    }

    /// `Item_udf_func::print`
    fn print(&self, p: &mut Printer, _: &ItemBase, args: &[ItemId]) {
        p.text(self.0.name);
        p.text("(");
        for (i, &arg) in args.iter().enumerate() {
            p.text(if i > 0 { "," } else { "" });
            p.item(arg);
            p.item_name(arg);
        }
        p.text(")");
    }
}
