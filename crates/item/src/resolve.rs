// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc, sql/item_func.cc.

//! Resolving items: `fix_fields`, the types of parameters, the common type and collation of several items.

use crate::*;
use handler::{FieldKind, FieldType, ItemResult};
use session::{Reported, STACK_MIN_SIZE};
use std::sync::Arc;
use strings::*;

pub const MY_COLL_ALLOW_SUPERSET_CONV: u32 = 1;
pub const MY_COLL_ALLOW_COERCIBLE_CONV: u32 = 2;
pub const MY_COLL_ALLOW_NONE: u32 = 4;
pub const MY_COLL_ALLOW_NUMERIC_CONV: u32 = 8;
pub const MY_COLL_FOR_STRING_RESULT: u32 =
    MY_COLL_ALLOW_SUPERSET_CONV | MY_COLL_ALLOW_NONE | MY_COLL_ALLOW_COERCIBLE_CONV | MY_COLL_ALLOW_NUMERIC_CONV;
pub const MY_COLL_FOR_COMPARISON: u32 = MY_COLL_ALLOW_SUPERSET_CONV | MY_COLL_ALLOW_COERCIBLE_CONV;

/// `Type_properties`: what `propagate_type` gives to a parameter.
#[derive(Clone, Copy, Debug)]
pub struct TypeProperties {
    pub data_type: FieldType,
    pub unsigned_flag: bool,
    pub collation: DTCollation,
}

impl From<&ItemBase> for TypeProperties {
    fn from(item: &ItemBase) -> TypeProperties {
        TypeProperties {
            data_type: item.data_type,
            unsigned_flag: item.unsigned_flag,
            collation: item.collation,
        }
    }
}

impl Item {
    pub fn result_type(&self) -> ItemResult {
        match &self.kind {
            ItemKind::Func(f) => f.imp.result_type(&self.base),
            ItemKind::Row(_) => ItemResult::Row,
            _ => self.base.result_type(),
        }
    }

    /// `numeric_context_result_type`
    pub fn numeric_context_result_type(&self) -> ItemResult {
        if matches!(self.kind, ItemKind::HexBin(_)) {
            return ItemResult::Int;
        }
        numeric_context_result_type(self.base.data_type, self.result_type(), self.base.decimals)
    }

    /// `decimal_precision`
    pub fn decimal_precision(&self) -> u32 {
        if matches!(self.kind, ItemKind::HexBin(_)) {
            let largest = u64::MAX.checked_shr(64 - 8 * self.base.max_length.min(8)).unwrap_or(0);
            return largest.checked_ilog10().map_or(1, |d| d + 1);
        }
        if let ItemKind::Literal(l) = &self.kind
            && let CachedValue::Decimal(value) = &l.value
        {
            return value.precision();
        }
        self.base.decimal_precision()
    }

    /// `Field_new_decimal::create_from_item`: the length and the decimals of a column for its values.
    pub fn decimal_column_size(&self) -> (u32, u8) {
        let base = &self.base;
        // MySQL counts the digits before the point in one byte: with many decimals it goes around.
        let intg = (self.decimal_precision() as u8).wrapping_sub(base.decimals);
        let length = base.max_char_length();
        let dec = base.decimals.min(DECIMAL_MAX_SCALE as u8);
        if dec == 0 {
            return (length, 0);
        }
        let required = mysys::my_decimal::my_decimal_precision_to_length(
            u32::from(intg) + u32::from(dec),
            dec,
            base.unsigned_flag,
        );
        match required.saturating_sub(length) {
            0 => (required, dec),
            // Too long: digits behind the point are given up.
            overflow => (length, dec.saturating_sub(overflow.min(255) as u8)),
        }
    }

    pub fn decimal_int_part(&self) -> i32 {
        mysys::my_decimal::my_decimal_int_part(self.decimal_precision(), self.base.decimals as u32)
    }

    /// `basic_const_item`
    pub fn basic_const_item(&self) -> bool {
        matches!(
            self.kind,
            ItemKind::Literal(_) | ItemKind::Null | ItemKind::HexBin(_) | ItemKind::Cache(_)
        )
    }
}

