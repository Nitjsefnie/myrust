// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_cmpfunc.cc, sql/item_cmpfunc.h, sql/parse_tree_items.cc (change_truth_value_of_condition).

//! Comparisons, conditions, and the functions that choose among their arguments. How much of a table a condition lets through
//! (`get_filtering_effect`) is the optimizer's.

use crate::arg_comparator::CastTo;
use crate::item_func::ItemTypecastReal;
use crate::item_func_var::ItemFuncLastInsertId;
use crate::item_timefunc::{ItemTypecastDate, ItemTypecastDatetime, ItemTypecastTime};
use crate::*;
use handler::{Field, FieldType, ItemResult, Record, TypeConversionStatus};
use mysys::my_decimal::{my_decimal_cmp, my_decimal2double};
use session::Reported;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use strings::{CharsetInfo, my_is_prefixidx_cand};

macro_rules! bool_func {
    ($name:literal, $functype:ident) => {
        fn func_name(&self) -> &'static str {
            $name
        }
        fn functype(&self) -> Functype {
            Functype::$functype
        }
        bool_func!();
    };
    () => {
        fn base(&self) -> Base {
            Base::Int
        }
        fn init(&mut self, me: &mut ItemBase) {
            me.set_data_type_bool();
        }
        fn is_bool_func(&self) -> bool {
            true
        }
        $crate::func_boilerplate!();
    };
}

/// `Item_func_comparison`: `=`, `<=>`, `<>`, `<`, `<=`, `>=`, `>`.
#[derive(Clone)]
pub struct ItemFuncComparison {
    op: Functype,
    cmp: Option<ArgComparator>,
    abort_on_null: bool,
    /// `MARKER_IMPLICIT_NE_ZERO`: made of a value that stands where a condition is asked for.
    implicit_ne_zero: bool,
}

impl ItemFuncComparison {
    pub fn new(op: Functype) -> ItemFuncComparison {
        ItemFuncComparison {
            op,
            cmp: None,
            abort_on_null: false,
            implicit_ne_zero: false,
        }
    }

    pub fn ignore_unknown(&self) -> bool {
        self.abort_on_null
    }

    pub fn comparator(&self) -> Option<&ArgComparator> {
        self.cmp.as_ref()
    }

    /// `compare_collation`
    pub fn compare_collation(&self) -> Option<&'static CharsetInfo> {
        self.cmp.as_ref().map(ArgComparator::collation)
    }

    /// The comparison that is true where this one is false (`negate_item`); `<=>` has none.
    pub fn negated(op: Functype) -> Option<Functype> {
        Some(match op {
            Functype::Eq => Functype::Ne,
            Functype::Ne => Functype::Eq,
            Functype::Lt => Functype::Ge,
            Functype::Ge => Functype::Lt,
            Functype::Gt => Functype::Le,
            Functype::Le => Functype::Gt,
            _ => return None,
        })
    }
}

/// `convert_constant_item`: a constant that is compared with a column becomes the value the column has when it is stored there, if that is the same
/// value: it is converted once, and an index can be searched for it.
pub(crate) fn convert_constant_item(
    cx: &mut ResolveContext,
    column: ItemId,
    item: &mut ItemId,
) -> Result<bool, Reported> {
    let real = cx.items.real_item(column);
    let field_type = cx.base(real).data_type;
    let constant = &cx.items[*item];
    if !cx.may_evaluate_const(*item)
        || constant.base.data_type == field_type && constant.basic_const_item()
        || cx.eval_const(&[*item], |cx| cx.is_null(*item))?
    {
        return Ok(false);
    }
    let ItemKind::Field(ItemField {
        share: Some(share),
        field_index,
        ..
    }) = &cx.items[real].kind
    else {
        unreachable!("the caller looked");
    };
    let share = share.clone();
    let field = &share.fields[*field_index as usize];
    let (mode, check) = (cx.thd.variables.sql_mode, cx.thd.check_for_truncated_fields);
    cx.thd.variables.sql_mode = mode & !session::MODE_NO_ZERO_DATE | session::MODE_INVALID_DATES;
    cx.thd.check_for_truncated_fields = session::CheckFields::Ignore;
    let converted = stored_constant(cx, field, share.new_record(), *item);
    cx.thd.variables.sql_mode = mode;
    cx.thd.check_for_truncated_fields = check;
    let Some(new) = converted? else {
        return Ok(false);
    };
    *item = cx.items.add(new);
    Ok(true)
}

/// The constant as the field gives it back, or `None` where that is another value.
fn stored_constant(
    cx: &mut ResolveContext,
    field: &Field,
    mut row: Record,
    item: ItemId,
) -> Result<Option<Item>, Reported> {
    cx.eval_const(&[item], |eval| {
        let how = Saving {
            no_conversions: true,
            ..Default::default()
        };
        let status = eval.save_in_field(item, field, Place::Row(&mut row), how);
        eval.thd.check_error()?;
        if !matches!(
            status,
            TypeConversionStatus::Ok | TypeConversionStatus::NoteTimeTruncated
        ) {
            return Ok(None);
        }
        let field_type = field.field_type();
        if field_type == FieldType::Longlong && eval.stored_field_cmp_to_item(field, &row, item)? != Ordering::Equal {
            return Ok(None);
        }
        let mut base = ItemBase::default();
        let value = match field_type {
            FieldType::Time => {
                base.set_data_type_time(field.dec);
                field.val_time(eval.thd, &row)?.map(CachedValue::Time)
            }
            FieldType::Date => {
                base.set_data_type_date();
                field.val_date(eval.thd, &row, 0)?.map(CachedValue::Date)
            }
            FieldType::Datetime | FieldType::Timestamp => {
                base.set_data_type_datetime(field.dec);
                base.data_type = field_type;
                field.val_datetime(eval.thd, &row, 0)?.map(CachedValue::Datetime)
            }
            _ => {
                let unsigned = field.is_unsigned();
                base = Item::int(0, unsigned, 21).base;
                base.data_type = field_type;
                Some(CachedValue::Int(field.val_int(eval.thd, &row)?))
            }
        };
        let mut new = Item::literal(base, value.unwrap_or(CachedValue::Null));
        if let ItemKind::Literal(l) = &mut new.kind {
            l.typed = matches!(field_type, FieldType::Time | FieldType::Date);
            l.converted_from = (!l.typed && field_type != FieldType::Year).then_some(item);
        }
        Ok(Some(new))
    })
}

/// `Item_bool_func2::convert_constant_arg`
fn convert_constant_arg(cx: &mut ResolveContext, field: ItemId, item: &mut ItemId) -> Result<bool, Reported> {
    let Some(f) = cx.items.field_of(field) else {
        return Ok(false);
    };
    if !f.can_be_compared_as_longlong()
        || f.field_type().is_temporal_with_date() && cx.result_type(*item) == ItemResult::String
    {
        return Ok(false);
    }
    convert_constant_item(cx, field, item)
}

/// `Item_bool_func2::resolve_type`: the operands get one collation, and the comparison is chosen.
fn resolve_comparison(
    cx: &mut ResolveContext,
    f: &impl FuncImpl,
    args: &mut [ItemId],
    implicit_ne_zero: bool,
) -> Result<ArgComparator, Reported> {
    cx.param_type_uses_non_param(args, FieldType::Varchar)?;
    let types = (cx.result_type(args[0]), cx.result_type(args[1]));
    if types == (ItemResult::String, ItemResult::String) {
        cx.agg_for_comparison(f.func_name(), args)?;
    }
    let context = item_cmp_type(types.0, types.1);
    for &arg in &*args {
        cx.items[arg].base.cmp_context = Some(context);
    }
    let vectors = args
        .iter()
        .filter(|&&a| cx.base(a).data_type == FieldType::Vector)
        .count();
    match f.functype() {
        Functype::Eq if vectors != 0 && vectors != args.len() => {
            return Err(cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &[f.func_name().into()]));
        }
        Functype::Lt | Functype::Le | Functype::Ge | Functype::Gt => cx.reject_geometry_vector(f.func_name(), args)?,
        _ => {}
    }
    let [left, right] = args else {
        unreachable!("a comparison has two operands");
    };
    let converted = convert_constant_arg(cx, *left, right)? | convert_constant_arg(cx, *right, left)?;
    if converted {
        for arg in [*left, *right] {
            cx.items[arg].base.cmp_context = Some(ItemResult::Int);
        }
        return ArgComparator::with_type(cx, f.func_name(), left, right, ItemResult::Int);
    }
    if implicit_ne_zero && cx.base(*right).data_type == FieldType::Json {
        cx.thd
            .push_warning(session::Severity::Warning, errors::ER_IMPLICIT_COMPARISON_FOR_JSON, &[]);
    }
    ArgComparator::new(cx, f.func_name(), left, right)
}

