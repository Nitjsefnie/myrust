// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc, sql/item_func.h.

//! Functions that read or change what belongs to the session: user and system variables, the last insert id, locks, SLEEP and BENCHMARK.

use crate::*;
use binlog_event::statement_events::{self, UserVarEvent};
use handler::{Field, FieldType, ItemResult};
use session::set_var::{SysVarType, SystemVariableRef};
use session::{Reported, Severity, Slot, Thd, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info};

/// `user_var_entry`: the value of `@a`, in the type it was assigned in.
#[derive(Clone, Debug)]
pub struct UserVar {
    pub name: Box<[u8]>,
    pub value: CachedValue,
    /// `m_type`: Int, Real, Decimal or String; a variable that is NULL keeps it.
    pub result_type: ItemResult,
    pub unsigned_flag: bool,
    pub collation: DTCollation,
}

/// `THD::user_vars`. A name is the same in upper and lower case.
#[derive(Default)]
pub struct UserVars(HashMap<Box<[u8]>, UserVar>);

impl Slot for UserVars {}

impl UserVars {
    fn key(name: &[u8]) -> Box<[u8]> {
        let mut weights = Vec::new();
        system_charset_info.append_weights(name, &mut weights);
        weights.into()
    }

    pub fn get(&self, name: &[u8]) -> Option<&UserVar> {
        self.0.get(&UserVars::key(name))
    }

    pub fn iter(&self) -> impl Iterator<Item = &UserVar> {
        self.0.values()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// `user_var_entry::create`: makes the variable, NULL at first, if there is none of the name.
fn create_user_var<'a>(thd: &'a mut Thd, name: &[u8], cs: &'static CharsetInfo) -> Result<&'a mut UserVar, Reported> {
    const NAME_CHAR_LEN: usize = 64;
    let key = UserVars::key(name);
    // `check_column_name`: a new one does not end in a space.
    let is_wrong = name.is_empty() || name.last() == Some(&b' ') || system_charset_info.numchars(name) > NAME_CHAR_LEN;
    if is_wrong && !thd.slot::<UserVars>().0.contains_key(&key) {
        return Err(thd.my_error(errors::ER_ILLEGAL_USER_VAR, &[name.into()]));
    }
    let vars = &mut thd.slot::<UserVars>().0;
    Ok(vars.entry(key).or_insert_with(|| UserVar {
        name: name.into(),
        value: CachedValue::Null,
        result_type: ItemResult::String,
        unsigned_flag: false,
        collation: DTCollation::new(cs, Derivation::Implicit),
    }))
}

/// `Item_user_var_as_out_param::fix_fields`: a variable that LOAD DATA fills is text in the character set of the file.
pub fn resolve_out_param(thd: &mut Thd, name: &[u8], cs: &'static CharsetInfo) -> Result<(), Reported> {
    create_user_var(thd, name, cs)?.result_type = ItemResult::String;
    Ok(())
}

/// `user_var_entry::val_…`: a string is read as an integer or a decimal without a warning.
struct UserVarValue(CachedValue, bool);

impl UserVarValue {
    /// `None`: there is no such variable, or it is NULL.
    fn read(cx: &mut EvalContext, name: &[u8]) -> Option<UserVarValue> {
        let var = cx.thd.slot::<UserVars>().get(name)?;
        (!matches!(var.value, CachedValue::Null)).then(|| UserVarValue(var.value.clone(), var.unsigned_flag))
    }

    fn int(&self, cx: &mut EvalContext) -> i64 {
        match &self.0 {
            // `as` cuts what does not fit.
            CachedValue::Real(v) => *v as i64,
            CachedValue::Int(v) => *v,
            CachedValue::Decimal(v) => cx.decimal_to_int(v, false),
            CachedValue::String(s) => cx.string_to_int(s, false, -1),
            _ => unreachable!("a variable has one of four types"),
        }
    }
    fn real(&self, cx: &mut EvalContext) -> f64 {
        match &self.0 {
            CachedValue::Real(v) => *v,
            CachedValue::Int(v) => int_as_double(*v, self.1),
            CachedValue::Decimal(v) => mysys::my_decimal::my_decimal2double(v),
            CachedValue::String(s) => cx.string_to_double(s, true),
            _ => unreachable!("a variable has one of four types"),
        }
    }
    fn decimal(&self, cx: &mut EvalContext) -> MyDecimal {
        match &self.0 {
            CachedValue::Real(v) => cx.double_to_decimal(*v),
            CachedValue::Int(v) => cx.int_to_decimal(*v, self.1),
            CachedValue::Decimal(v) => *v,
            CachedValue::String(s) => cx.func_string_to_decimal(s),
            _ => unreachable!("a variable has one of four types"),
        }
    }
}

/// `user_var_entry::val_str`
fn user_var_text(cx: &mut EvalContext, name: &[u8], decimals: u8, out: &mut SqlString) -> Option<()> {
    let var = cx.thd.slot::<UserVars>().get(name)?;
    let cs = var.collation.collation;
    match &var.value {
        CachedValue::Real(v) => out.set_real(*v, decimals as u32, cs),
        CachedValue::Int(v) => out.set_int(*v, var.unsigned_flag, cs),
        CachedValue::Decimal(v) => {
            let v = *v;
            let mask = mysys::decimal::E_DEC_FATAL_ERROR;
            strings::str_set_decimal(cx.thd, mask, &v, out, cs, decimals.into());
        }
        CachedValue::String(s) => out.copy_from(s.as_bytes(), cs),
        _ => return None,
    }
    Some(())
}

/// Reads the variable in the types that are asked for, whatever it was resolved as.
macro_rules! user_var_values {
    ($before:ident) => {
        fn val_int(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
            self.$before(cx, args)?;
            Ok(UserVarValue::read(cx, &self.name).map(|v| v.int(cx)))
        }
        fn val_real(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
            self.$before(cx, args)?;
            Ok(UserVarValue::read(cx, &self.name).map(|v| v.real(cx)))
        }
        fn val_decimal(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
            self.$before(cx, args)?;
            Ok(UserVarValue::read(cx, &self.name).map(|v| v.decimal(cx)))
        }
        // Dates and times are read from these.
        fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
            self.val_int(cx, me, args)
        }
        fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
            self.val_real(cx, me, args)
        }
        fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
            self.val_decimal(cx, me, args)
        }
        fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
            self.val_str(cx, me, args, out)
        }
    };
}