impl ResolveContext<'_> {
    pub fn base(&self, id: ItemId) -> &ItemBase {
        &self.items[id].base
    }

    /// `may_evaluate_const`, while resolving.
    pub fn may_evaluate_const(&self, id: ItemId) -> bool {
        !self.view_context_analysis && self.items[id].base.const_item()
    }

    /// `const_item() && may_eval_const_item()`: a literal is looked at in a view that is being made, too.
    pub fn may_eval_const_item(&self, id: ItemId) -> bool {
        self.may_evaluate_const(id) || self.items[id].basic_const_item() && self.base(id).const_item()
    }

    /// `Item::check_cols`
    pub fn check_cols(&mut self, id: ItemId, cols: u32) -> Result<(), Reported> {
        if self.items.cols(id) == cols {
            return Ok(());
        }
        Err(self.thd.my_error(errors::ER_OPERAND_COLUMNS, &[cols.into()]))
    }

    /// `Item::fix_fields`: resolves the item and what it stands on. The item may be replaced by another.
    pub fn fix_fields(&mut self, id: &mut ItemId) -> Result<(), Reported> {
        if self.items[*id].base.fixed {
            return Ok(());
        }
        match &self.items[*id].kind {
            ItemKind::Field(_) => self.names.resolve_field(self.thd, self.items, self.tables, id),
            ItemKind::Subselect(_) => self.names.resolve_subquery(self.thd, self.items, self.tables, id),
            ItemKind::Func(_) => self.fix_func(id),
            ItemKind::Param(_) => {
                self.fix_param(*id);
                Ok(())
            }
            ItemKind::Row(_) => self.fix_row(*id),
            ItemKind::NameConst { .. } => self.fix_name_const(*id),
            ItemKind::Ref(_) => self.fix_ref(id),
            ItemKind::Cond(_) => self.fix_cond(id),
            ItemKind::Sum(_) => self.fix_sum(id),
            ItemKind::DefaultValue(None) => {
                self.items[*id].base.fixed = true;
                Ok(())
            }
            ItemKind::DefaultValue(Some(_)) => self.fix_default_value(*id),
            ItemKind::InsertValue(_) => self.names.resolve_field(self.thd, self.items, self.tables, id),
            ItemKind::TriggerField { .. } | ItemKind::SpLocal { .. } | ItemKind::CaseExpr { .. } => {
                crate::sp_frame::fix_sp_variable(self.thd, self.items, *id)
            }
            _ => {
                self.items[*id].base.fixed = true;
                Ok(())
            }
        }
    }

    /// `Item_param::fix_fields`: with a value from the last execution, its type is that of the value.
    fn fix_param(&mut self, id: ItemId) {
        let charset = self.default_charset();
        let Item { base, kind } = &mut self.items[id];
        base.fixed = true;
        let ItemKind::Param(p) = kind else {
            unreachable!("the caller looked");
        };
        match p.data_type_actual() {
            FieldType::Invalid => base.collation.set_collation(charset),
            FieldType::Longlong => {
                base.set_data_type_longlong();
                base.unsigned_flag = p.unsigned_actual.get();
            }
            FieldType::Newdecimal => base.set_data_type_decimal(DECIMAL_MAX_PRECISION, DECIMAL_MAX_SCALE as u8),
            FieldType::Double => base.set_data_type_double(),
            FieldType::Varchar => {
                let actual = p.collation_actual.get();
                base.collation = DTCollation::new(actual, Derivation::Coercible);
                base.set_data_type_string_32(MAX_VARCHAR_WIDTH / actual.mbmaxlen);
            }
            FieldType::Date => base.set_data_type_date(),
            FieldType::Time => base.set_data_type_time(DATETIME_MAX_DECIMALS),
            FieldType::Datetime => base.set_data_type_datetime(DATETIME_MAX_DECIMALS),
            _ => {}
        }
    }

    /// `Item_row::fix_fields`. The values of a constant row are looked at for a NULL here; what that says is asked where it matters
    /// (`null_inside`), but its warnings and errors belong here.
    fn fix_row(&mut self, id: ItemId) -> Result<(), Reported> {
        self.thd.check_stack_overrun(4 * STACK_MIN_SIZE)?;
        let mut nullable = false;
        let (mut types_assigned, mut is_const) = (true, true);
        for (i, mut child) in self.items.children(id).into_iter().enumerate() {
            self.fix_fields(&mut child)?;
            self.items.set_child(id, i, child);
            nullable |= self.base(child).nullable;
            types_assigned &= self.base(child).data_type != FieldType::Invalid;
            is_const &= self.base(child).const_item();
            if is_const && !self.view_context_analysis && self.items.cols(child) == 1 {
                self.eval_const(&[child], |cx| cx.is_null(child))?;
            }
        }
        self.items.gather_used_tables(id);
        let base = &mut self.items[id].base;
        base.nullable = nullable;
        if types_assigned {
            base.data_type = FieldType::Null;
        }
        base.fixed = true;
        Ok(())
    }

    /// `Item_default_value::fix_fields`, for `DEFAULT(col)`.
    fn fix_default_value(&mut self, id: ItemId) -> Result<(), Reported> {
        let mut arg = self.items.children(id)[0];
        self.fix_fields(&mut arg)?;
        self.items.set_child(id, 0, arg);
        let name = self.base(arg).item_name.as_bytes().to_vec();
        let Some(field) = self.items.field_of(arg) else {
            return Err(self.thd.my_error(errors::ER_NO_DEFAULT_FOR_FIELD, &[(&name).into()]));
        };
        if field.flags & handler::NO_DEFAULT_VALUE_FLAG != 0 || field.is_gcol() {
            // The columns of a table that is being made have no names.
            let name = match &field.field_name[..] {
                "" => &name[..],
                own => own.as_bytes(),
            };
            return Err(self.thd.my_error(errors::ER_NO_DEFAULT_FOR_FIELD, &[name.into()]));
        }
        if field.has_insert_default_general_value_expression() {
            return Err(self.thd.my_error(errors::ER_DEFAULT_AS_VAL_GENERATED, &[]));
        }
        let mut base = self.items[id].base.clone();
        base.set_field_properties(field);
        base.nullable |= self.base(self.items.real_item(arg)).nullable;
        // It reads no row.
        (base.used_tables, base.not_null_tables) = (0, 0);
        base.fixed = true;
        self.items[id].base = base;
        Ok(())
    }

    /// `Item_name_const`: `NAME_CONST(name, value)`, both literals; the value may have a sign or a collation.
    pub fn name_const(&mut self, name: ItemId, value: ItemId) -> Result<ItemId, Reported> {
        let constant = match &self.items[value].kind {
            ItemKind::Func(f) if matches!(f.imp.functype(), Functype::Collate | Functype::Neg) => f.args[0],
            _ => value,
        };
        if !self.items[name].basic_const_item() || !self.items[constant].basic_const_item() {
            return Err(self.thd.my_error(errors::ER_WRONG_ARGUMENTS, &["NAME_CONST".into()]));
        }
        let base = ItemBase {
            nullable: true,
            ..Default::default()
        };
        Ok(self.items.add(Item {
            base,
            kind: ItemKind::NameConst { name, value },
        }))
    }

    fn fix_name_const(&mut self, id: ItemId) -> Result<(), Reported> {
        let children = self.items.children(id);
        let (mut name, mut value) = (children[0], children[1]);
        self.fix_fields(&mut value)?;
        self.fix_fields(&mut name)?;
        let mut text = SqlString::default();
        if !self.base(value).const_item()
            || !self.base(name).const_item()
            || self.eval_const(&[name], |cx| cx.val_str(name, &mut text))?.is_none()
        {
            return Err(self.thd.my_error(errors::ER_RESERVED_SYNTAX, &["NAME_CONST".into()]));
        }
        let from = self.base(value).clone();
        let base = &mut self.items[id].base;
        if base.item_name.is_autogenerated {
            let autogenerated = base.item_name.is_autogenerated;
            base.item_name.copy(
                self.thd,
                text.as_bytes(),
                strings::my_charset_utf8mb3_general_ci,
                autogenerated,
            );
        }
        base.set_data_type_from_item(&from);
        base.fixed = true;
        self.items.set_child(id, 0, name);
        self.items.set_child(id, 1, value);
        Ok(())
    }

    /// `Item_ref::fix_fields`
    fn fix_ref(&mut self, id: &mut ItemId) -> Result<(), Reported> {
        if self.items.children(*id).is_empty() {
            self.names.resolve_ref(self.thd, self.items, self.tables, id)?;
            if self.items[*id].base.fixed || !matches!(self.items[*id].kind, ItemKind::Ref(_)) {
                return self.fix_fields(id);
            }
        }
        let mut target = self.items.children(*id)[0];
        if !self.base(target).fixed {
            self.fix_fields(&mut target)?;
            self.items.set_child(*id, 0, target);
        }
        self.items.set_ref_properties(*id);
        self.check_cols(target, 1)
    }

    /// `Item_sum::fix_fields`
    fn fix_sum(&mut self, id: &mut ItemId) -> Result<(), Reported> {
        self.names.init_sum_func_check(self.thd, self.items, *id)?;
        for (i, mut arg) in self.items.children(*id).into_iter().enumerate() {
            self.fix_fields(&mut arg)?;
            self.items.set_child(*id, i, arg);
            self.check_cols(arg, 1)?;
        }
        let mut base = self.items[*id].base.clone();
        let hole = Item {
            base: base.clone(),
            kind: ItemKind::Null,
        };
        let mut item = std::mem::replace(&mut self.items[*id], hole);
        let ItemKind::Sum(sum) = &mut item.kind else {
            unreachable!("the caller looked");
        };
        for &arg in &sum.args {
            base.nullable |= self.base(arg).nullable;
            base.accum_properties |= self.base(arg).accum_properties;
        }
        let result = sum.imp.resolve_type(self, &mut base, &mut sum.args);
        item.base = base;
        self.items[*id] = item;
        result?;
        self.thd.check_error()?;
        self.names.check_sum_func(self.thd, self.items, id)?;
        self.items.gather_used_tables(*id);
        self.items[*id].base.fixed = true;
        Ok(())
    }

    /// `Item_cond::fix_fields`. A condition of the same kind among the operands is taken apart: `(a AND b) AND c` has three.
    fn fix_cond(&mut self, id: &mut ItemId) -> Result<(), Reported> {
        self.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        let ItemKind::Cond(cond) = &mut self.items[*id].kind else {
            unreachable!("the caller looked");
        };
        let ignore_unknown = cond.ignore_unknown();
        let is_and = cond.is_and;
        let mut waiting = std::mem::take(&mut cond.list);
        waiting.reverse();
        let mut list = Vec::with_capacity(waiting.len());
        let mut nullable = false;
        let in_ands = self.in_ands;
        self.in_ands &= is_and;
        while let Some(mut arg) = waiting.pop() {
            if let ItemKind::Cond(inner) = &self.items[arg].kind
                && inner.is_and == is_and
                && !inner.list.is_empty()
            {
                waiting.extend(inner.list.iter().rev());
                continue;
            }
            if ignore_unknown {
                self.items.apply_is_true(arg);
            }
            self.fix_fields(&mut arg)?;
            self.check_cols(arg, 1)?;
            self.propagate_default_type(arg, FieldType::Longlong)?;
            nullable |= self.base(arg).nullable;
            list.push(arg);
        }
        self.in_ands = in_ands;
        let item = &mut self.items[*id];
        if let ItemKind::Cond(cond) = &mut item.kind {
            cond.list = list;
        }
        item.base.nullable = nullable;
        self.items.gather_used_tables(*id);
        self.items[*id].base.fixed = true;
        Ok(())
    }

    /// Takes the function out of the arena for `f`, which may change the other items.
    fn with_func<R>(
        &mut self,
        id: ItemId,
        f: impl FnOnce(&mut Self, &mut ItemBase, &mut ItemFunc) -> Result<R, Reported>,
    ) -> Result<R, Reported> {
        let base = self.items[id].base.clone();
        let hole = Item {
            base,
            kind: ItemKind::Null,
        };
        let mut item = std::mem::replace(&mut self.items[id], hole);
        let ItemKind::Func(func) = &mut item.kind else {
            unreachable!("the caller looked");
        };
        let result = f(self, &mut item.base, func);
        self.items[id] = item;
        result
    }

    /// `Item_func::fix_fields`
    fn fix_func(&mut self, id: &mut ItemId) -> Result<(), Reported> {
        self.thd.check_stack_overrun(2 * STACK_MIN_SIZE)?;
        let me_id = *id;
        let replacement = self.with_func(*id, |cx, me, func| {
            if func.imp.functype() == Functype::Ft {
                return cx.fix_match(me, func).map(|()| None);
            }
            for i in func.imp.condition_args() {
                cx.items.apply_is_true(func.args[i]);
            }
            me.used_tables = func.imp.initial_pseudo_tables();
            me.not_null_tables = 0;
            let mut cols = func.imp.allowed_arg_cols();
            let in_ands = std::mem::replace(&mut cx.in_ands, false);
            if func.imp.functype() == Functype::Like
                && let ItemKind::Field(f) = &mut cx.items[func.args[0]].kind
            {
                f.can_use_prefix_key = true;
            }
            for arg in &mut func.args {
                cx.fix_fields(arg)?;
                if cols == 0 {
                    cols = cx.items.cols(*arg);
                } else {
                    cx.check_cols(*arg, cols)?;
                }
                add_argument(me, &cx.items[*arg].base, func.imp.null_on_null());
            }
            cx.in_ands = in_ands;
            func.imp.resolve_type(cx, me, &mut func.args)?;
            cx.thd.check_error()?;
            me.nullable |= func.imp.nullable_in_strict_mode() && cx.thd.is_strict_mode();
            if let Some(tables) = func.imp.not_null_tables(cx.items, &func.args) {
                me.not_null_tables = tables;
            }
            me.used_tables = func.imp.used_tables(cx.items, me, &func.args, me.used_tables);
            me.fixed = true;
            let mut new = func.imp.replacement(cx, me_id, &mut func.args)?;
            if let Some(new) = &mut new {
                new.base.item_name = me.item_name.clone();
            }
            Ok(new)
        })?;
        if let Some(new) = replacement {
            *id = self.items.add(new);
            self.fix_fields(id)?;
        }
        Ok(())
    }

    /// `Item::propagate_type`: gives a type to a parameter, or to the function whose parameters lack one. Others have theirs.
    pub fn propagate_type(&mut self, id: ItemId, to: TypeProperties) -> Result<(), Reported> {
        if self.items[id].base.data_type != FieldType::Invalid {
            return Ok(());
        }
        match &self.items[id].kind {
            ItemKind::Param(_) => {
                set_param_type(&mut self.items[id].base, to);
                Ok(())
            }
            ItemKind::Row(list) => {
                for child in list.clone() {
                    self.propagate_type(child, to)?;
                }
                self.items[id].base.data_type = FieldType::Null;
                Ok(())
            }
            ItemKind::Func(_) => self.with_func(id, |cx, me, func| {
                if func.imp.propagate_type(me, to) {
                    return Ok(());
                }
                for &arg in &func.args {
                    cx.propagate_type(arg, to)?;
                }
                func.imp.resolve_type_inner(cx, me, &mut func.args)
            }),
            _ => Ok(()),
        }
    }

    /// `propagate_type(thd, type, pin = true)`: as `propagate_default_type`; a parameter takes only numbers of this type from now on.
    pub fn propagate_pinned_type(&mut self, id: ItemId, data_type: FieldType) -> Result<(), Reported> {
        self.propagate_default_type(id, data_type)?;
        if let ItemKind::Param(p) = &mut self.items[id].kind {
            p.type_pinned = true;
        }
        Ok(())
    }

    /// `propagate_type(thd, type, pin = false, inherit = true)`: a parameter that is cast takes any value.
    pub fn propagate_inherited_type(&mut self, id: ItemId, to: TypeProperties) -> Result<(), Reported> {
        let untyped = self.base(id).data_type == FieldType::Invalid;
        self.propagate_type(id, to)?;
        if let ItemKind::Param(p) = &mut self.items[id].kind
            && untyped
        {
            p.type_inherited = true;
        }
        Ok(())
    }

    /// `propagate_type(thd, item->default_data_type())`
    pub fn propagate_own_type(&mut self, id: ItemId) -> Result<(), Reported> {
        let data_type = match &self.items[id].kind {
            ItemKind::Func(f) => f.imp.default_data_type(),
            _ => FieldType::Varchar,
        };
        self.propagate_default_type(id, data_type)
    }

    /// `propagate_type(thd, default type)`
    pub fn propagate_default_type(&mut self, id: ItemId, data_type: FieldType) -> Result<(), Reported> {
        self.propagate_type(id, self.type_properties(data_type))
    }

    /// `Type_properties(type)`, with the collation that the wrapper of `propagate_type` gives it.
    pub(crate) fn type_properties(&self, data_type: FieldType) -> TypeProperties {
        let collation = match data_type {
            FieldType::Varchar => self.default_charset(),
            FieldType::Json => strings::my_charset_utf8mb4_bin,
            _ => my_charset_numeric,
        };
        let derivation = if matches!(data_type, FieldType::Varchar | FieldType::Json) {
            Derivation::Coercible
        } else {
            Derivation::Numeric
        };
        TypeProperties {
            data_type,
            unsigned_flag: false,
            collation: DTCollation::new(collation, derivation),
        }
    }

    /// `param_type_is_default`
    pub fn param_type_is_default(&mut self, args: &[ItemId], data_type: FieldType) -> Result<(), Reported> {
        args.iter()
            .try_for_each(|&arg| self.propagate_default_type(arg, data_type))
    }

    /// `param_type_uses_non_param`: parameters take the type of the first argument that has one.
    pub fn param_type_uses_non_param(&mut self, args: &[ItemId], default: FieldType) -> Result<(), Reported> {
        let Some(&first) = args.first() else {
            return Ok(());
        };
        let cols = self.items.cols(first);
        if cols > 1 {
            // Rows of different size are an error elsewhere.
            if args.iter().any(|&a| self.items.cols(a) != cols) {
                return Ok(());
            }
            for i in 0..cols as usize {
                let column: Vec<ItemId> = args.iter().map(|&a| self.items.element_index(a, i)).collect();
                self.param_type_uses_non_param(&column, default)?;
            }
            for &arg in args {
                self.items[arg].base.data_type = FieldType::Null;
            }
            return Ok(());
        }
        let typed = args.iter().find(|&&a| self.base(a).data_type != FieldType::Invalid);
        let source = match typed {
            Some(&arg) => arg,
            None => {
                self.propagate_default_type(first, default)?;
                first
            }
        };
        let to = TypeProperties::from(self.base(source));
        args.iter().try_for_each(|&arg| self.propagate_type(arg, to))
    }

    /// `Item_func::reject_geometry_args`, `reject_vector_args`
    pub fn reject_args(&mut self, name: &'static str, args: &[ItemId], of: FieldType) -> Result<(), Reported> {
        let found = |a: &ItemId| self.base(*a).data_type == of && self.items[*a].result_type() != ItemResult::Row;
        if args.iter().any(found) {
            return Err(self.thd.my_error(errors::ER_WRONG_ARGUMENTS, &[name.into()]));
        }
        Ok(())
    }

    /// `Item::default_charset`
    pub fn default_charset(&self) -> &'static CharsetInfo {
        find_by_id(self.thd.variables.collation_connection.0 as u32).expect("the variable holds a collation")
    }

    /// `agg_item_collations`: the collation several items have in common.
    pub fn agg_item_collations(&mut self, name: &str, args: &[ItemId], flags: u32) -> Result<DTCollation, Reported> {
        let of = |cx: &Self, i: usize| cx.items[args[i]].base.collation;
        // The strongest come first: a conflict among the weaker does not matter.
        let strongest = (0..args.len())
            .map(|i| of(self, i).derivation)
            .min()
            .unwrap_or(Derivation::None);
        let mut result: Option<DTCollation> = None;
        for i in 0..args.len() {
            let c = of(self, i);
            if c.derivation != strongest {
                continue;
            }
            match &mut result {
                None => result = Some(c),
                Some(r) => {
                    if !r.aggregate(&c, flags) {
                        return Err(self.my_coll_agg_error(name, args));
                    }
                }
            }
        }
        let mut result = result.unwrap_or_default();
        if flags & MY_COLL_ALLOW_NUMERIC_CONV != 0 && result.derivation == Derivation::Numeric {
            result = DTCollation {
                collation: self.default_charset(),
                derivation: Derivation::Coercible,
                repertoire: MY_REPERTOIRE_NUMERIC,
            };
        }
        Ok(result)
    }

    fn my_coll_agg_error(&mut self, name: &str, args: &[ItemId]) -> Reported {
        let code = match args.len() {
            2 => errors::ER_CANT_AGGREGATE_2COLLATIONS,
            3 => errors::ER_CANT_AGGREGATE_3COLLATIONS,
            _ => return self.thd.my_error(errors::ER_CANT_AGGREGATE_NCOLLATIONS, &[name.into()]),
        };
        let mut values: Vec<errors::Arg> = Vec::new();
        for &arg in args {
            let c = self.items[arg].base.collation;
            values.push(c.collation.m_coll_name.into());
            values.push(derivation_name(c.derivation).into());
        }
        values.push(name.into());
        self.thd.my_error(code, &values)
    }

    /// `agg_item_charsets`: as `agg_item_collations`, and constants are converted into it.
    pub fn agg_item_charsets(&mut self, name: &str, args: &mut [ItemId], flags: u32) -> Result<DTCollation, Reported> {
        let coll = self.agg_item_collations(name, args, flags)?;
        self.convert_const_strings(&coll, args)?;
        Ok(coll)
    }

    pub(crate) fn convert_const_strings(&mut self, coll: &DTCollation, args: &mut [ItemId]) -> Result<(), Reported> {
        for arg in args {
            let from = self.items[*arg].base.collation;
            if !needs_conversion(1, from.collation, Some(coll.collation)).0 {
                let same = my_charset_same(coll.collation, from.collation) || coll.collation == my_charset_bin;
                let item = &mut self.items[*arg];
                if let ItemKind::Literal(Literal {
                    value: CachedValue::String(s),
                    ..
                }) = &mut item.kind
                    && same
                {
                    item.base.collation.set_collation(coll.collation);
                    s.set_charset(coll.collation);
                }
                continue;
            }
            let ascii_number = from.derivation == Derivation::Numeric
                && from.repertoire == crate::MY_REPERTOIRE_ASCII
                && from.collation.is_ascii_based()
                && coll.collation.is_ascii_based();
            if !ascii_number && self.may_evaluate_const(*arg) {
                *arg = self.convert_charset(*arg, coll.collation)?;
            }
        }
        Ok(())
    }

    /// `Item::convert_charset`: a constant as a literal in another character set.
    fn convert_charset(&mut self, id: ItemId, to: &'static CharsetInfo) -> Result<ItemId, Reported> {
        let mut value = SqlString::default();
        let base = self.items[id].base.clone();
        if self.eval_const(&[id], |cx| cx.val_str(id, &mut value))?.is_none() {
            let mut null = Item::null();
            null.base.collation.set_collation(to);
            return Ok(self.items.add(null));
        }
        let mut converted = SqlString::default();
        if converted.copy_converted(value.as_bytes(), value.charset(), to) != 0 {
            return Err(self.report_conversion_error(&value, to));
        }
        let mut item = Item::string(converted.into_vec(), to, base.collation.derivation);
        item.base.fix_char_length(base.max_char_length());
        Ok(self.items.add(item))
    }

    /// `report_conversion_error`
    pub fn report_conversion_error(&mut self, value: &SqlString, to: &'static CharsetInfo) -> Reported {
        report_conversion_error(self.thd, value, to)
    }

    /// `aggregate_float_properties`
    pub fn aggregate_float_properties(&self, me: &mut ItemBase, data_type: FieldType, args: &[ItemId]) {
        me.unsigned_flag = false;
        if data_type == FieldType::Float {
            me.set_data_type_float()
        } else {
            me.set_data_type_double()
        }
        if args.iter().any(|&a| self.base(a).decimals == DECIMAL_NOT_SPECIFIED) {
            return;
        }
        let int_part = args
            .iter()
            .map(|&a| self.base(a))
            .map(|b| b.max_length.wrapping_sub(b.decimals as u32));
        let int_part = int_part.max().unwrap_or(0);
        me.decimals = args.iter().map(|&a| self.base(a).decimals).max().unwrap_or(0);
        me.max_length = int_part.saturating_add(me.decimals as u32);
    }

    /// `aggregate_decimal_properties`
    pub fn aggregate_decimal_properties(&self, me: &mut ItemBase, args: &[ItemId]) {
        let scale = args.iter().map(|&a| self.base(a).decimals).max().unwrap_or(0);
        let int_part = args
            .iter()
            .map(|&a| self.items[a].decimal_int_part() as u8)
            .max()
            .unwrap_or(0);
        me.unsigned_flag = false;
        me.set_data_type_decimal((int_part as u32 + scale as u32).min(DECIMAL_MAX_PRECISION), scale);
    }

    /// `aggregate_string_properties`
    pub fn aggregate_string_properties(
        &mut self,
        me: &mut ItemBase,
        data_type: FieldType,
        name: &str,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let coll = self.agg_item_charsets(name, args, MY_COLL_FOR_STRING_RESULT)?;
        let chars = |b: &ItemBase| {
            if coll.collation == my_charset_bin {
                b.max_length
            } else {
                b.max_char_length()
            }
        };
        let width = args.iter().map(|&a| chars(self.base(a))).max().unwrap_or(0);
        me.collation = coll;
        match data_type {
            FieldType::String if width <= MAX_FIELD_CHARLENGTH => me.set_data_type_char(width),
            FieldType::String | FieldType::Varchar => me.set_data_type_string_32(width),
            FieldType::Vector => me.set_data_type_vector(width),
            FieldType::Set | FieldType::Enum => {
                me.data_type = data_type;
                me.decimals = DECIMAL_NOT_SPECIFIED;
                me.fix_char_length(width);
            }
            _ => me.set_data_type_blob(data_type, width),
        }
        Ok(())
    }
}