impl ResolveContext<'_> {
    /// `walk(&Item::cast_incompatible_args)`: the optimizer calls it for the conditions, the select list, GROUP BY and HAVING of a query block
    /// with tables, once its plan stands. A comparison of two columns of different types gets casts, so that a join can use either as a key.
    pub fn cast_incompatible_args(&mut self, id: ItemId) -> Result<(), Reported> {
        let children = self.items.children(id);
        for &child in &children {
            self.cast_incompatible_args(child)?;
        }
        let ItemKind::Func(f) = &self.items[id].kind else {
            return Ok(());
        };
        let Some(func) = f.imp.as_any().downcast_ref::<ItemFuncComparison>() else {
            return Ok(());
        };
        let (Some(cmp), &[left, right]) = (&func.cmp, &children[..]) else {
            return Ok(());
        };
        let name = func.func_name();
        let casts = cmp.casts(self, left, right);
        if casts == [None; 2] {
            return Ok(());
        }
        let mut sides = [left, right];
        for (i, to) in casts.into_iter().enumerate() {
            let cast: Box<dyn FuncImpl> = match to {
                None => continue,
                Some(CastTo::Double) => Box::new(ItemTypecastReal { as_double: true }),
                Some(CastTo::Datetime) => Box::new(ItemTypecastDatetime {
                    decimals: None,
                    explicit: false,
                }),
                Some(CastTo::Date) => Box::new(ItemTypecastDate { explicit: false }),
                Some(CastTo::Time) => Box::new(ItemTypecastTime { decimals: None }),
            };
            sides[i] = self.items.add(Item::func(cast, [sides[i]]));
            self.fix_fields(&mut sides[i])?;
            self.items.set_child(id, i, sides[i]);
        }
        let [mut left, mut right] = sides;
        let made = ArgComparator::new(self, name, &mut left, &mut right)?;
        if let ItemKind::Func(f) = &mut self.items[id].kind {
            let mut func = f
                .imp
                .as_any()
                .downcast_ref::<ItemFuncComparison>()
                .expect("just asked")
                .clone();
            func.cmp = Some(made);
            f.imp = Box::new(func);
        }
        Ok(())
    }
}

impl FuncImpl for ItemFuncComparison {
    bool_func!();
    fn func_name(&self) -> &'static str {
        match self.op {
            Functype::Eq => "=",
            Functype::Equal => "<=>",
            Functype::Ne => "<>",
            Functype::Lt => "<",
            Functype::Le => "<=",
            Functype::Ge => ">=",
            _ => ">",
        }
    }
    fn functype(&self) -> Functype {
        self.op
    }
    fn notation(&self) -> Notation {
        Notation::Operator
    }
    fn allowed_arg_cols(&self) -> u32 {
        0
    }
    fn null_on_null(&self) -> bool {
        self.op != Functype::Equal
    }
    fn apply_is_true(&mut self) {
        self.abort_on_null = true;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.cmp = Some(resolve_comparison(cx, self, args, self.implicit_ne_zero)?);
        if self.op == Functype::Equal {
            me.nullable = false;
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let cmp = self.cmp.as_ref().expect("it is resolved");
        let Some(order) = cmp.compare(cx, self.op, self.abort_on_null, args[0], args[1])? else {
            if self.op == Functype::Equal {
                return Ok(Some(cx.compare_null_values(args[0], args[1])? as i64));
            }
            return Ok(None);
        };
        Ok(Some(match self.op {
            Functype::Eq | Functype::Equal => order.is_eq(),
            Functype::Ne => order.is_ne(),
            Functype::Lt => order.is_lt(),
            Functype::Le => order.is_le(),
            Functype::Ge => order.is_ge(),
            _ => order.is_gt(),
        } as i64))
    }
}

/// `Item_func_not`
#[derive(Clone)]
pub struct ItemFuncNot;

impl FuncImpl for ItemFuncNot {
    bool_func!("not", Not);
    fn resolve_type(&mut self, cx: &mut ResolveContext, _: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(cx.val_bool(args[0])?.map(|v| !v as i64))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(not(");
        p.args(args);
        p.text("))");
    }
}

/// `Item::Bool_test`, as far as a query can ask for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolTest {
    /// The value as it is.
    Identity,
    IsTrue,
    IsFalse,
    NotTrue,
    NotFalse,
    /// NOT
    Negated,
}

impl BoolTest {
    /// `bool_transform`: the test that says the same as this one and then `test`.
    pub fn then(self, test: BoolTest) -> BoolTest {
        use BoolTest::*;
        let not = |t| match t {
            Identity => Negated,
            Negated => Identity,
            IsTrue => NotTrue,
            NotTrue => IsTrue,
            IsFalse => NotFalse,
            NotFalse => IsFalse,
        };
        match (self, test) {
            (_, Identity) => self,
            (Identity, _) => test,
            (_, Negated) => not(self),
            (Negated, IsTrue) => IsFalse,
            (Negated, IsFalse) => IsTrue,
            (Negated, NotTrue) => NotFalse,
            (Negated, NotFalse) => NotTrue,
            (_, IsTrue | NotFalse) => self,
            (_, IsFalse | NotTrue) => not(self),
        }
    }

    /// `bool_transform_names`
    pub fn name(self) -> &'static str {
        match self {
            BoolTest::IsTrue => "is true",
            BoolTest::IsFalse => "is false",
            BoolTest::NotTrue => "is not true",
            BoolTest::NotFalse => "is not false",
            BoolTest::Identity | BoolTest::Negated => "",
        }
    }
}

/// `Item_func_truth`: `x IS [NOT] TRUE`, `x IS [NOT] FALSE`
#[derive(Clone)]
pub struct ItemFuncTruth(pub BoolTest);

impl FuncImpl for ItemFuncTruth {
    bool_func!();
    fn func_name(&self) -> &'static str {
        match self.0 {
            BoolTest::IsTrue => "is true",
            BoolTest::IsFalse => "is false",
            BoolTest::NotTrue => "is not true",
            _ => "is not false",
        }
    }
    fn functype(&self) -> Functype {
        Functype::Istruth
    }
    fn null_on_null(&self) -> bool {
        matches!(self.0, BoolTest::IsTrue | BoolTest::IsFalse)
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = false;
        cx.param_type_uses_non_param(args, FieldType::Varchar)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let value = cx.val_bool(args[0])?;
        Ok(Some(match self.0 {
            BoolTest::IsTrue => value == Some(true),
            BoolTest::IsFalse => value == Some(false),
            BoolTest::NotTrue => value != Some(true),
            _ => value != Some(false),
        } as i64))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.args(args);
        p.text(" ");
        p.text(self.func_name());
        p.text(")");
    }
}

impl Items {
    /// `is_bool_func`: it is a condition already.
    pub fn is_bool_func(&self, id: ItemId) -> bool {
        match &self[id].kind {
            ItemKind::Func(f) => f.imp.is_bool_func(),
            ItemKind::Cond(_) => true,
            ItemKind::Literal(l) => l.typed && matches!(l.value, CachedValue::Int(_)),
            ItemKind::Subselect(s) => s.kind != SubselectKind::SingleRow,
            ItemKind::Ref(r) => r.target.is_some() && self.is_bool_func(self.ref_item(r)),
            _ => false,
        }
    }

    /// `make_condition`: a value where a condition is asked for is compared with 0.
    pub fn make_condition(&mut self, id: ItemId) -> ItemId {
        if self.is_bool_func(id) {
            return id;
        }
        if self.is_function_of_type(id, Functype::Ft) {
            return self.add(Item::func(Box::new(ItemFuncMatchPredicate), [id]));
        }
        let zero = self.add(Item::int(0, false, 1));
        let mut ne = ItemFuncComparison::new(Functype::Ne);
        ne.implicit_ne_zero = true;
        self.add(Item::func(Box::new(ne), [zero, id]))
    }

    /// `change_truth_value_of_condition`: NOT, IS TRUE and the like. A comparison and AND, OR are turned round instead of being put under a NOT.
    pub fn truth_test(&mut self, id: ItemId, test: BoolTest) -> ItemId {
        let id = self.make_condition(id);
        if let Some(changed) = self.truth_transform(id, test) {
            return changed;
        }
        let imp: Box<dyn FuncImpl> = if test == BoolTest::Negated {
            Box::new(ItemFuncNot)
        } else {
            Box::new(ItemFuncTruth(test))
        };
        self.add(Item::func(imp, [id]))
    }

    /// `truth_transformer`
    fn truth_transform(&mut self, id: ItemId, test: BoolTest) -> Option<ItemId> {
        let negate = test == BoolTest::Negated;
        if let ItemKind::Cond(c) = &self[id].kind {
            if !negate {
                return None;
            }
            let (is_and, list) = (c.is_and, c.list.clone());
            let list = list
                .into_iter()
                .map(|arg| self.truth_transform(arg, test).unwrap_or_else(|| self.not(arg)));
            let list = list.collect();
            return Some(self.new_cond(!is_and, list));
        }
        let ItemKind::Subselect(s) = &mut self[id].kind else {
            return self.truth_transform_func(id, test);
        };
        match &mut s.kind {
            SubselectKind::SingleRow => return None,
            SubselectKind::In { .. } if s.is_one_value => return None,
            SubselectKind::Exists | SubselectKind::In { .. } => s.transform(test),
            SubselectKind::AllAny { .. } if !negate => return None,
            SubselectKind::AllAny { op, all, .. } => {
                *op = ItemFuncComparison::negated(*op)?;
                *all = !*all;
            }
        }
        Some(id)
    }