/// `name.eq(name)`
pub fn is_same_variable(a: &[u8], b: &[u8]) -> bool {
    UserVars::key(a) == UserVars::key(b)
}

/// `Item_func_set_user_var`: `@a := x`
#[derive(Clone)]
pub struct ItemFuncSetUserVar {
    pub name: Box<[u8]>,
}

impl ItemFuncSetUserVar {
    pub fn new(name: &[u8]) -> ItemFuncSetUserVar {
        ItemFuncSetUserVar { name: name.into() }
    }

    pub fn is_of(&self, name: &[u8]) -> bool {
        is_same_variable(&self.name, name)
    }

    /// `check`: evaluates the argument in the type of the result. `SET` stores all values once it has all of them.
    pub fn check(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<UserVarUpdate, Reported> {
        let arg = args[0];
        let from = &cx.items[arg];
        let result_type = type_to_result(type_for_variable(from.base.data_type));
        let mut collation = cx.default_charset();
        let value = match result_type {
            ItemResult::Real => cx.val_real(arg)?.map(CachedValue::Real),
            ItemResult::Int => cx.val_int(arg)?.map(CachedValue::Int),
            ItemResult::Decimal => cx.val_decimal(arg)?.map(CachedValue::Decimal),
            _ => {
                let mut value = SqlString::default();
                let some = cx.val_str(arg, &mut value)?;
                collation = value.charset();
                some.map(|()| CachedValue::String(value))
            }
        };
        cx.thd.check_error()?;
        Ok(UserVarUpdate {
            name: self.name.clone(),
            value,
            result_type,
            unsigned_flag: result_type == ItemResult::Int && from.base.unsigned_flag,
            collation,
            is_null_literal: matches!(from.kind, ItemKind::Null),
        })
    }

    fn assign(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<(), Reported> {
        self.check(cx, args)?.update(cx.thd)
    }
}

/// `get_var_with_binlog`: the log tells the variable before the text of the statement that reads it.
fn log_user_var(thd: &mut Thd, name: &[u8]) {
    use binlog::session_log;
    if !session_log::may_need_user_vars(thd) {
        return;
    }
    let var = thd.slot::<UserVars>().get(name);
    let value = var.and_then(|var| {
        let (type_, val) = match &var.value {
            CachedValue::String(text) => (0, text.as_bytes().to_vec()),
            CachedValue::Real(number) => (1, number.to_le_bytes().to_vec()),
            CachedValue::Int(number) => (2, number.to_le_bytes().to_vec()),
            CachedValue::Decimal(number) => {
                let (precision, scale) = (number.intg + number.frac, number.frac);
                let size = mysys::decimal::decimal_bin_size(precision, scale);
                let mut val = vec![0; 2 + size as usize];
                (val[0], val[1]) = (precision as u8, scale as u8);
                mysys::decimal::decimal2bin(number, &mut val[2..], precision, scale);
                (4, val)
            }
            _ => return None,
        };
        Some(statement_events::UserVarValue {
            type_,
            charset_number: var.collation.collation.number,
            val,
            unsigned: var.unsigned_flag,
        })
    });
    let name = name.to_vec();
    session_log::note_user_var(thd, UserVarEvent { name, value });
}

/// `User_var_log_event::do_apply_event`: a variable as the log of the source tells it
pub fn set_user_var_from_log(thd: &mut Thd, event: &UserVarEvent) -> Result<(), Reported> {
    let cs = |number: u32| strings::find_by_id(number).unwrap_or(strings::my_charset_bin);
    let eight = |bytes: &[u8]| bytes.first_chunk().copied().unwrap_or_default();
    let collation = event
        .value
        .as_ref()
        .map_or(strings::my_charset_bin, |v| cs(v.charset_number));
    let var = create_user_var(thd, &event.name, collation)?;
    let Some(value) = &event.value else {
        var.value = CachedValue::Null;
        return Ok(());
    };
    var.unsigned_flag = value.unsigned;
    var.collation = DTCollation::new(collation, Derivation::Implicit);
    (var.result_type, var.value) = match value.type_ {
        1 => (
            ItemResult::Real,
            CachedValue::Real(f64::from_le_bytes(eight(&value.val))),
        ),
        2 => (ItemResult::Int, CachedValue::Int(i64::from_le_bytes(eight(&value.val)))),
        4 => {
            let (precision, scale) = match value.val[..] {
                [precision, scale, ..] => (precision, scale),
                _ => (1, 0),
            };
            let mut decimal = mysys::MyDecimal::default();
            let digits = value.val.get(2..).unwrap_or_default();
            mysys::decimal::bin2decimal(digits, &mut decimal, precision.into(), scale.into(), false);
            (ItemResult::Decimal, CachedValue::Decimal(decimal))
        }
        _ => {
            let text = SqlString::from_vec(value.val.clone(), collation);
            (ItemResult::String, CachedValue::String(text))
        }
    };
    Ok(())
}

/// `Item_func_set_user_var::save_result`: what a variable is to become.
#[derive(Debug)]
pub struct UserVarUpdate {
    name: Box<[u8]>,
    value: Option<CachedValue>,
    result_type: ItemResult,
    unsigned_flag: bool,
    collation: &'static CharsetInfo,
    is_null_literal: bool,
}

impl UserVarUpdate {
    /// `update`, `update_hash`
    pub fn update(self, thd: &mut Thd) -> Result<(), Reported> {
        let var = create_user_var(thd, &self.name, self.collation)?;
        match self.value {
            Some(value) => {
                var.value = value;
                var.result_type = self.result_type;
                var.collation = DTCollation::new(self.collation, Derivation::Implicit);
                var.unsigned_flag = self.unsigned_flag;
            }
            None => {
                var.value = CachedValue::Null;
                if !self.is_null_literal {
                    var.result_type = self.result_type;
                }
            }
        }
        Ok(())
    }
}

/// `Item::type_for_variable`
fn type_for_variable(data_type: FieldType) -> FieldType {
    use FieldType::*;
    match data_type {
        Bool | Tiny | Short | Int24 | Long | Longlong | Bit | Year => Longlong,
        Decimal | Newdecimal => Newdecimal,
        Float | Double => Double,
        Invalid | TypedArray => Invalid,
        _ => Varchar,
    }
}

impl FuncImpl for ItemFuncSetUserVar {
    fn func_name(&self) -> &'static str {
        "set_user_var"
    }
    fn functype(&self) -> Functype {
        Functype::Suservar
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        let connection = cx.default_charset();
        let arg = &cx.items[args[0]];
        me.nullable = arg.base.nullable;
        let from = arg.base.collation;
        let is_number = from.derivation == Derivation::Numeric;
        let cs = if is_number { connection } else { from.collation };
        me.collation = DTCollation::new(cs, Derivation::Implicit);
        match type_for_variable(arg.base.data_type) {
            FieldType::Longlong => {
                me.set_data_type_longlong();
                me.unsigned_flag = arg.base.unsigned_flag;
                me.max_length = arg.base.max_length;
            }
            FieldType::Newdecimal => {
                let precision = arg.decimal_precision().min(crate::DECIMAL_MAX_PRECISION);
                me.set_data_type_decimal(precision, arg.base.decimals);
            }
            FieldType::Double => me.set_data_type_double(),
            _ => me.set_data_type_string_32(arg.base.max_char_length()),
        }
        create_user_var(cx.thd, &self.name, cs)?;
        Ok(())
    }
    user_var_values!(assign);
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        self.assign(cx, args)?;
        Ok(user_var_text(cx, &self.name, me.decimals, out))
    }
    /// `save_in_field`: assigns once, and stores what the variable holds then.
    fn to_store(
        &self,
        cx: &mut EvalContext,
        me: &ItemBase,
        args: &[ItemId],
        to: &Field,
        buf: &mut SqlString,
    ) -> Result<Option<ToStore>, Reported> {
        self.assign(cx, args)?;
        let result_type = type_to_result(me.data_type);
        let is_text = match result_type {
            ItemResult::String => true,
            ItemResult::Real => to.result_type() == ItemResult::String,
            _ => false,
        };
        if is_text {
            let some = user_var_text(cx, &self.name, me.decimals, buf);
            return Ok(Some(
                some.map_or(ToStore::Null, |()| ToStore::Str(me.collation.collation)),
            ));
        }
        let Some(value) = UserVarValue::read(cx, &self.name) else {
            return Ok(Some(match result_type {
                ItemResult::Int => ToStore::Null,
                _ => ToStore::PlainNull,
            }));
        };
        Ok(Some(match result_type {
            ItemResult::Real => ToStore::Real(value.real(cx)),
            ItemResult::Decimal => ToStore::Decimal(value.decimal(cx)),
            _ => ToStore::Int(value.int(cx), me.unsigned_flag),
        }))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(@");
        p.bytes(&self.name);
        p.text(":=");
        p.item(args[0]);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncSetUserVar>();
        other.is_some_and(|o| self.is_of(&o.name))
    }
}

/// `Item_func_get_user_var`: `@a`
#[derive(Clone)]
pub struct ItemFuncGetUserVar {
    pub name: Box<[u8]>,
    /// The statement assigns the variable, too: it differs from row to row.
    is_assigned: bool,
    /// There is such a variable.
    is_known: bool,
}

impl ItemFuncGetUserVar {
    pub fn new(name: &[u8]) -> ItemFuncGetUserVar {
        ItemFuncGetUserVar {
            name: name.into(),
            is_assigned: false,
            is_known: false,
        }
    }