impl Items {
    /// `apply_is_true`: the item is asked for truth only, unknown counts as false.
    pub fn apply_is_true(&mut self, id: ItemId) {
        match &mut self[id].kind {
            ItemKind::Func(f) => f.imp.apply_is_true(),
            ItemKind::Cond(c) => c.abort_on_null = true,
            ItemKind::Subselect(s) => s.apply_is_true(),
            _ => {}
        }
    }

    /// `Item_cond_and(a, b)`, `Item_cond_or`: a condition of these operands, not resolved.
    pub fn new_cond(&mut self, is_and: bool, list: Vec<ItemId>) -> ItemId {
        let mut base = ItemBase::default();
        base.set_data_type_bool();
        self.add(Item {
            base,
            kind: ItemKind::Cond(ItemCond {
                is_and,
                list,
                abort_on_null: false,
            }),
        })
    }

    /// A reference to an item (`Item_ref` made with its target): it has the type and the name of that.
    pub fn new_ref(&mut self, slot: SlotId, kind: RefKind, ident: ItemIdent) -> ItemId {
        let target = self.slot(slot);
        let base = ItemBase {
            item_name: self[target].base.item_name.clone(),
            ..Default::default()
        };
        let id = self.add(Item {
            base,
            kind: ItemKind::Ref(ItemRef {
                target: Some(slot),
                kind,
                ident,
                in_sum_func: None,
            }),
        });
        if self[target].base.fixed {
            self.set_ref_properties(id);
        }
        id
    }