    fn truth_transform_func(&mut self, id: ItemId, test: BoolTest) -> Option<ItemId> {
        let ItemKind::Func(f) = &mut self[id].kind else {
            return None;
        };
        let args = f.args.clone();
        let functype = f.imp.functype();
        if functype == Functype::Istruth {
            let old = f.imp.as_any().downcast_ref::<ItemFuncTruth>()?.0;
            // The result is never NULL, so a second test only keeps or inverts it.
            let invert = |t| match t {
                BoolTest::IsTrue => BoolTest::NotTrue,
                BoolTest::IsFalse => BoolTest::NotFalse,
                BoolTest::NotTrue => BoolTest::IsTrue,
                _ => BoolTest::IsFalse,
            };
            f.imp = Box::new(ItemFuncTruth(match test {
                BoolTest::IsTrue | BoolTest::NotFalse => old,
                _ => invert(old),
            }));
            return Some(id);
        }
        if test != BoolTest::Negated {
            return None;
        }
        if f.imp.negate() {
            return Some(id);
        }
        let new: Box<dyn FuncImpl> = match functype {
            Functype::Not => return Some(args[0]),
            Functype::Isnull => Box::new(ItemFuncIsnull::new(true)),
            Functype::Isnotnull => Box::new(ItemFuncIsnull::new(false)),
            Functype::Xor => {
                let args = if let Some(first) = self.truth_transform(args[0], test) {
                    [first, args[1]]
                } else if let Some(second) = self.truth_transform(args[1], test) {
                    [args[0], second]
                } else {
                    [self.not(args[0]), args[1]]
                };
                return Some(self.add(Item::func(Box::new(ItemFuncXor), args)));
            }
            op => {
                let mut negated = ItemFuncComparison::new(ItemFuncComparison::negated(op)?);
                if let ItemKind::Func(f) = &self[id].kind
                    && let Some(old) = f.imp.as_any().downcast_ref::<ItemFuncComparison>()
                {
                    negated.implicit_ne_zero = old.implicit_ne_zero;
                }
                Box::new(negated)
            }
        };
        Some(self.add(Item::func(new, args)))
    }

    /// `Item_func_eq(a, b)`, not resolved.
    pub fn new_eq(&mut self, a: ItemId, b: ItemId) -> ItemId {
        self.add(Item::func(Box::new(ItemFuncComparison::new(Functype::Eq)), [a, b]))
    }

    fn not(&mut self, id: ItemId) -> ItemId {
        self.add(Item::func(Box::new(ItemFuncNot), [id]))
    }

    /// `Linear_comp_creator::create`: two rows are compared column by column for `=` and `<=>` (all), `<>` (any).
    pub fn new_comparison(
        &mut self,
        thd: &mut session::Thd,
        op: Functype,
        a: ItemId,
        b: ItemId,
    ) -> Result<ItemId, Reported> {
        if let (ItemKind::Row(x), ItemKind::Row(y)) = (&self[a].kind, &self[b].kind)
            && matches!(op, Functype::Eq | Functype::Equal | Functype::Ne)
        {
            let (x, y) = (x.clone(), y.clone());
            if x.len() != y.len() {
                return Err(thd.my_error(errors::ER_OPERAND_COLUMNS, &[(x.len() as u32).into()]));
            }
            let mut list = Vec::with_capacity(x.len());
            for (a, b) in x.into_iter().zip(y) {
                list.push(self.new_comparison(thd, op, a, b)?);
            }
            return Ok(self.new_cond(op != Functype::Ne, list));
        }
        Ok(self.add(Item::func(Box::new(ItemFuncComparison::new(op)), [a, b])))
    }
}

/// `Item_func_strcmp`
#[derive(Clone, Default)]
pub struct ItemFuncStrcmp(Option<&'static CharsetInfo>);

impl FuncImpl for ItemFuncStrcmp {
    fn func_name(&self) -> &'static str {
        "strcmp"
    }
    fn functype(&self) -> Functype {
        Functype::Strcmp
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_bool();
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.0 = Some(resolve_comparison(cx, self, args, false)?.collation());
        me.max_length = 2;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let cs = self.0.expect("it is resolved");
        let (mut a, mut b) = (Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[0], &mut a)?.is_none() || cx.eval_string_arg(cs, args[1], &mut b)?.is_none() {
            return Ok(None);
        }
        Ok(Some(strings::sortcmp(&a, &b, cs).signum() as i64))
    }
    func_boilerplate!();
}

/// `Item_func_interval`. Its arguments stand in a row in MySQL.
#[derive(Clone, Default)]
pub struct ItemFuncInterval {
    use_decimal_comparison: bool,
    /// The bounds, when all are constants and there are many: they are searched by halving.
    intervals: Option<Vec<Bound>>,
}

#[derive(Clone)]
enum Bound {
    Decimal(MyDecimal),
    Real(f64),
}

impl FuncImpl for ItemFuncInterval {
    fn func_name(&self) -> &'static str {
        "interval"
    }
    fn functype(&self) -> Functype {
        Functype::Interval
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Longlong)?;
        let exact = |t| matches!(t, ItemResult::Decimal | ItemResult::Int);
        self.use_decimal_comparison = exact(cx.result_type(args[0]));
        if args.len() > 8 && args[1..].iter().all(|&a| cx.base(a).const_item()) {
            let mut bounds = Vec::with_capacity(args.len() - 1);
            for &arg in &args[1..] {
                let decimal = self.use_decimal_comparison && exact(cx.result_type(arg));
                let bound = cx.eval_const(&[arg], |cx| {
                    Ok(match decimal {
                        true => cx.val_decimal(arg)?.map(Bound::Decimal),
                        false => cx.val_real(arg)?.map(Bound::Real),
                    })
                })?;
                bounds.extend(bound);
            }
            if bounds.len() == args.len() - 1 {
                self.intervals = Some(bounds);
            }
        }
        me.nullable = false;
        me.max_length = 2;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let (value, dec) = if self.use_decimal_comparison {
            let Some(dec) = cx.val_decimal(args[0])? else {
                return Ok(Some(-1));
            };
            (my_decimal2double(&dec), Some(dec))
        } else {
            let Some(value) = cx.val_real(args[0])? else {
                return Ok(Some(-1));
            };
            (value, None)
        };
        let at_most = |b: &Bound| match (b, &dec) {
            (Bound::Decimal(b), Some(dec)) => my_decimal_cmp(b, dec).is_le(),
            (Bound::Decimal(b), None) => my_decimal2double(b) <= value,
            (Bound::Real(b), _) => *b <= value,
        };
        if let Some(bounds) = &self.intervals {
            // Not `partition_point`: which bound is found is visible when they are not in order.
            let (mut start, mut end) = (0, bounds.len() - 1);
            while start != end {
                let mid = (start + end).div_ceil(2);
                if at_most(&bounds[mid]) {
                    start = mid;
                } else {
                    end = mid - 1;
                }
            }
            return Ok(Some(if at_most(&bounds[start]) { start as i64 + 1 } else { 0 }));
        }
        for (i, &arg) in args[1..].iter().enumerate() {
            let exact = matches!(cx.items[arg].result_type(), ItemResult::Decimal | ItemResult::Int);
            let bound = if dec.is_some() && exact {
                cx.val_decimal(arg)?.map(Bound::Decimal)
            } else {
                cx.val_real(arg)?.map(Bound::Real)
            };
            if bound.is_some_and(|b| !at_most(&b)) {
                return Ok(Some(i as i64));
            }
        }
        Ok(Some(args.len() as i64 - 1))
    }
    func_boilerplate!();
}

/// `Item_func_between`
#[derive(Clone)]
pub struct ItemFuncBetween {
    pub negated: bool,
    pred_level: bool,
    how: BetweenHow,
}

#[derive(Clone, Copy)]
enum BetweenHow {
    /// `ge_cmp`, `le_cmp`: a date among strings.
    DatetimesWithStrings,
    String(&'static CharsetInfo),
    Int,
    Times,
    Dates,
    Datetimes,
    Decimal,
    Real,
}

impl ItemFuncBetween {
    pub fn new(negated: bool) -> ItemFuncBetween {
        ItemFuncBetween {
            negated,
            pred_level: false,
            how: BetweenHow::Real,
        }
    }

    /// `compare_collation`, if texts are compared
    pub fn compare_collation(&self) -> Option<&'static CharsetInfo> {
        match self.how {
            BetweenHow::String(cs) => Some(cs),
            _ => None,
        }
    }

    /// Whether the value lies between the others, from how it compares with each.
    fn result(&self, ge: Option<bool>, le: Option<bool>) -> Option<i64> {
        match (ge, le) {
            (Some(ge), Some(le)) => Some(((ge && le) != self.negated) as i64),
            (Some(false), None) | (None, Some(false)) => Some(self.negated as i64),
            _ => None,
        }
    }
}