    fn nothing(&self, _cx: &mut EvalContext, _args: &[ItemId]) -> Result<(), Reported> {
        Ok(())
    }
}

impl FuncImpl for ItemFuncGetUserVar {
    fn func_name(&self) -> &'static str {
        "get_user_var"
    }
    fn functype(&self) -> Functype {
        Functype::Guservar
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn charset_for_protocol(&self) -> Option<&'static CharsetInfo> {
        (!self.is_known).then_some(my_charset_bin)
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn used_tables(&self, _items: &Items, _me: &ItemBase, _args: &[ItemId], _gathered: TableMap) -> TableMap {
        if self.is_assigned {
            RAND_TABLE_BIT
        } else {
            INNER_TABLE_BIT
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        self.is_assigned = cx.names.assigns_variable(&self.name);
        self.is_known = false;
        log_user_var(cx.thd, &self.name);
        // What is not known yet takes its type from its place: `propagate_type`.
        if let Some(var) = cx.thd.slot::<UserVars>().get(&self.name) {
            self.is_known = true;
            let collation = var.collation;
            match var.result_type {
                ItemResult::Real => me.set_data_type_double(),
                ItemResult::Int => {
                    me.set_data_type_longlong();
                    me.unsigned_flag = var.unsigned_flag;
                }
                ItemResult::Decimal => me.set_data_type_decimal(crate::DECIMAL_MAX_PRECISION, DECIMAL_MAX_SCALE as u8),
                _ => {
                    me.collation = collation;
                    me.set_data_type_string_32(MAX_BLOB_WIDTH - 1);
                }
            }
            me.collation = collation;
        }
        me.collation.derivation = Derivation::Implicit;
        Ok(())
    }
    fn propagate_type(&mut self, me: &mut ItemBase, to: TypeProperties) -> bool {
        use FieldType::*;
        let mut text = |chars: u32| {
            me.collation = to.collation;
            me.set_data_type_string_32(chars);
        };
        match to.data_type {
            Tiny | Short | Int24 | Long | Longlong => {
                me.set_data_type_longlong();
                me.unsigned_flag = to.unsigned_flag;
            }
            Bit => {
                me.set_data_type_longlong();
                me.unsigned_flag = true;
            }
            Year => me.set_data_type_longlong(),
            Newdecimal | Decimal => me.set_data_type_decimal(crate::DECIMAL_MAX_PRECISION, DECIMAL_MAX_SCALE as u8),
            Float | Double => me.set_data_type_double(),
            Varchar | VarString | String | Enum | Set | Null => text(65535 / to.collation.collation.mbmaxlen),
            Datetime | Datetime2 | Timestamp | Timestamp2 => text(26),
            Date | Newdate => text(10),
            Time | Time2 => text(15),
            _ => text(MAX_BLOB_WIDTH),
        }
        me.collation.derivation = Derivation::Implicit;
        true
    }
    user_var_values!(nothing);
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(()) = user_var_text(cx, &self.name, me.decimals, out) else {
            return Ok(None);
        };
        let cs = me.collation.collation;
        if !strings::my_charset_same(out.charset(), cs) {
            let mut converted = Buf::new();
            if converted.copy_converted(out.as_bytes(), out.charset(), cs) != 0 {
                let printable = strings::convert_to_printable(32, out.as_bytes(), out.charset(), 6);
                let args = [cs.csname.into(), (&printable).into()];
                return Err(cx.thd.my_error(errors::ER_INVALID_CHARACTER_STRING, &args));
            }
            out.copy_from(converted.as_bytes(), cs);
        }
        Ok(Some(()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, _args: &[ItemId]) {
        p.text("(@");
        p.identifier(&self.name);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncGetUserVar>();
        other.is_some_and(|o| o.name == self.name)
    }
}

/// `Item_func_get_system_var`: `@@a`. All of a statement sees one value.
#[derive(Clone)]
pub struct ItemFuncGetSystemVar {
    pub var: SystemVariableRef,
    /// The value, and the statement it was read in (`used_query_id`).
    cached: RefCell<Option<(u64, CachedValue)>>,
}

impl ItemFuncGetSystemVar {
    pub fn new(var: SystemVariableRef) -> ItemFuncGetSystemVar {
        ItemFuncGetSystemVar {
            var,
            cached: RefCell::new(None),
        }
    }

    fn read(&self, thd: &mut Thd) -> CachedValue {
        if let Some((query, value)) = &*self.cached.borrow()
            && *query == thd.query_id
        {
            return value.clone();
        }
        // They tell of the statement before, whose conditions are gone (`DA_KEEP_COUNTS`).
        let saved = thd.da().saved_counts;
        let value = match self.var.var.name {
            "warning_count" => Value::Uint(saved.iter().sum()),
            "error_count" => Value::Uint(saved[Severity::Error as usize]),
            _ => self.var.read(thd),
        };
        let value = match value {
            Value::Null => CachedValue::Null,
            Value::Bool(v) => CachedValue::Int(v as i64),
            Value::Int(v) => CachedValue::Int(v),
            Value::Uint(v) => CachedValue::Int(v as i64),
            Value::Double(v) => CachedValue::Real(v),
            Value::Str(s) => CachedValue::String(SqlString::from_bytes(&s, system_charset_info)),
        };
        *self.cached.borrow_mut() = Some((thd.query_id, value.clone()));
        value
    }
}

impl FuncImpl for ItemFuncGetSystemVar {
    fn func_name(&self) -> &'static str {
        "get_system_var"
    }
    fn functype(&self) -> Functype {
        Functype::Gsysvar
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn resolve_type(
        &mut self,
        _cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        match self.var.sql_type() {
            SysVarType::Uint => {
                me.set_data_type_longlong();
                me.unsigned_flag = true;
            }
            SysVarType::Int => me.set_data_type_longlong(),
            SysVarType::Bool => {
                me.set_data_type_longlong();
                me.max_length = 1;
            }
            SysVarType::Double => {
                me.set_data_type_double();
                me.decimals = 6;
                me.max_length = me.float_length(6);
            }
            SysVarType::Text => {
                me.collation = DTCollation::new(system_charset_info, Derivation::Sysconst);
                me.set_data_type_string_32(65535 / system_charset_info.mbmaxlen);
            }
        }
        Ok(())
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, _args: &[ItemId]) -> Val<i64> {
        Ok(match self.read(cx.thd) {
            CachedValue::Real(v) => Some(v as i64),
            CachedValue::String(s) if s.is_empty() => None,
            CachedValue::String(s) => Some(cx.string_to_int(&s, true, me.unsigned_flag as i32)),
            v => return v.to_int(cx, me),
        })
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, _args: &[ItemId]) -> Val<f64> {
        Ok(match self.read(cx.thd) {
            CachedValue::String(s) if s.is_empty() => None,
            v => v.to_real(cx, me),
        })
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        Ok(self.val_real(cx, me, args)?.map(|v| cx.double_to_decimal(v)))
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let value = self.read(cx.thd);
        if let CachedValue::Real(v) = value {
            out.set_real(v, me.decimals as u32, me.collation.collation);
            return Ok(Some(()));
        }
        Ok(value.write(cx, me, out))
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        self.val_int(cx, me, args)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        self.val_real(cx, me, args)
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        self.val_str(cx, me, args, out)
    }
    fn cleanup(&self) {
        *self.cached.borrow_mut() = None;
    }
    fn print(&self, p: &mut Printer, me: &ItemBase, _args: &[ItemId]) {
        p.bytes(me.item_name.as_bytes());
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncGetSystemVar>();
        other.is_some_and(|o| o.var == self.var)
    }
}

/// Integer functions without arguments that ask the session: name, pseudo tables, whether it has no sign and may be NULL, and the value.
macro_rules! session_func {
    ($($(#[$doc:meta])* $type:ident $name:literal $tables:ident $unsigned:literal |$thd:ident| $value:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $type;

        impl FuncImpl for $type {
            fn func_name(&self) -> &'static str {
                $name
            }
            fn base(&self) -> Base {
                Base::Int
            }
            fn init(&mut self, me: &mut ItemBase) {
                me.unsigned_flag = $unsigned;
            }
            crate::func_boilerplate!();
            fn initial_pseudo_tables(&self) -> TableMap {
                $tables
            }
            fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<i64> {
                let $thd = &mut *cx.thd;
                Ok(Some($value))
            }
        }
    )*};
}

/// Its arguments decide.
const NO_TABLES: TableMap = 0;

session_func! {
    ItemFuncConnectionId "connection_id" INNER_TABLE_BIT true |thd| {
        thd.thread_specific_used = true;
        thd.variables.pseudo_thread_id as i64
    };
    ItemFuncRowCount "row_count" NO_TABLES false |thd| thd.row_count_func;
    ItemFuncFoundRows "found_rows" NO_TABLES false |thd| thd.previous_found_rows as i64;
    ItemFuncUuidShort "uuid_short" RAND_TABLE_BIT true |_thd| uuid_short();
}

/// `uuid_short_init`: the number of the server and the time it started, then counted up.
fn uuid_short() -> i64 {
    static UUID_VALUE: AtomicU64 = AtomicU64::new(0);
    if UUID_VALUE.load(Relaxed) == 0 {
        let server_id =
            session::system_variables::find_definition("server_id").map_or(0, |v| v.stored_global_value().as_u64());
        let first = (server_id << 56).wrapping_add((session::my_micro_time() / 1_000_000) << 24);
        let _ = UUID_VALUE.compare_exchange(0, first, Relaxed, Relaxed);
    }
    UUID_VALUE.fetch_add(1, Relaxed) as i64
}

/// `LAST_INSERT_ID()`, `LAST_INSERT_ID(a)`
#[derive(Clone)]
pub struct ItemFuncLastInsertId;

impl FuncImpl for ItemFuncLastInsertId {
    fn func_name(&self) -> &'static str {
        "last_insert_id"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Longlong)?;
        me.unsigned_flag = true;
        if args.is_empty() {
            binlog::session_log::note_last_insert_id(cx.thd);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(&arg) = args.first() else {
            return Ok(Some(cx.thd.first_successful_insert_id_in_prev_stmt as i64));
        };
        let value = cx.val_int(arg)?;
        cx.thd.first_successful_insert_id_in_prev_stmt = value.unwrap_or(0) as u64;
        cx.thd.arg_of_last_insert_id_function = true;
        Ok(value)
    }
}

/// `BENCHMARK(count, a)`
#[derive(Clone)]
pub struct ItemFuncBenchmark;

impl FuncImpl for ItemFuncBenchmark {
    fn func_name(&self) -> &'static str {
        "benchmark"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Longlong)?;
        cx.param_type_is_default(&args[1..], FieldType::Varchar)?;
        me.max_length = 1;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(count) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        if count < 0 && !cx.items[args[0]].base.unsigned_flag {
            let count = count.to_string();
            let args = ["count".into(), count.as_str().into(), "benchmark".into()];
            cx.warn_checked(errors::ER_WRONG_VALUE_FOR_TYPE, &args)?;
            return Ok(None);
        }
        let mut text = Buf::new();
        for _ in 0..count as u64 {
            if cx.thd.shared.killed() != session::KilledState::NotKilled {
                break;
            }
            match cx.items[args[1]].result_type() {
                ItemResult::Real => drop(cx.val_real(args[1])?),
                ItemResult::Int => drop(cx.val_int(args[1])?),
                ItemResult::String => drop(cx.val_str(args[1], &mut text)?),
                ItemResult::Decimal if cx.val_decimal(args[1])?.is_none() => break,
                _ => {}
            }
            cx.thd.check_error()?;
        }
        Ok(Some(0))
    }
}