    /// `Item_field::set_field`: the column has been found; the item takes over its type.
    ///
    /// The names (`ItemIdent`) and what only the query knows of the table are the caller's: its bit in `used_tables` and
    /// `not_null_tables`, and that it is nullable because of an outer join.
    pub fn set_field(&mut self, id: ItemId, table_id: TableId, table: &handler::Table, field_index: u16) {
        let field = &table.share.fields[field_index as usize];
        let Item { base, kind } = &mut self[id];
        base.set_field_properties(field);
        base.nullable |= field.is_tmp_nullable(&table.record[0]);
        // A column is no constant, in the expressions of a table either.
        (base.used_tables, base.not_null_tables) = (1, 1);
        base.fixed = true;
        if let ItemKind::Field(f) = kind {
            f.table = Some(table_id);
            f.field_index = field_index;
            f.share = Some(table.share.clone());
        }
    }

    /// The field that an item is, behind references.
    pub fn field_of(&self, id: ItemId) -> Option<&handler::Field> {
        match &self[self.real_item(id)].kind {
            ItemKind::Field(ItemField {
                share: Some(share),
                field_index,
                ..
            }) => Some(&share.fields[*field_index as usize]),
            _ => None,
        }
    }

    /// `get_typelib`: the values of the ENUM or SET that the item is.
    pub fn typelib(&self, id: ItemId) -> Option<&Arc<handler::Typelib>> {
        let real = self.real_item(id);
        match &self[real].kind {
            ItemKind::Field(_) => match &self.field_of(real)?.kind {
                FieldKind::Enum { typelib, .. } | FieldKind::Set { typelib, .. } => Some(typelib),
                _ => None,
            },
            ItemKind::Func(f) => f.imp.typelib_args(&f.args).iter().find_map(|&a| self.typelib(a)),
            ItemKind::Sum(s) if s.imp.keep_field_type() => self.typelib(s.args[0]),
            ItemKind::TypeHolder(a, _) => self.typelib(*a),
            _ => None,
        }
    }