impl FuncImpl for ItemFuncBetween {
    bool_func!("between", Between);
    fn apply_is_true(&mut self) {
        self.pred_level = true;
    }
    fn negate(&mut self) -> bool {
        self.negated = !self.negated;
        true
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|o| o.negated == self.negated)
    }
    fn not_null_tables(&self, items: &Items, args: &[ItemId]) -> Option<TableMap> {
        if self.pred_level && !self.negated {
            return None;
        }
        let of = |i: usize| items[args[i]].base.not_null_tables;
        Some(of(0) | of(1) & of(2))
    }
    /// `x BETWEEN a AND a` is `x = a`.
    fn replacement(&self, cx: &mut ResolveContext, _: ItemId, args: &mut [ItemId]) -> Result<Option<Item>, Reported> {
        if self.negated || !cx.base(args[1]).const_item() || !cx.base(args[2]).const_item() {
            return Ok(None);
        }
        let string = |cx: &ResolveContext, a| cx.result_type(a) == ItemResult::String;
        if string(cx, args[1]) && string(cx, args[2]) {
            if cx.view_context_analysis {
                return Ok(None);
            }
            let coll = cx.base(args[0]).collation;
            cx.simplify_string_args(&coll, &mut args[1..])?;
            if !cx.items.eq_by_collation(args[1], args[2], coll.collation) {
                return Ok(None);
            }
        } else if !cx.items.eq(args[1], args[2]) {
            return Ok(None);
        }
        let eq = Item::func(Box::new(ItemFuncComparison::new(Functype::Eq)), [args[0], args[1]]);
        Ok(Some(eq))
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.max_length = 1;
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        let cmp_type = args
            .iter()
            .skip(1)
            .fold(cx.result_type(args[0]), |t, &a| item_cmp_type(t, cx.result_type(a)));
        let coll = if cmp_type == ItemResult::String {
            Some(cx.agg_for_comparison("between", args)?.collation)
        } else {
            None
        };
        cx.reject_geometry_vector("between", args)?;
        cx.unsupported_json_comparison(args, "comparison of JSON in the BETWEEN operator");
        if let Some(coll) = coll {
            let count = |t: &[FieldType]| args.iter().filter(|&&a| t.contains(&cx.base(a).data_type)).count();
            let times = count(&[FieldType::Time]);
            let dates = count(&[FieldType::Date]);
            let datetimes = count(&[FieldType::Datetime, FieldType::Timestamp]);
            self.how = match (times, dates, datetimes) {
                (3, ..) => BetweenHow::Times,
                (_, 3, _) => BetweenHow::Dates,
                _ if times + dates + datetimes == 3 => BetweenHow::Datetimes,
                (_, 0, 0) => BetweenHow::String(coll),
                _ => BetweenHow::DatetimesWithStrings,
            };
            if !matches!(self.how, BetweenHow::String(_)) {
                return Ok(());
            }
        }
        let field = cx.items.field_of(args[0]);
        let mut cmp_type = cmp_type;
        if field.is_some_and(Field::can_be_compared_as_longlong) {
            let first = convert_constant_item(cx, args[0], &mut args[1])?;
            let second = convert_constant_item(cx, args[0], &mut args[2])?;
            let field_type = cx.base(args[0]).data_type;
            if first && second || (first || second) && field_type.is_temporal() {
                cmp_type = ItemResult::Int;
            }
            let moment = |a: &ItemId| cx.base(*a).is_temporal() && cx.base(*a).data_type != FieldType::Year;
            if args.iter().all(moment) {
                self.how = match field_type {
                    FieldType::Time => BetweenHow::Times,
                    FieldType::Date => BetweenHow::Dates,
                    _ => BetweenHow::Datetimes,
                };
                return Ok(());
            }
        }
        self.how = match (cmp_type, coll) {
            (ItemResult::String, Some(coll)) => BetweenHow::String(coll),
            (ItemResult::Int, _) => BetweenHow::Int,
            (ItemResult::Decimal, _) => BetweenHow::Decimal,
            _ => BetweenHow::Real,
        };
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        // All three are evaluated unless the first is NULL.
        macro_rules! compare {
            ($get:expr, $order:expr) => {{
                let get = $get;
                let order = $order;
                let Some(value) = get(cx, args[0])? else {
                    return Ok(None);
                };
                let a = get(cx, args[1])?;
                let b = get(cx, args[2])?;
                let ge = a.map(|a| order(&value, &a) >= Ordering::Equal);
                let le = b.map(|b| order(&value, &b) <= Ordering::Equal);
                Ok(self.result(ge, le))
            }};
        }
        match self.how {
            BetweenHow::DatetimesWithStrings => {
                let cmp = ArgComparator::datetimes();
                let ge = cmp.compare(cx, Functype::Between, false, args[0], args[1])?;
                if ge.is_none() && cx.is_null(args[0])? {
                    return Ok(None);
                }
                let le = cmp.compare(cx, Functype::Between, false, args[0], args[2])?;
                Ok(self.result(ge.map(Ordering::is_ge), le.map(Ordering::is_le)))
            }
            BetweenHow::String(cs) => compare!(
                |cx: &mut EvalContext, id| {
                    let mut s = Buf::new();
                    Ok::<_, Reported>(cx.eval_string_arg(cs, id, &mut s)?.map(|()| s))
                },
                |a: &Buf, b: &Buf| strings::sortcmp(a, b, cs).cmp(&0)
            ),
            BetweenHow::Int => compare!(
                |cx: &mut EvalContext, id: ItemId| {
                    let unsigned = cx.items[id].base.unsigned_flag;
                    let v = cx.val_int(id)?;
                    Ok::<_, Reported>(v.map(|v| if unsigned { v as u64 as i128 } else { v as i128 }))
                },
                i128::cmp
            ),
            BetweenHow::Times => compare!(
                |cx: &mut EvalContext, id| cx.val_time(id),
                |a: &TimeVal, b: &TimeVal| { a.for_comparison().cmp(&b.for_comparison()) }
            ),
            BetweenHow::Dates => compare!(
                |cx: &mut EvalContext, id| cx.val_date(id, 0),
                |a: &DateVal, b: &DateVal| a.for_comparison().cmp(&b.for_comparison())
            ),
            BetweenHow::Datetimes => compare!(|cx: &mut EvalContext, id| cx.val_date_temporal(id), i64::cmp),
            BetweenHow::Decimal => compare!(|cx: &mut EvalContext, id| cx.val_decimal(id), my_decimal_cmp),
            BetweenHow::Real => compare!(|cx: &mut EvalContext, id| cx.val_real(id), |a: &f64, b: &f64| a
                .partial_cmp(b)
                .unwrap_or(Ordering::Equal)),
        }
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(if self.negated { " not between " } else { " between " });
        p.item(args[1]);
        p.text(" and ");
        p.item(args[2]);
        p.text(")");
    }
}

/// The value functions of a function whose value is that of one of its arguments, which `pick` chooses.
macro_rules! picks_an_argument {
    () => {
        fn val_json<'b>(
            &self,
            cx: &mut EvalContext,
            _me: &ItemBase,
            args: &[ItemId],
            buf: &'b mut SqlString,
        ) -> Val<json::JsonWrapper<'b>> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_json(arg, buf),
                None => Ok(None),
            }
        }
        fn val_int(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_int(arg),
                None => Ok(None),
            }
        }
        fn val_real(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_real(arg),
                None => Ok(None),
            }
        }
        fn val_decimal(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_decimal(arg),
                None => Ok(None),
            }
        }
        fn val_date(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_date(arg, flags),
                None => Ok(None),
            }
        }
        fn val_datetime(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_datetime(arg, flags),
                None => Ok(None),
            }
        }
        fn val_time(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
            match self.pick(cx, args)? {
                Some(arg) => cx.val_time(arg),
                None => Ok(None),
            }
        }
        fn base(&self) -> Base {
            Base::Numhybrid
        }
        fn null_on_null(&self) -> bool {
            false
        }
        fn default_data_type(&self) -> FieldType {
            FieldType::Varchar
        }
        func_boilerplate!();
    };
    (with_str) => {
        picks_an_argument!();
        /// A date of the result type is written as one, whatever the argument was; else the argument is read in the collation of the result.
        fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
            match me.data_type {
                FieldType::Datetime | FieldType::Timestamp => Ok(self
                    .val_datetime(cx, me, args, 0)?
                    .map(|dt| cx.datetime_to_string(&dt, me.decimals, out))),
                FieldType::Date => Ok(self.val_date(cx, me, args, 0)?.map(|d| cx.date_to_string(d, out))),
                FieldType::Time => Ok(self
                    .val_time(cx, me, args)?
                    .map(|t| cx.time_to_string(t, me.decimals, out))),
                _ => match self.pick(cx, args)? {
                    Some(arg) => cx.eval_string_arg(me.collation.collation, arg, out),
                    None => Ok(None),
                },
            }
        }
    };
}

/// `Item_func_if`
#[derive(Clone)]
pub struct ItemFuncIf;

impl ItemFuncIf {
    fn pick(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<ItemId> {
        let truth = cx.val_bool(args[0])? == Some(true);
        Ok(Some(args[if truth { 1 } else { 2 }]))
    }
}

impl FuncImpl for ItemFuncIf {
    picks_an_argument!(with_str);
    fn func_name(&self) -> &'static str {
        "if"
    }
    fn functype(&self) -> Functype {
        Functype::If
    }
    fn condition_args(&self) -> std::ops::Range<usize> {
        0..1
    }
    fn typelib_args<'a>(&self, args: &'a [ItemId]) -> &'a [ItemId] {
        &args[1..3]
    }
    fn not_null_tables(&self, items: &Items, args: &[ItemId]) -> Option<TableMap> {
        Some(items[args[1]].base.not_null_tables & items[args[2]].base.not_null_tables)
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Longlong)?;
        if args[1..].iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
            return Ok(());
        }
        self.resolve_type_inner(cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(&args[1..], FieldType::Varchar)?;
        me.nullable = cx.base(args[1]).nullable || cx.base(args[2]).nullable;
        cx.aggregate_type(me, "if", &mut args[1..])
    }
}

/// `Item_func_nullif`
#[derive(Clone, Default)]
pub struct ItemFuncNullif(Option<ArgComparator>);

impl ItemFuncNullif {
    fn pick(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<ItemId> {
        let cmp = self.0.as_ref().expect("it is resolved");
        let equal = cmp.compare(cx, Functype::Nullif, false, args[0], args[1])?;
        Ok((equal != Some(Ordering::Equal)).then_some(args[0]))
    }
}

impl FuncImpl for ItemFuncNullif {
    picks_an_argument!();
    fn func_name(&self) -> &'static str {
        "nullif"
    }
    fn functype(&self) -> Functype {
        Functype::Nullif
    }
    fn result_type(&self, me: &ItemBase) -> ItemResult {
        me.result_type()
    }
    fn typelib_args<'a>(&self, args: &'a [ItemId]) -> &'a [ItemId] {
        &args[0..1]
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if args.iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
            return Ok(());
        }
        self.resolve_type_inner(cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.0 = Some(resolve_comparison(cx, self, args, false)?);
        me.nullable = true;
        me.set_data_type_from_item(cx.base(args[0]));
        Ok(())
    }
    fn val_str(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        match self.pick(cx, args)? {
            Some(arg) => cx.val_str(arg, out),
            None => Ok(None),
        }
    }
}