/// `SLEEP(seconds)`: 0, or 1 when it was interrupted.
#[derive(Clone)]
pub struct ItemFuncSleep;

impl FuncImpl for ItemFuncSleep {
    fn func_name(&self) -> &'static str {
        "sleep"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let seconds = cx.val_real(args[0])?.filter(|s| *s >= 0.0);
        let Some(seconds) = seconds else {
            let args = ["sleep.".into()];
            if !cx.thd.is_ignore && cx.thd.is_strict_mode() {
                return Err(cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &args));
            }
            cx.warn_checked(errors::ER_WRONG_ARGUMENTS, &args)?;
            return Ok(Some(0));
        };
        if seconds < 0.00001 {
            return Ok(Some(0));
        }
        // More than a century is for ever.
        let duration = Duration::from_secs_f64(seconds.min(4e9));
        let is_killed = cx.thd.sleep_unless_killed(session::stages::stage_user_sleep, duration);
        Ok(Some(is_killed.into()))
    }
}

/// `GET_LOCK`, `RELEASE_LOCK`, `RELEASE_ALL_LOCKS`, `IS_FREE_LOCK`, `IS_USED_LOCK`
#[derive(Clone)]
pub struct ItemFuncUserLock(pub &'static str);

/// `check_and_convert_ull_name`: at most 64 characters, in lower case.
fn check_and_convert_ull_name(thd: &mut Thd, name: Option<&SqlString>) -> Result<Vec<u8>, Reported> {
    const NAME_CHAR_LEN: usize = 64;
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        let shown = if name.is_some() { "" } else { "NULL" };
        return Err(thd.my_error(errors::ER_USER_LOCK_WRONG_NAME, &[shown.into()]));
    };
    let cs = system_charset_info;
    let mut converted = SqlString::default();
    let lost = converted.copy_converted(name.as_bytes(), name.charset(), cs);
    let shown = session::sql_time::ErrConvString::from_bytes(name.as_bytes(), name.charset());
    if lost != 0 || cs.validate_string(converted.as_bytes()).is_some() {
        return Err(thd.my_error(errors::ER_USER_LOCK_WRONG_NAME, &[shown.as_bytes().into()]));
    }
    if converted.numchars() > NAME_CHAR_LEN {
        let args = [shown.as_bytes().into(), (NAME_CHAR_LEN as u32).into()];
        return Err(thd.my_error(errors::ER_USER_LOCK_OVERLONG_NAME, &args));
    }
    let mut name = converted.into_vec();
    cs.casedn_str(&mut name);
    Ok(name)
}