    /// `get_geometry_type`
    pub fn geometry_type(&self, id: ItemId) -> handler::GeometryType {
        match &self[id].kind {
            ItemKind::Field(_) => match self.field_of(id).map(|field| &field.kind) {
                Some(FieldKind::Geometry { geometry_type, .. }) => *geometry_type,
                _ => handler::GeometryType::Geometry,
            },
            ItemKind::Func(f) => f.imp.geometry_type(),
            ItemKind::TypeHolder(_, geometry_type) => *geometry_type,
            _ => handler::GeometryType::Geometry,
        }
    }

    /// `cast_to_int_type`: which value function gives the item as an integer.
    pub fn cast_to_int_type(&self, id: ItemId) -> ItemResult {
        match &self[id].kind {
            ItemKind::Field(_) => self
                .field_of(id)
                .map_or(self[id].result_type(), handler::Field::cast_to_int_type),
            ItemKind::Ref(ItemRef { target: Some(slot), .. }) => self.cast_to_int_type(self.slot(*slot)),
            ItemKind::HexBin(_) => ItemResult::Int,
            ItemKind::Func(f) => f.imp.cast_to_int_type(&self[id].base),
            _ => self[id].result_type(),
        }
    }

    /// `disable_constant_propagation`, for all columns of an operand that is compared in another collation than its own.
    pub fn disable_constant_propagation(&mut self, id: ItemId) {
        for child in self.children(id) {
            self.disable_constant_propagation(child);
        }
        if let ItemKind::Field(f) = &mut self[id].kind {
            f.no_constant_propagation = true;
        }
    }