/// `Item_func_case`. The arguments are WHEN and THEN in turn, then the value after CASE, then that after ELSE.
#[derive(Clone)]
pub struct ItemFuncCase {
    ncases: usize,
    first_expr_num: Option<usize>,
    else_expr_num: Option<usize>,
    cmp_items: [Option<CmpItem>; 5],
}

impl ItemFuncCase {
    /// `cases`: pairs of a condition or value and a result.
    pub fn item(cases: &[(ItemId, ItemId)], first: Option<ItemId>, otherwise: Option<ItemId>) -> Item {
        let mut args: Vec<ItemId> = cases.iter().flat_map(|&(when, then)| [when, then]).collect();
        let ncases = args.len();
        args.extend(first);
        args.extend(otherwise);
        let imp = ItemFuncCase {
            ncases,
            first_expr_num: first.map(|_| ncases),
            else_expr_num: otherwise.map(|_| args.len() - 1),
            cmp_items: Default::default(),
        };
        Item::func(Box::new(imp), args)
    }

    fn pick(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<ItemId> {
        let otherwise = self.else_expr_num.map(|i| args[i]);
        let Some(first) = self.first_expr_num else {
            for i in (0..self.ncases).step_by(2) {
                if cx.val_bool(args[i])? == Some(true) {
                    return Ok(Some(args[i + 1]));
                }
            }
            return Ok(otherwise);
        };
        let first_type = cx.items[args[first]].result_type();
        // The value after CASE is evaluated once for each type it is compared in.
        let mut stored: [Option<Stored>; 5] = Default::default();
        for i in (0..self.ncases).step_by(2) {
            if matches!(cx.items[cx.items.real_item(args[i])].kind, ItemKind::Null) {
                continue;
            }
            let t = item_cmp_type(first_type, cx.items[args[i]].result_type()) as usize;
            let cmp = self.cmp_items[t].as_ref().expect("resolving has made it");
            if stored[t].is_none() {
                let value = cmp.store(cx, args[first])?;
                if matches!(value, Stored::Null) {
                    return Ok(otherwise);
                }
                stored[t] = Some(value);
            }
            let value = stored[t].as_ref().expect("just stored");
            if cmp.eq(cx, value, args[i])? == Some(true) {
                return Ok(Some(args[i + 1]));
            }
        }
        Ok(otherwise)
    }

    /// The arguments the result comes from.
    fn results(&self) -> Vec<usize> {
        let mut results: Vec<usize> = (1..self.ncases).step_by(2).collect();
        results.extend(self.else_expr_num);
        results
    }
}

impl FuncImpl for ItemFuncCase {
    picks_an_argument!(with_str);
    fn func_name(&self) -> &'static str {
        "case"
    }
    fn functype(&self) -> Functype {
        Functype::Case
    }
    fn allowed_arg_cols(&self) -> u32 {
        1
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let mut compared: Vec<ItemId> = (0..self.ncases).step_by(2).map(|i| args[i]).collect();
        compared.extend(self.first_expr_num.map(|i| args[i]));
        cx.param_type_uses_non_param(&compared, FieldType::Varchar)?;
        let results: Vec<ItemId> = self.results().into_iter().map(|i| args[i]).collect();
        if results.iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
            return Ok(());
        }
        cx.param_type_uses_non_param(&results, FieldType::Varchar)?;
        self.resolve_type_inner(cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let places = self.results();
        let mut results: Vec<ItemId> = places.iter().map(|&i| args[i]).collect();
        me.nullable = self.else_expr_num.is_none()
            || args.iter().skip(1).step_by(2).any(|&a| cx.base(a).nullable)
            || self.else_expr_num.is_some_and(|i| cx.base(args[i]).nullable);
        cx.aggregate_type(me, "case", &mut results)?;
        for (&place, &result) in places.iter().zip(&results) {
            args[place] = result;
        }
        let Some(first) = self.first_expr_num else {
            return Ok(());
        };
        let first_type = cx.result_type(args[first]);
        let types = (0..self.ncases)
            .step_by(2)
            .map(|i| item_cmp_type(first_type, cx.result_type(args[i])));
        let types: Vec<ItemResult> = types.collect();
        let mut cs = my_charset_bin;
        if types.contains(&ItemResult::String) {
            let places: Vec<usize> = std::iter::once(first).chain((0..self.ncases).step_by(2)).collect();
            let mut compared: Vec<ItemId> = places.iter().map(|&i| args[i]).collect();
            cs = cx.agg_for_comparison("case", &mut compared)?.collation;
            for (&place, &item) in places.iter().zip(&compared) {
                args[place] = item;
            }
        }
        for (&t, i) in types.iter().zip((0..).step_by(2)) {
            self.cmp_items[t as usize].get_or_insert(CmpItem::new(cx, t, args[first], cs));
            cx.items[args[i as usize]].base.cmp_context = Some(t);
        }
        Ok(())
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(case ");
        if let Some(first) = self.first_expr_num {
            p.item(args[first]);
            p.text(" ");
        }
        for i in (0..self.ncases).step_by(2) {
            p.text("when ");
            p.item(args[i]);
            p.text(" then ");
            p.item(args[i + 1]);
            p.text(" ");
        }
        if let Some(i) = self.else_expr_num {
            p.text("else ");
            p.item(args[i]);
            p.text(" ");
        }
        p.text("end)");
    }
}

/// `Item_func_coalesce`, `Item_func_ifnull` and `Item_func_any_value`, which is a COALESCE of one argument.
#[derive(Clone)]
pub struct ItemFuncCoalesce(pub &'static str);

impl ItemFuncCoalesce {
    fn first<T>(
        &self,
        cx: &mut EvalContext,
        args: &[ItemId],
        mut get: impl FnMut(&mut EvalContext, ItemId) -> Val<T>,
    ) -> Val<T> {
        for &arg in args {
            if let Some(v) = get(cx, arg)? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }
}

impl FuncImpl for ItemFuncCoalesce {
    fn func_name(&self) -> &'static str {
        self.0
    }
    fn functype(&self) -> Functype {
        match self.0 {
            "any_value" => Functype::AnyValue,
            _ => Functype::Coalesce,
        }
    }
    fn keeps_data_type(&self) -> bool {
        self.0 == "ifnull"
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    fn default_data_type(&self) -> FieldType {
        FieldType::Varchar
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if args.iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
            return Ok(());
        }
        self.resolve_type_inner(cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        cx.aggregate_type(me, self.0, args)?;
        if args.iter().any(|&a| !cx.base(a).nullable) {
            me.nullable = false;
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        self.first(cx, args, |cx, a| cx.val_int(a))
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        self.first(cx, args, |cx, a| cx.val_real(a))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        self.first(cx, args, |cx, a| cx.val_decimal(a))
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        self.first(cx, args, |cx, a| cx.val_date(a, flags))
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        self.first(cx, args, |cx, a| cx.val_time(a))
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        self.first(cx, args, |cx, a| cx.val_datetime(a, flags))
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        self.first(cx, args, |cx, a| cx.eval_string_arg(me.collation.collation, a, out))
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _me: &ItemBase,
        args: &[ItemId],
        buf: &'b mut SqlString,
    ) -> Val<json::JsonWrapper<'b>> {
        let (&last, before) = args.split_last().expect("it has arguments");
        for &arg in before {
            if let Some(v) = cx.val_json(arg, buf)? {
                return Ok(v.into_owned());
            }
        }
        cx.val_json(last, buf)
    }
    func_boilerplate!();
}

/// `Item_func_in`
pub struct ItemFuncIn {
    pub negated: bool,
    pred_level: bool,
    /// `left_result_type`: of the left operand when it was resolved. What is put in its place later may have another.
    left_type: ItemResult,
    /// `cmp_collation`, if texts are compared
    collation: Option<&'static CharsetInfo>,
    cmp_items: [Option<CmpItem>; 5],
    /// `m_const_array`: the list sorted, when it is constant and of one type. It is filled on the first use if its values are known
    /// only in the execution.
    bisect: Option<InVector>,
    filled: RefCell<Option<Filled>>,
    dep_subq_in_list: Cell<bool>,
}

impl Clone for ItemFuncIn {
    fn clone(&self) -> ItemFuncIn {
        // A copy stays resolved; only the sorted list is made again on the first use.
        ItemFuncIn {
            negated: self.negated,
            pred_level: self.pred_level,
            left_type: self.left_type,
            collation: self.collation,
            cmp_items: self.cmp_items.clone(),
            bisect: self.bisect,
            filled: RefCell::new(None),
            dep_subq_in_list: self.dep_subq_in_list.clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum InVector {
    String(&'static CharsetInfo),
    Int,
    Real,
    Decimal,
    Time,
    Date,
    Datetime,
}

enum Values {
    String(Vec<SqlString>),
    Int(Vec<i128>),
    Real(Vec<f64>),
    Decimal(Vec<MyDecimal>),
}

struct Filled {
    values: Values,
    have_null: bool,
}

impl InVector {
    fn value(self, cx: &mut EvalContext, id: ItemId, warn_item: ItemId) -> Val<i128> {
        Ok(match self {
            InVector::Int => {
                let unsigned = cx.items[id].base.unsigned_flag;
                let v = cx.val_int(id)?;
                v.map(|v| if unsigned { v as u64 as i128 } else { v as i128 })
            }
            InVector::Time => cx.val_time(id)?.map(|t| t.for_comparison() as i128),
            InVector::Date => cx.val_date(id, 0)?.map(|d| d.for_comparison() as i128),
            _ => cx.get_datetime_value(id, warn_item)?.map(i128::from),
        })
    }

    /// `In_vector::fill`
    fn fill(self, cx: &mut EvalContext, args: &[ItemId]) -> Result<Filled, Reported> {
        let list = &args[1..];
        let values = match self {
            InVector::String(cs) => {
                let mut v = Vec::with_capacity(list.len());
                for &id in list {
                    let mut s = SqlString::default();
                    if cx.eval_string_arg(cs, id, &mut s)?.is_some() {
                        v.push(s);
                    }
                }
                v.sort_by(|a, b| strings::sortcmp(a, b, cs).cmp(&0));
                Values::String(v)
            }
            InVector::Real => {
                let mut v = Vec::with_capacity(list.len());
                for &id in list {
                    v.extend(cx.val_real(id)?);
                }
                v.sort_by(f64::total_cmp);
                Values::Real(v)
            }
            InVector::Decimal => {
                let mut v = Vec::with_capacity(list.len());
                for &id in list {
                    v.extend(cx.val_decimal(id)?);
                }
                v.sort_by(my_decimal_cmp);
                Values::Decimal(v)
            }
            _ => {
                let mut v = Vec::with_capacity(list.len());
                for &id in list {
                    let value = self.value(cx, id, args[0])?;
                    v.extend(cx.zero_if_not_null(id, value)?);
                }
                v.sort_unstable();
                Values::Int(v)
            }
        };
        let used = match &values {
            Values::String(v) => v.len(),
            Values::Int(v) => v.len(),
            Values::Real(v) => v.len(),
            Values::Decimal(v) => v.len(),
        };
        Ok(Filled {
            values,
            have_null: used < list.len(),
        })
    }

    /// `find_item`: `None` when the value is NULL. An empty list is not searched, and the value not evaluated.
    fn find(self, cx: &mut EvalContext, filled: &Filled, id: ItemId) -> Val<bool> {
        Ok(match &filled.values {
            Values::String(v) => {
                let InVector::String(cs) = self else {
                    unreachable!("strings are found as strings");
                };
                let mut s = Buf::new();
                let some = cx.eval_string_arg(cs, id, &mut s)?;
                some.map(|()| v.binary_search_by(|x| strings::sortcmp(x, &s, cs).cmp(&0)).is_ok())
            }
            Values::Int(v) => {
                let found = self.value(cx, id, id)?.map(|x| v.binary_search(&x).is_ok());
                return cx.zero_if_not_null(id, found);
            }
            Values::Real(v) => {
                let order = |a: &f64, b: &f64| a.partial_cmp(b).unwrap_or(Ordering::Less);
                cx.val_real(id)?.map(|x| v.binary_search_by(|y| order(y, &x)).is_ok())
            }
            Values::Decimal(v) => {
                let x = cx.val_decimal(id)?;
                x.map(|x| v.binary_search_by(|y| my_decimal_cmp(y, &x)).is_ok())
            }
        })
    }
}

impl ItemFuncIn {
    pub fn new(negated: bool) -> ItemFuncIn {
        ItemFuncIn {
            negated,
            pred_level: false,
            left_type: ItemResult::String,
            collation: None,
            cmp_items: Default::default(),
            bisect: None,
            filled: RefCell::new(None),
            dep_subq_in_list: Cell::new(false),
        }
    }

    pub fn compare_collation(&self) -> Option<&'static CharsetInfo> {
        self.collation
    }

    /// The list has a subquery that depends on the outer row.
    pub fn dep_subq_in_list(&self) -> bool {
        self.dep_subq_in_list.get()
    }
}

impl FuncImpl for ItemFuncIn {
    bool_func!("in", In);
    fn allowed_arg_cols(&self) -> u32 {
        0
    }
    fn apply_is_true(&mut self) {
        self.pred_level = true;
    }
    fn negate(&mut self) -> bool {
        self.negated = !self.negated;
        true
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|o| o.negated == self.negated)
    }
    fn not_null_tables(&self, items: &Items, args: &[ItemId]) -> Option<TableMap> {
        if self.pred_level && self.negated {
            return None;
        }
        let list = args[1..].iter().fold(!0, |t, &a| t & items[a].base.not_null_tables);
        Some(list | items[args[0]].base.not_null_tables)
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.max_length = 1;
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        let left_type = cx.result_type(args[0]);
        *self = ItemFuncIn {
            pred_level: self.pred_level,
            left_type,
            ..ItemFuncIn::new(self.negated)
        };
        // `collect_cmp_types`
        let mut types: Vec<ItemResult> = Vec::new();
        for &arg in &args[1..] {
            let t = item_cmp_type(left_type, cx.result_type(arg));
            cx.items[arg].base.cmp_context = Some(t);
            if matches!(cx.items[arg].kind, ItemKind::Null) {
                continue;
            }
            if t == ItemResult::Row {
                check_row_types(cx, args[0], arg)?;
            }
            if !types.contains(&t) {
                types.push(t);
            }
        }
        if types.is_empty() {
            types.push(left_type);
        }
        let mut values_are_const = true;
        let mut need_populate = false;
        let mut compare_as_json = cx.base(args[0]).data_type == FieldType::Json;
        for &arg in &args[1..] {
            compare_as_json |= cx.base(arg).data_type == FieldType::Json;
            if !cx.base(arg).const_for_execution() {
                values_are_const = false;
                let real = cx.items.real_item(arg);
                self.dep_subq_in_list
                    .set(matches!(cx.items[real].kind, ItemKind::Subselect(_)));
                break;
            }
            need_populate |= !cx.base(arg).const_item();
        }
        if compare_as_json {
            args[1..].iter().for_each(|&arg| cx.mark_json_as_scalar(arg));
            for t in types {
                self.cmp_items[t as usize] = Some(match t {
                    ItemResult::Row => CmpItem::new(cx, t, args[0], my_charset_bin),
                    _ => CmpItem::Json,
                });
            }
            return Ok(());
        }
        if types == [ItemResult::Row] {
            let columns = |&a: &ItemId| (0..cx.items.cols(a) as usize).map(move |i| (a, i));
            let mut elements = args.iter().flat_map(columns);
            if elements.any(|(a, i)| cx.base(cx.items.element_index(a, i)).data_type == FieldType::Json) {
                let args = ["comparison of JSON within a ROW in the IN operator".into()];
                cx.thd
                    .push_warning(session::Severity::Warning, errors::ER_NOT_SUPPORTED_YET, &args);
            }
        }
        let mut cs = my_charset_bin;
        if types.contains(&ItemResult::String) {
            cs = cx.agg_for_comparison("in", args)?.collation;
            self.collation = Some(cs);
        }
        let mut cmp_type = types[0];
        let mut temporal: Option<(FieldType, ItemId)> = None;
        let one_type = types.len() == 1;
        if types.len() == 1 {
            let is_datetime = |t| matches!(t, FieldType::Datetime | FieldType::Timestamp);
            match cmp_type {
                ItemResult::String => {
                    for &arg in &*args {
                        let t = cx.base(arg).data_type;
                        if !t.is_temporal() {
                            continue;
                        }
                        temporal = Some(match temporal {
                            None => (t, arg),
                            Some((of, item)) if of != t => {
                                let keep = is_datetime(cx.base(item).data_type);
                                (FieldType::Datetime, if keep { item } else { arg })
                            }
                            Some(same) => same,
                        });
                    }
                }
                ItemResult::Real if cx.base(args[0]).is_temporal() => {
                    cmp_type = ItemResult::String;
                    temporal = Some((cx.base(args[0]).data_type, args[0]));
                }
                ItemResult::Real if cx.base(args[0]).data_type == FieldType::Longlong => {
                    // Without a column on the left MySQL takes the constants for integers here, whatever they are.
                    let mut consts_are_integer = true;
                    if cx.items.field_of(args[0]).is_some() {
                        let (column, list) = args.split_first_mut().expect("IN has operands");
                        for arg in list {
                            if convert_constant_item(cx, *column, arg)? {
                                let t = item_cmp_type(left_type, cx.result_type(*arg));
                                if !types.contains(&t) {
                                    types.push(t);
                                }
                            }
                            consts_are_integer &= cx.base(*arg).data_type.is_integer();
                        }
                    }
                    if values_are_const && consts_are_integer {
                        cmp_type = ItemResult::Int;
                    }
                }
                _ => {}
            }
            if let Some((t @ FieldType::Timestamp, _)) = &mut temporal {
                *t = FieldType::Datetime;
            }
        }
        if one_type && values_are_const && cmp_type != ItemResult::Row {
            self.bisect = Some(match (cmp_type, temporal) {
                (ItemResult::String, Some((FieldType::Time, _))) => InVector::Time,
                (ItemResult::String, Some((FieldType::Date, _))) => InVector::Date,
                (ItemResult::String, Some((FieldType::Datetime, _))) => InVector::Datetime,
                (ItemResult::String, _) => InVector::String(cs),
                (ItemResult::Int, _) => InVector::Int,
                (ItemResult::Decimal, _) => InVector::Decimal,
                _ => InVector::Real,
            });
            if !need_populate && !cx.view_context_analysis {
                let bisect = self.bisect.expect("just set");
                let filled = cx.eval_const(&args[1..], |cx| bisect.fill(cx, args))?;
                self.filled = RefCell::new(Some(filled));
            }
            return Ok(());
        }
        // shortcut: MySQL sorts a constant list of rows too; here they are compared one by one, which only lasts longer.
        for t in types {
            self.cmp_items[t as usize] = Some(match (t, temporal) {
                (ItemResult::String, Some((_, item))) => CmpItem::temporal(cx, item),
                _ => CmpItem::new(cx, t, args[0], cs),
            });
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if let Some(vector) = self.bisect {
            if self.filled.borrow().is_none() {
                let filled = vector.fill(cx, args)?;
                *self.filled.borrow_mut() = Some(filled);
            }
            let filled = self.filled.borrow();
            let filled = filled.as_ref().expect("just filled");
            return Ok(match vector.find(cx, filled, args[0])? {
                None => None,
                Some(false) if filled.have_null => None,
                Some(found) => Some((found != self.negated) as i64),
            });
        }
        let is_null = |cx: &EvalContext, id| matches!(cx.items[cx.items.real_item(id)].kind, ItemKind::Null);
        if is_null(cx, args[0]) {
            return Ok(None);
        }
        let left_type = self.left_type;
        let mut have_null = false;
        let mut stored: [Option<Stored>; 5] = Default::default();
        for &arg in &args[1..] {
            if is_null(cx, arg) {
                have_null = true;
                continue;
            }
            let t = item_cmp_type(left_type, cx.items[arg].result_type()) as usize;
            let cmp = self.cmp_items[t].as_ref().expect("resolving has made it");
            if stored[t].is_none() {
                stored[t] = Some(cmp.store(cx, args[0])?);
            }
            match cmp.eq(cx, stored[t].as_ref().expect("just stored"), arg)? {
                Some(true) => return Ok(Some(!self.negated as i64)),
                Some(false) => {}
                None => have_null = true,
            }
        }
        Ok((!have_null).then_some(self.negated as i64))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(if self.negated { " not in (" } else { " in (" });
        p.args(&args[1..]);
        p.text("))");
    }
}

/// `row_types_are_compatible`
fn check_row_types(cx: &mut ResolveContext, a: ItemId, b: ItemId) -> Result<(), Reported> {
    let n = cx.items.cols(a);
    cx.check_cols(b, n)?;
    for i in 0..n as usize {
        let (x, y) = (cx.items.element_index(a, i), cx.items.element_index(b, i));
        let cols = cx.items.cols(x);
        cx.check_cols(y, cols)?;
        if cx.result_type(x) == ItemResult::Row {
            check_row_types(cx, x, y)?;
        }
    }
    Ok(())
}

/// `Item_func_isnull`, `Item_func_isnotnull`
#[derive(Clone)]
pub struct ItemFuncIsnull {
    negated: bool,
    /// `abort_on_null`: false and unknown are the same where it stands.
    abort_on_null: bool,
    /// The answer, when it is known before the execution.
    cached_value: Option<bool>,
}

impl ItemFuncIsnull {
    pub fn new(negated: bool) -> ItemFuncIsnull {
        ItemFuncIsnull {
            negated,
            abort_on_null: false,
            cached_value: None,
        }
    }
}

impl FuncImpl for ItemFuncIsnull {
    bool_func!();
    fn func_name(&self) -> &'static str {
        if self.negated { "isnotnull" } else { "isnull" }
    }
    fn functype(&self) -> Functype {
        if self.negated {
            Functype::Isnotnull
        } else {
            Functype::Isnull
        }
    }
    fn allowed_arg_cols(&self) -> u32 {
        if self.negated { 1 } else { 0 }
    }
    fn null_on_null(&self) -> bool {
        // A row where the table is all NULL satisfies IS NULL, and does not satisfy IS NOT NULL.
        self.negated && self.abort_on_null
    }
    fn apply_is_true(&mut self) {
        self.abort_on_null = true;
    }
    fn used_tables(&self, items: &Items, _me: &ItemBase, args: &[ItemId], gathered: TableMap) -> TableMap {
        if !self.negated && !items[args[0]].base.nullable {
            return 0;
        }
        gathered
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = false;
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        self.cached_value = None;
        if self.negated {
            return Ok(());
        }
        if !cx.base(args[0]).nullable {
            me.used_tables = 0;
            self.cached_value = Some(false);
        } else if cx.may_evaluate_const(args[0]) {
            self.cached_value = Some(cx.eval_const(&[args[0]], |cx| cx.is_null(args[0]))?);
        }
        Ok(())
    }
    /// `Item_func_isnull::fix_fields`: a zero date counts as NULL where a condition asks for `date_column IS NULL`, and `auto_increment_column
    /// IS NULL` finds the row that was inserted last. ODBC clients want both.
    fn replacement(&self, cx: &mut ResolveContext, me: ItemId, args: &mut [ItemId]) -> Result<Option<Item>, Reported> {
        let ItemKind::Field(_) = cx.items[args[0]].kind else {
            return Ok(None);
        };
        let Some(field) = cx.items.field_of(args[0]).filter(|_| !self.negated) else {
            return Ok(None);
        };
        let zero_dates = matches!(field.field_type(), FieldType::Date | FieldType::Datetime) && !field.is_nullable();
        let last_insert_id = cx.thd.variables.option_bits & session::query_options::OPTION_AUTO_IS_NULL != 0
            && field.flags & handler::AUTO_INCREMENT_FLAG != 0
            && !cx.base(args[0]).nullable;
        if zero_dates && cx.in_ands && cx.names.in_condition() {
            let zero = cx.items.add(Item::int(0, false, 21));
            let eq = Item::func(Box::new(ItemFuncComparison::new(Functype::Eq)), [args[0], zero]);
            if !cx.names.is_outer_field(cx.items, args[0]) {
                return Ok(Some(eq));
            }
            let eq = cx.items.add(eq);
            let or = cx.items.new_cond(false, vec![eq, me]);
            return Ok(Some(cx.items.take(or)));
        }
        if last_insert_id && cx.names.is_where_cond(me) {
            let last = cx.items.add(Item::func(Box::new(ItemFuncLastInsertId), []));
            let eq = ItemFuncComparison::new(Functype::Eq);
            return Ok(Some(Item::func(Box::new(eq), [args[0], last])));
        }
        Ok(None)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let null = match self.cached_value {
            Some(v) => v,
            None => cx.is_null(args[0])?,
        };
        Ok(Some((null != self.negated) as i64))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(if self.negated { " is not null)" } else { " is null)" });
    }
}

/// `Item_is_not_null_test`: added to a query of IN; it tells the subquery `owner` that a NULL was among its rows.
#[derive(Clone)]
pub struct ItemIsNotNullTest(pub ItemId);

impl FuncImpl for ItemIsNotNullTest {
    bool_func!("<is_not_null_test>", Isnotnulltest);
    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, me: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        me.nullable = false;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let null = cx.is_null(args[0])?;
        if null && let ItemKind::Subselect(s) = &cx.items[self.0].kind {
            s.was_null.set(true);
        }
        Ok(Some(!null as i64))
    }
}

/// `Item_func_not_all`, and with `is_nop` `Item_func_nop_all`: around what became of ALL and ANY, whose value without rows is no comparison's.
#[derive(Clone)]
pub struct ItemFuncNotAll {
    pub is_nop: bool,
    /// `test_sum_item`, `test_sub_item`: the subquery that gives the smallest or largest row.
    pub scalar: Option<ItemId>,
    /// It does so by MIN() or MAX(), which give NULL for no row.
    pub of_aggregate: bool,
}

impl ItemFuncNotAll {
    pub fn new(is_nop: bool) -> ItemFuncNotAll {
        ItemFuncNotAll {
            is_nop,
            scalar: None,
            of_aggregate: false,
        }
    }

    /// `empty_underlying_subquery`
    fn has_no_rows(&self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let Some(scalar) = self.scalar else {
            return Ok(false);
        };
        if !self.is_nop {
            // With NULL on the left nobody has asked it yet.
            cx.bring_value(scalar)?;
        }
        Ok(match &cx.items[scalar].kind {
            ItemKind::Subselect(s) => {
                let is_null = matches!(s.row.borrow().first(), Some(CachedValue::Null) | None);
                !s.has_rows.get() || self.of_aggregate && is_null
            }
            _ => false,
        })
    }
}

impl FuncImpl for ItemFuncNotAll {
    fn func_name(&self) -> &'static str {
        if self.is_nop { "<nop>" } else { "<not>" }
    }
    fn functype(&self) -> Functype {
        if self.is_nop {
            Functype::Unknown
        } else {
            Functype::NotAll
        }
    }
    bool_func!();
    fn apply_is_true(&mut self) {}
    fn not_null_tables(&self, _: &Items, _: &[ItemId]) -> Option<TableMap> {
        (!self.is_nop).then_some(0)
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, _: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let value = cx.val_bool(args[0])?;
        if self.has_no_rows(cx)? {
            return Ok(Some(i64::from(!self.is_nop)));
        }
        Ok(value.map(|v| (v == self.is_nop) as i64))
    }
}

/// `Item_func_like`; the third argument is that of ESCAPE.
#[derive(Clone)]
pub struct ItemFuncLike {
    collation: Option<&'static CharsetInfo>,
    escape: Cell<Option<u32>>,
    escape_is_const: bool,
}

impl Default for ItemFuncLike {
    fn default() -> ItemFuncLike {
        ItemFuncLike {
            collation: None,
            escape: Cell::new(None),
            escape_is_const: false,
        }
    }
}

impl ItemFuncLike {
    pub fn compare_collation(&self) -> Option<&'static CharsetInfo> {
        self.collation
    }

    /// `escape()`, once it is known.
    pub fn escape(&self) -> Option<u32> {
        self.escape.get()
    }

    /// `eval_escape_clause`
    fn eval_escape_clause(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<u32, Reported> {
        let no_backslash = cx.thd.variables.sql_mode & session::MODE_NO_BACKSLASH_ESCAPES != 0;
        let Some(&item) = args.get(2) else {
            return Ok(if no_backslash { 0 } else { b'\\' as u32 });
        };
        let mut text = SqlString::default();
        if cx.val_str(item, &mut text)?.is_none() {
            return Ok(b'\\' as u32);
        }
        let wrong = |cx: &mut EvalContext| cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &["ESCAPE".into()]);
        if text.is_empty() {
            return if no_backslash { Err(wrong(cx)) } else { Ok(0) };
        }
        if text.numchars() > 1 {
            return Err(wrong(cx));
        }
        let cs = self.collation.expect("it is resolved");
        if cs.use_mb() {
            let (read, wc) = text.charset().mb_wc(text.as_bytes());
            return if read <= 0 { Err(wrong(cx)) } else { Ok(wc) };
        }
        if text.needs_conversion(Some(cs)) {
            let mut converted = SqlString::default();
            converted.copy_converted(text.as_bytes(), text.charset(), cs);
            return converted.as_bytes().first().map(|&b| b as u32).ok_or_else(|| wrong(cx));
        }
        Ok(text.as_bytes()[0] as u32)
    }
}

impl FuncImpl for ItemFuncLike {
    bool_func!("like", Like);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.max_length = 1;
        let coll = cx.agg_for_comparison("like", args)?;
        self.collation = Some(coll.collation);
        let to = TypeProperties {
            data_type: FieldType::Varchar,
            unsigned_flag: false,
            collation: DTCollation::new(coll.collation, Derivation::Coercible),
        };
        for &arg in &*args {
            cx.propagate_type(arg, to)?;
        }
        cx.reject_geometry_vector("like", args)?;
        for &arg in &*args {
            cx.items[arg].base.cmp_context = Some(ItemResult::String);
        }
        if let Some(&escape) = args.get(2)
            && !cx.base(escape).const_for_execution()
        {
            return Err(cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &["ESCAPE".into()]));
        }
        self.escape_is_const = args.get(2).is_none_or(|&e| cx.base(e).const_item());
        self.escape.set(None);
        if self.escape_is_const && !cx.view_context_analysis {
            let escape = cx.eval_const(args.get(2..).unwrap_or_default(), |cx| {
                self.eval_escape_clause(cx, args)
            })?;
            self.escape.set(Some(escape));
        }
        let field = cx.items.real_item(args[0]);
        if matches!(&cx.items[field].kind, ItemKind::Field(f) if f.can_use_prefix_key) {
            let mut pattern = None;
            if let Some(escape) = self.escape.get()
                && cx.may_evaluate_const(args[1])
            {
                let mut text = SqlString::default();
                if cx
                    .eval_const(&[args[1]], |cx| cx.val_str(args[1], &mut text))?
                    .is_none()
                {
                    return Ok(());
                }
                let (candidate, length, open_ended) =
                    my_is_prefixidx_cand(text.charset(), text.as_bytes(), escape as i32, b'%'.into());
                pattern = candidate.then_some((length, open_ended));
            }
            cx.names.check_covering_prefix_keys(cx.items, cx.tables, field, pattern);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let escape = match self.escape.get() {
            Some(e) => e,
            None => {
                let e = self.eval_escape_clause(cx, args)?;
                self.escape.set(Some(e));
                e
            }
        };
        let cs = self.collation.expect("it is resolved");
        let (mut text, mut pattern) = (Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[0], &mut text)?.is_none()
            || cx.eval_string_arg(cs, args[1], &mut pattern)?.is_none()
        {
            return Ok(None);
        }
        let wild = |c: u8| if escape == c as u32 { -1 } else { c as i32 };
        let differs = cs.wildcmp(
            text.as_bytes(),
            pattern.as_bytes(),
            escape as i32,
            wild(b'_'),
            wild(b'%'),
        );
        Ok(Some((differs == 0) as i64))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(" like ");
        p.item(args[1]);
        if let Some(&escape) = args.get(2) {
            p.text(" escape ");
            p.item(escape);
        }
        p.text(")");
    }
}

/// `Item_func_xor`, of conditions (`Items::make_condition`).
#[derive(Clone)]
pub struct ItemFuncXor;

impl FuncImpl for ItemFuncXor {
    bool_func!("xor", Xor);
    fn notation(&self) -> Notation {
        Notation::Operator
    }
    fn resolve_type(&mut self, cx: &mut ResolveContext, _: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut result = false;
        for &arg in args {
            match cx.val_int(arg)? {
                Some(v) => result ^= v != 0,
                None => return Ok(None),
            }
        }
        Ok(Some(result as i64))
    }
}

/// `Item_func_trig_cond`: `<if>(note, x, true)`. While `active` is off the condition holds: it is not to be tested yet for this row of an outer join.
#[derive(Clone)]
pub struct ItemFuncTrigCond {
    /// `trig_var`: who made the condition turns it.
    pub active: Cell<bool>,
    pub trig_type: TrigType,
    /// `m_idx`: the first inner table of the outer join it belongs to, by its place in the plan.
    pub idx: usize,
    /// `add_trig_func_tables`: the inner tables of that join, or those outside. Their rows decide, so it is no constant.
    pub tables: TableMap,
    /// The subquery and the column of its left operand that turn it instead (`get_cond_guard`).
    pub guard: Option<(ItemId, usize)>,
    /// What `print` says about the reason.
    pub note: String,
}

/// `Item_func_trig_cond::enum_trig_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrigType {
    /// The inner row is not the one of NULLs.
    IsNotNullCompl,
    /// An inner row has matched already.
    FoundMatch,
    /// The left operand of a subquery's IN is not NULL.
    OuterFieldIsNotNull,
}