impl FuncImpl for ItemFuncUserLock {
    fn func_name(&self) -> &'static str {
        self.0
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn is_non_const_over_literals(&self) -> bool {
        true
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if let [name, rest @ ..] = &*args {
            cx.param_type_is_default(&[*name], FieldType::Varchar)?;
            cx.param_type_is_default(rest, FieldType::Longlong)?;
            me.nullable = true;
        }
        if matches!(self.0, "release_all_locks" | "is_used_lock") {
            me.unsigned_flag = true;
        } else {
            me.max_length = 1;
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(&arg) = args.first() else {
            return Ok(Some(cx.thd.slot::<UserLocks>().release_all()));
        };
        let mut name = Buf::new();
        let some = cx.val_str(arg, &mut name)?.is_some();
        let timeout = match args.get(1) {
            Some(&timeout) => cx.val_int(timeout)?.unwrap_or(0) as u64,
            None => 0,
        };
        // What the source got cannot be had here again.
        if self.0 == "get_lock" && cx.thd.is_slave_thread() {
            return Ok(Some(1));
        }
        let name = check_and_convert_ull_name(cx.thd, some.then_some(&*name))?;
        let owner = |name: &[u8]| user_lock_owner(name).map(i64::from);
        Ok(match self.0 {
            "get_lock" => Some(get_user_lock(cx.thd, name, timeout.min(i32::MAX as u64) as u32)?),
            "release_lock" => release_user_lock(cx.thd, &name),
            "is_free_lock" => Some(owner(&name).is_none() as i64),
            _ => owner(&name),
        })
    }
}