    /// `Item_ref::set_properties`
    pub fn set_ref_properties(&mut self, id: ItemId) {
        let ItemKind::Ref(r) = &self[id].kind else {
            unreachable!("a reference has them");
        };
        let nullable = matches!(
            r.kind,
            RefKind::View {
                first_inner_table: Some(_),
                ..
            }
        );
        let target = &self[self.ref_item(r)];
        let from = target.base.clone();
        let alias = matches!(&target.kind, ItemKind::Field(f) if f.ident.alias_of_expr);
        if let ItemKind::Ref(r) = &mut self[id].kind {
            r.ident.alias_of_expr |= alias;
        }
        let base = &mut self[id].base;
        base.set_data_type_from_item(&from);
        base.nullable = from.nullable || nullable;
        base.fixed = true;
        self.gather_used_tables(id);
        self[id].base.accum_properties |= from.accum_properties;
    }

    /// `Item_cache::get_cache` and `setup`: keeps the value of an item; of a row, that of each column.
    pub fn new_cache(&mut self, example: ItemId) -> ItemId {
        let from = &self[example];
        let used_tables = from.base.used_tables;
        let mut base = ItemBase {
            fixed: true,
            nullable: true,
            used_tables,
            accum_properties: from.base.accum_properties,
            ..Default::default()
        };
        if from.result_type() == ItemResult::Row {
            let columns = (0..self.cols(example) as usize).map(|i| self.element_index(example, i));
            let columns = columns.collect::<Vec<_>>();
            let list = columns.into_iter().map(|c| self.new_cache(c)).collect();
            base.data_type = FieldType::Null;
            return self.add(Item {
                base,
                kind: ItemKind::Row(list),
            });
        }
        base.set_data_type_from_item(&from.base);
        self.add(Item {
            base,
            kind: ItemKind::Cache(ItemCache {
                example,
                value: Default::default(),
            }),
        })
    }