impl FuncImpl for ItemFuncTrigCond {
    bool_func!("trigcond", TrigCond);
    fn initial_pseudo_tables(&self) -> TableMap {
        self.tables
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, _: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let active = match self.guard {
            Some((subquery, col)) => match &cx.items[subquery].kind {
                ItemKind::Subselect(s) => s.guards[col].get(),
                _ => true,
            },
            None => self.active.get(),
        };
        if active { cx.val_int(args[0]) } else { Ok(Some(1)) }
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("<if>(");
        p.text(&self.note);
        p.text(", ");
        p.item(args[0]);
        p.text(", true)");
    }
}

impl Items {
    /// `item_multi_eq`: whether the column is one of a multiple equality.
    pub fn multi_eq_contains(&self, multi_eq: ItemId, field: ItemId) -> bool {
        let ItemKind::Func(f) = &self[multi_eq].kind else {
            return false;
        };
        f.args.iter().any(|&a| self.eq(a, field))
    }
}

/// `Item_multi_eq`: these columns, its arguments, are all equal, and to `const_arg` if there is one.
#[derive(Clone, Default)]
pub struct ItemMultiEq {
    pub const_arg: Option<ItemId>,
    /// `m_always_false`: it was said to be equal to two different constants.
    pub always_false: bool,
    cmp: Vec<ArgComparator>,
}

impl ItemMultiEq {
    pub fn with(const_arg: Option<ItemId>, always_false: bool) -> ItemMultiEq {
        ItemMultiEq {
            const_arg,
            always_false,
            cmp: Vec::new(),
        }
    }
}

impl FuncImpl for ItemMultiEq {
    bool_func!("multiple equal", MultiEq);
    fn resolve_type(&mut self, cx: &mut ResolveContext, _: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        self.cmp.clear();
        let mut args = args.to_vec();
        let Some(first) = self.const_arg.or(args.first().copied()) else {
            return Ok(());
        };
        for arg in &mut args {
            let mut first = first;
            self.cmp.push(ArgComparator::new(cx, "=", &mut first, arg)?);
        }
        Ok(())
    }
    fn used_tables(&self, _: &Items, _: &ItemBase, _: &[ItemId], gathered: TableMap) -> TableMap {
        if self.always_false { 0 } else { gathered }
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if self.always_false {
            return Ok(Some(0));
        }
        let Some(first) = self.const_arg.or(args.first().copied()) else {
            return Ok(Some(1));
        };
        for (cmp, &arg) in self.cmp.iter().zip(args) {
            match cmp.compare(cx, Functype::MultiEq, false, first, arg)? {
                Some(Ordering::Equal) => {}
                Some(_) => return Ok(Some(0)),
                None => return Ok(None),
            }
        }
        Ok(Some(1))
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<Self>();
        other.is_some_and(|o| o.const_arg == self.const_arg)
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        if self.always_false {
            return p.text("false");
        }
        p.text("multiple equal(");
        if let Some(c) = self.const_arg {
            p.item(c);
            p.text(", ");
        }
        for (i, &arg) in args.iter().enumerate() {
            if i > 0 {
                p.text(", ");
            }
            p.item(arg);
        }
        p.text(")");
    }
}