    /// `Item_cache::get_cache(item, type)`: keeps the value as a number of this type, or a string.
    pub fn new_cache_as(&mut self, example: ItemId, result_type: ItemResult) -> ItemId {
        let id = self.new_cache(example);
        self[id].base.data_type = match result_type {
            ItemResult::Int => FieldType::Longlong,
            ItemResult::Real => FieldType::Double,
            ItemResult::Decimal => FieldType::Newdecimal,
            _ => FieldType::Varchar,
        };
        id
    }

    /// `Item::cleanup` for the whole statement: its execution is over. Types and tables stay.
    pub fn cleanup(&self) {
        for id in (0..self.len()).map(ItemId) {
            match &self[id].kind {
                ItemKind::Func(f) => f.imp.cleanup(),
                ItemKind::Cache(_) => self.clear_cache(id),
                ItemKind::Subselect(s) => {
                    s.assigned.set(false);
                    s.result_for_null.set(None);
                }
                _ => {}
            }
        }
    }

    /// `created_by_in2exists`
    pub fn created_by_in2exists(&self, id: ItemId) -> bool {
        match &self[id].kind {
            ItemKind::Ref(r) if r.target.is_some() => self.created_by_in2exists(self.ref_item(r)),
            _ => self[id].base.created_by_in2exists,
        }
    }

    /// `Item_cache::clear`: the value is asked for again.
    pub fn clear_cache(&self, id: ItemId) {
        match &self[id].kind {
            ItemKind::Cache(c) => *c.value.borrow_mut() = None,
            ItemKind::Row(list) => list.iter().for_each(|&c| self.clear_cache(c)),
            _ => {}
        }
    }
}

/// What `fix_func_arg` and `update_used_tables` take over from an argument.
pub(crate) fn add_argument(me: &mut ItemBase, arg: &ItemBase, null_on_null: bool) {
    me.nullable |= arg.nullable;
    me.used_tables |= arg.used_tables;
    if null_on_null {
        me.not_null_tables |= arg.not_null_tables;
    }
    me.accum_properties |= arg.accum_properties;
}

/// `Item_param::propagate_type`: the widest type of the kind.
fn set_param_type(me: &mut ItemBase, to: TypeProperties) {
    use FieldType::*;
    match to.data_type {
        Tiny | Short | Int24 | Long | Longlong => {
            me.set_data_type_longlong();
            me.unsigned_flag = to.unsigned_flag;
        }
        Bit => me.set_data_type_bit(64),
        Year => me.set_data_type_year(),
        Newdecimal | Decimal => me.set_data_type_decimal(DECIMAL_MAX_PRECISION, DECIMAL_MAX_SCALE as u8),
        Float | Double => me.set_data_type_double(),
        Varchar | VarString | String | Enum | Set | Null => {
            me.collation = to.collation;
            me.set_data_type_string_32(65535 / to.collation.collation.mbmaxlen);
        }
        Geometry => me.set_data_type_geometry(),
        Json => me.set_data_type_json(),
        Vector => todo!("sql/item.cc: Item_param::propagate_type of a vector"),
        TinyBlob | MediumBlob | LongBlob | Blob => {
            me.collation = to.collation;
            me.set_data_type_string_32(MAX_LONG_BLOB_WIDTH);
        }
        Datetime | Datetime2 | Timestamp | Timestamp2 => me.set_data_type_datetime(DATETIME_MAX_DECIMALS),
        Date | Newdate => me.set_data_type_date(),
        Time | Time2 => me.set_data_type_time(DATETIME_MAX_DECIMALS),
        Bool | Invalid | TypedArray => unreachable!("no type for a parameter"),
    }
}

/// `left_is_superset`: every character of `right` is one of `left`, and `left` is not the weaker.
fn left_is_superset(left: &DTCollation, right: &DTCollation) -> bool {
    let (l, r) = (left.collation, right.collation);
    let stronger = left.derivation < right.derivation;
    let equal = left.derivation == right.derivation;
    let has = |cs: &CharsetInfo, bits: u32| cs.state & bits == bits;
    let wider = has(l, MY_CS_UNICODE_SUPPLEMENT)
        && !has(r, MY_CS_UNICODE_SUPPLEMENT)
        && l.mbmaxlen > r.mbmaxlen
        && l.mbminlen == r.mbminlen;
    has(l, MY_CS_UNICODE) && (stronger || equal && (!has(r, MY_CS_UNICODE) || wider))
        || has(l, MY_CS_UNICODE | MY_CS_UNICODE_SUPPLEMENT) && has(r, MY_CS_UNICODE) && equal
        || has(r, MY_CS_PUREASCII) && (stronger || equal && !has(l, MY_CS_PUREASCII))
}

impl DTCollation {
    /// `DTCollation::aggregate`: takes the other in; `false` when they do not go together.
    pub fn aggregate(&mut self, dt: &DTCollation, flags: u32) -> bool {
        if self.collation == dt.collation {
            if dt.derivation < self.derivation {
                self.set_collation(dt.collation);
            }
            return true;
        }
        if self.derivation == Derivation::Explicit && dt.derivation == Derivation::Explicit {
            return false;
        }
        let superset = flags & MY_COLL_ALLOW_SUPERSET_CONV != 0;
        let coercible = flags & MY_COLL_ALLOW_COERCIBLE_CONV != 0;
        let binary = |c: &DTCollation| c.collation.state & MY_CS_BINSORT != 0;
        let take_other = if !my_charset_same(self.collation, dt.collation) {
            if self.collation == my_charset_bin {
                dt.derivation < self.derivation
            } else if dt.collation == my_charset_bin {
                dt.derivation <= self.derivation
            } else if superset && left_is_superset(self, dt) {
                false
            } else if superset && left_is_superset(dt, self) {
                true
            } else if coercible && self.derivation < dt.derivation && dt.derivation >= Derivation::Sysconst {
                false
            } else if coercible && dt.derivation < self.derivation && self.derivation >= Derivation::Sysconst {
                true
            } else {
                return false;
            }
        } else if self.derivation != dt.derivation {
            dt.derivation < self.derivation
        } else if binary(self) || binary(dt) {
            if binary(self) && binary(dt) {
                return false;
            }
            binary(dt)
        } else if flags & MY_COLL_ALLOW_NONE != 0 {
            let bin = find_default_binary(self.collation.csname.as_bytes()).expect("it has a binary collation");
            *self = DTCollation::new(bin, Derivation::None);
            false
        } else {
            return false;
        };
        if take_other {
            *self = *dt;
        }
        self.repertoire |= dt.repertoire;
        true
    }
}
