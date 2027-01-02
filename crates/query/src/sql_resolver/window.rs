// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/window.cc (setup_windows1, setup_windows2 and what they call), sql/item_sum.cc (check_wf_semantics1 and 2).

//! Windows of a query block: what each inherits, by what its rows are sorted, where its frames end, and what its functions need.

use crate::sql_lex::*;
use crate::*;
use errors::*;
use handler::{FieldType, ItemResult};
use item::item_func::{ItemFuncMinus, ItemFuncPlus};
use item::item_timefunc::{ItemFuncAddInterval, get_interval_value};
use item::item_window::{ItemWindowFunction, NullTreatment, WindowFunctionKind};
use item::*;
use parser::{WindowBorderType, WindowFrameUnit};
use session::{Reported, Severity};

/// `kMaxWindows`
const MAX_WINDOWS: usize = 127;

impl Window {
    /// `printable_name`
    pub fn printable_name(&self) -> String {
        match &self.name {
            Some(name) => String::from_utf8_lossy(name).into_owned(),
            None => "<unnamed window>".into(),
        }
    }

    pub fn frame(&self) -> &WindowFrame {
        self.frame.as_ref().expect("every window has one")
    }

    fn border_mut(&mut self, is_to: bool) -> &mut WindowBorder {
        let frame = self.frame.as_mut().expect("every window has one");
        if is_to { &mut frame.to } else { &mut frame.from }
    }

    /// The frame has every row of the partition.
    pub fn static_aggregates(&self) -> bool {
        let frame = self.frame();
        frame.from.border_type == WindowBorderType::UnboundedPreceding
            && frame.to.border_type == WindowBorderType::UnboundedFollowing
    }
}

impl Lex {
    /// Whether MySQL goes through each frame anew: `!(static_aggregates || row_optimizable || range_optimizable)`.
    /// Here the functions whose rows it cannot take back decide that, though the iterator does it for others, too.
    pub fn recomputes_frames(&self, items: &Items, window: u32) -> bool {
        use Sumfunctype::*;
        let w = &self.windows[window as usize];
        if w.static_aggregates() {
            return false;
        }
        let order = self.effective_order(window, false).first().map(|o| items.slot(o.item));
        let bounded = w.frame().from.border_type != WindowBorderType::UnboundedPreceding;
        w.functions.iter().any(|&id| {
            let ItemKind::Sum(sum) = &items[id].kind else {
                return false;
            };
            match sum.functype {
                Min | Max => !order.is_some_and(|o| items.eq(items.real_item(o), items.real_item(sum.args[0]))),
                Sum | Avg => bounded && items[id].base.data_type == FieldType::Double,
                Variance | Std => bounded,
                GroupConcat | JsonObjectagg | JsonArrayagg => true,
                _ => false,
            }
        })
    }

    /// `effective_partition_by`, `effective_order_by`: its own, or that of the window it inherits from.
    pub fn effective_order(&self, window: u32, partition: bool) -> &[Order] {
        let mut w = &self.windows[window as usize];
        loop {
            let own = if partition { &w.partition_by } else { &w.order_by };
            match w.ancestor {
                Some(ancestor) if own.is_empty() => w = &self.windows[ancestor as usize],
                _ => return own,
            }
        }
    }
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl Resolver<'_> {
    fn window_error(&mut self, code: u32, window: u32) -> Reported {
        let name = self.lex.windows[window as usize].printable_name();
        self.thd.my_error(code, &[name.as_str().into()])
    }

    /// Finds the functions of each window; `OVER w` means the window of that name (`resolve_reference`).
    pub(super) fn resolve_window_references(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let windows = self.lex[block].windows.clone();
        let mut functions = Vec::new();
        let b = &self.lex[block];
        let (hidden, shown): (Vec<ItemId>, Vec<ItemId>) = b.fields.iter().partition(|&&f| self.items[f].base.hidden);
        for root in shown.into_iter().chain(hidden).chain(b.qualify_cond) {
            self.items.walk(root, Walk::Prefix, &mut |items, id| {
                if matches!(&items[id].kind, ItemKind::Sum(s) if s.window.is_some()) && !functions.contains(&id) {
                    functions.push(id);
                }
                false
            });
        }
        for &w in &windows {
            self.lex.windows[w as usize].functions.clear();
        }
        for id in functions {
            let ItemKind::Sum(sum) = &self.items[id].kind else {
                unreachable!("just looked at");
            };
            let mut window = sum.window.expect("just looked at");
            if self.lex.windows[window as usize].is_reference {
                let name = self.lex.windows[window as usize].name.clone().unwrap_or_default();
                let named = windows.iter().copied().find(|&w| {
                    let w = &self.lex.windows[w as usize];
                    w.name.as_ref().is_some_and(|n| same(n, &name))
                });
                window = named.ok_or_else(|| self.window_error(ER_WINDOW_NO_SUCH_WINDOW, window))?;
                if let ItemKind::Sum(sum) = &mut self.items[id].kind {
                    sum.window = Some(window);
                }
            }
            if !windows.contains(&window) {
                continue;
            }
            self.lex.windows[window as usize].functions.push(id);
        }
        Ok(())
    }

    /// `setup_windows1`
    pub(super) fn setup_windows1(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let windows = self.lex[block].windows.clone();
        if windows.len() > MAX_WINDOWS {
            let args = [(windows.len() as i64).into(), (MAX_WINDOWS as i64).into()];
            return Err(self.thd.my_error(ER_TOO_MANY_WINDOWS, &args));
        }
        let saved = self.lex.allow_sum_func;
        self.lex.allow_sum_func |= 1 << self.lex[block].nest_level;
        for &w in &windows {
            self.resolve_window_ordering(block, w, true)?;
            self.resolve_window_ordering(block, w, false)?;
        }
        self.lex.allow_sum_func = saved;
        self.resolve_inheritance(&windows)?;
        for &w in &windows {
            let own = &mut self.lex.windows[w as usize];
            let inherits_order = own.order_by.is_empty() && own.ancestor.is_some();
            if inherits_order && own.frame().originally_absent && !self.lex.effective_order(w, false).is_empty() {
                self.lex.windows[w as usize].border_mut(true).border_type = WindowBorderType::CurrentRow;
            }
            let name = self.lex.windows[w as usize].name.clone();
            let is_taken = |o: u32| {
                o != w
                    && self.lex.windows[o as usize]
                        .name
                        .as_deref()
                        .is_some_and(|n| name.as_deref().is_some_and(|m| same(n, m)))
            };
            if windows.iter().any(|&o| is_taken(o)) {
                return Err(self.window_error(ER_WINDOW_DUPLICATE_NAME, w));
            }
            let context = self.lex[block].context.expect("every block has one");
            for (partition, name) in [(false, "<window order by>"), (true, "<window partition by>")] {
                let slots: Vec<SlotId> = self.lex.effective_order(w, partition).iter().map(|o| o.item).collect();
                let refs = slots.into_iter().map(|slot| {
                    let ident = ItemIdent {
                        context: context.0,
                        field_name: name.as_bytes().into(),
                        ..Default::default()
                    };
                    self.items.new_ref(slot, RefKind::Aggregate, ident)
                });
                let refs = refs.collect();
                let own = &mut self.lex.windows[w as usize];
                *if partition {
                    &mut own.partition_items
                } else {
                    &mut own.order_by_items
                } = refs;
            }
            self.check_window_functions1(w)?;
            let implicit = self.lex[block].is_implicitly_grouped();
            let sorting: Vec<Order> = match implicit {
                true => Vec::new(),
                false => [true, false]
                    .iter()
                    .flat_map(|&p| self.lex.effective_order(w, p))
                    .cloned()
                    .collect(),
            };
            self.lex.windows[w as usize].sorting_order = sorting;
            let frame = self.lex.windows[w as usize].frame();
            let (unit, excludes) = (frame.unit, frame.exclusion.is_some());
            if excludes {
                return Err(self.not_supported("EXCLUDE"));
            }
            match unit {
                WindowFrameUnit::Groups => return Err(self.not_supported("GROUPS")),
                WindowFrameUnit::Range => self.setup_range_expressions(w)?,
                WindowFrameUnit::Rows => {}
            }
            self.check_border_sanity1(w)?;
        }
        Ok(())
    }

    /// `resolve_window_ordering`
    fn resolve_window_ordering(&mut self, block: QueryBlockId, w: u32, partition: bool) -> Result<(), Reported> {
        let clause = if partition {
            "window partition by"
        } else {
            "window order by"
        };
        let saved = std::mem::replace(&mut self.lex.where_, clause);
        let own = &self.lex.windows[w as usize];
        let count = if partition {
            own.partition_by.len()
        } else {
            own.order_by.len()
        };
        for i in 0..count {
            let own = &self.lex.windows[w as usize];
            let mut order = if partition { &own.partition_by } else { &own.order_by }[i].clone();
            let item = self.items.slot(order.item);
            if matches!(
                &self.items[item].kind,
                ItemKind::Literal(Literal {
                    value: CachedValue::Int(_),
                    typed: false,
                    ..
                })
            ) {
                return Err(self.window_error(ER_WINDOW_ILLEGAL_ORDER_BY, w));
            }
            self.lex[block].window_order_fix_field = true;
            let found = self.find_order_in_list(block, &mut order, false);
            self.lex[block].window_order_fix_field = false;
            found?;
            if let Some(alias) = &order.used_alias {
                let args = [(&alias[..]).into(), clause.into()];
                return Err(self.thd.my_error(ER_BAD_FIELD_ERROR, &args));
            }
            let item = self.items.slot(order.item);
            let base = &self.items[item].base;
            if base.has(PROP_WINDOW_FUNCTION) {
                return Err(self.window_error(ER_WINDOW_NESTED_WINDOW_FUNC_USE_IN_WINDOW_SPEC, w));
            }
            let has_sum = base.has(PROP_AGGREGATION) && !matches!(self.items[item].kind, ItemKind::Sum(_));
            self.items_context().propagate_default_type(item, FieldType::Varchar)?;
            if has_sum {
                self.split_sum_func(block, item)?;
            }
            let own = &mut self.lex.windows[w as usize];
            let list = if partition {
                &mut own.partition_by
            } else {
                &mut own.order_by
            };
            list[i] = order;
        }
        self.lex.where_ = saved;
        Ok(())
    }

    /// The part of `setup_windows1` about windows that are made from others.
    fn resolve_inheritance(&mut self, windows: &[u32]) -> Result<(), Reported> {
        let name_of = |r: &Self, w: u32| r.lex.windows[w as usize].name.clone();
        for &w in windows {
            let Some(from) = self.lex.windows[w as usize].inherit_from.clone() else {
                continue;
            };
            let ancestor = windows
                .iter()
                .copied()
                .find(|&o| name_of(self, o).is_some_and(|n| same(&n, &from)));
            if ancestor.is_none() {
                return Err(self.thd.my_error(ER_WINDOW_NO_SUCH_WINDOW, &[(&from[..]).into()]));
            }
            self.lex.windows[w as usize].ancestor = ancestor;
        }
        let ancestor = |r: &Self, w: u32| r.lex.windows[w as usize].ancestor;
        for &w in windows {
            let chain = std::iter::successors(ancestor(self, w), |&a| ancestor(self, a));
            if chain.take(windows.len() + 1).count() > windows.len() {
                return Err(self.thd.my_error(ER_WINDOW_CIRCULARITY_IN_WINDOW_GRAPH, &[]));
            }
        }
        for &w in windows {
            if ancestor(self, w).is_some() && !self.lex.windows[w as usize].partition_by.is_empty() {
                return Err(self.thd.my_error(ER_WINDOW_NO_CHILD_PARTITIONING, &[]));
            }
            if windows.iter().any(|&o| ancestor(self, o) == Some(w)) {
                if !self.lex.windows[w as usize].frame().originally_absent {
                    return Err(self.window_error(ER_WINDOW_NO_INHERIT_FRAME, w));
                }
                continue;
            }
            let chain = std::iter::successors(Some(w), |&a| ancestor(self, a));
            let mut ordering = chain.filter(|&a| !self.lex.windows[a as usize].order_by.is_empty());
            if let (Some(a), Some(b)) = (ordering.next(), ordering.next()) {
                let (a, b) = (
                    self.lex.windows[a as usize].printable_name(),
                    self.lex.windows[b as usize].printable_name(),
                );
                let args = [a.as_str().into(), b.as_str().into()];
                return Err(self.thd.my_error(ER_WINDOW_NO_REDEFINE_ORDER_BY, &args));
            }
        }
        Ok(())
    }

    /// The window function of its own that an item is.
    fn window_function(&self, id: ItemId) -> Option<(ItemWindowFunction, Vec<ItemId>)> {
        let ItemKind::Sum(sum) = &self.items[id].kind else {
            return None;
        };
        let any: &dyn std::any::Any = sum.imp.as_ref();
        let f = any.downcast_ref::<ItemWindowFunction>()?;
        Some((*f, sum.args.clone()))
    }

    /// `check_window_functions1` with `check_wf_semantics1` of each function.
    fn check_window_functions1(&mut self, w: u32) -> Result<(), Reported> {
        use WindowFunctionKind::*;
        let own = &self.lex.windows[w as usize];
        let frame = own.frame();
        let up_to_current = frame.unit == WindowFrameUnit::Rows
            && frame.from.border_type == WindowBorderType::UnboundedPreceding
            && frame.to.border_type == WindowBorderType::CurrentRow;
        let absent = frame.originally_absent;
        let mut needs_buffering = false;
        for id in own.functions.clone() {
            let ItemKind::Sum(sum) = &self.items[id].kind else {
                unreachable!("they are functions over a window");
            };
            let (name, distinct) = (sum.imp.func_name(), sum.distinct);
            let own = self.window_function(id).map(|f| f.0);
            let frames = own.is_none_or(|f| matches!(f.kind, FirstLastValue { .. } | NthValue { .. }));
            if own.is_some_and(|f| f.null_treatment == NullTreatment::Ignore) {
                return Err(self.not_supported("IGNORE NULLS"));
            }
            match own.map(|f| f.kind) {
                None | Some(FirstLastValue { .. } | NthValue { .. }) => {
                    needs_buffering |= !up_to_current;
                    if distinct && sum.functype != Sumfunctype::GeometryAggregate {
                        return Err(self.not_supported("<window function>(DISTINCT ..)"));
                    }
                    if own.is_some_and(|f| f.kind == (NthValue { from_last: true })) {
                        return Err(self.not_supported("FROM LAST"));
                    }
                }
                Some(RowNumber | Rank | DenseRank) => {}
                Some(_) => needs_buffering = true,
            }
            if self.lex.is_explain && !absent && !frames {
                let window = self.lex.windows[w as usize].printable_name();
                let args = [name.into(), window.as_str().into()];
                self.thd
                    .push_warning(Severity::Note, ER_WINDOW_FUNCTION_IGNORES_FRAME, &args);
            }
        }
        self.lex.windows[w as usize].needs_buffering = needs_buffering;
        Ok(())
    }

    /// `setup_range_expressions`: a row is in the frame if it is not before its first and not after its last one, by the values it is sorted by.
    fn setup_range_expressions(&mut self, w: u32) -> Result<(), Reported> {
        use WindowBorderType::*;
        let order: Vec<Order> = self.lex.effective_order(w, false).to_vec();
        if order.is_empty() {
            for (is_to, all) in [(false, UnboundedPreceding), (true, UnboundedFollowing)] {
                let border = self.lex.windows[w as usize].border_mut(is_to);
                if border.border_type == CurrentRow {
                    border.border_type = all;
                }
            }
        } else if self.items[self.items.slot(order[0].item)].base.used_tables & RAND_TABLE_BIT != 0
            && !self.items[self.items.slot(order[0].item)].base.has(PROP_AGGREGATION)
        {
            return Err(self.window_error(ER_WINDOW_RANGE_FRAME_ORDER_TYPE, w));
        }
        for is_to in [false, true] {
            let border = self.lex.windows[w as usize].border_mut(is_to);
            let (border_type, value, int_type) = (border.border_type, border.value, border.int_type);
            let has_value = matches!(border_type, ValuePreceding | ValueFollowing);
            if matches!(border_type, UnboundedPreceding | UnboundedFollowing) {
                continue;
            }
            if has_value {
                let base = (order.len() == 1).then(|| &self.items[self.items.slot(order[0].item)]);
                let suits = base.is_some_and(|i| {
                    matches!(
                        i.result_type(),
                        ItemResult::Int | ItemResult::Real | ItemResult::Decimal
                    ) || i.base.is_temporal()
                });
                if !suits {
                    return Err(self.window_error(ER_WINDOW_RANGE_FRAME_ORDER_TYPE, w));
                }
            }
            let mut comparators = Vec::new();
            for (i, o) in order.iter().enumerate() {
                let mut value_of_row = self.lex.windows[w as usize].order_by_items[i];
                // ENUM and SET are sorted by their numbers.
                let target = self.items.slot(o.item);
                let is_number = self.items.field_of(self.items.real_item(target));
                if is_number.is_some_and(|f| matches!(f.real_type(), FieldType::Enum | FieldType::Set)) {
                    let zero = self.items.add(Item::int(0, false, 1));
                    value_of_row = self.items.add(Item::func(Box::new(ItemFuncPlus), [value_of_row, zero]));
                    self.fix_fields(&mut value_of_row)?;
                }
                let cache = self.items.new_cache(value_of_row);
                let mut bound = cache;
                if has_value {
                    let ascending = o.direction != OrderDirection::Desc;
                    let subtract = (border_type == ValuePreceding) == ascending;
                    let value = value.expect("the border has one");
                    let is_temporal =
                        self.items[target].base.is_temporal() && self.items[target].result_type() == ItemResult::String;
                    if is_temporal != int_type.is_some() {
                        let code = match is_temporal {
                            true => ER_WINDOW_RANGE_FRAME_TEMPORAL_TYPE,
                            false => ER_WINDOW_RANGE_FRAME_NUMERIC_TYPE,
                        };
                        return Err(self.window_error(code, w));
                    }
                    let imp: Box<dyn FuncImpl> = match int_type {
                        Some(interval_type) => Box::new(ItemFuncAddInterval {
                            interval_type,
                            subtract,
                        }),
                        None if subtract => Box::new(ItemFuncMinus),
                        None => Box::new(ItemFuncPlus),
                    };
                    bound = self.items.add(Item::func(imp, [cache, value]));
                    self.fix_fields(&mut bound)?;
                    let value = self.items.children(bound)[1];
                    self.lex.windows[w as usize].border_mut(is_to).value = Some(value);
                }
                let mut less = self.items.new_comparison(self.thd, Functype::Lt, value_of_row, bound)?;
                self.fix_fields(&mut less)?;
                let mut greater = self.items.new_comparison(self.thd, Functype::Gt, value_of_row, bound)?;
                self.fix_fields(&mut greater)?;
                comparators.push(WindowComparator { cache, less, greater });
            }
            self.lex.windows[w as usize].comparators[usize::from(is_to)] = comparators;
        }
        Ok(())
    }

    /// `check_border_sanity1`
    fn check_border_sanity1(&mut self, w: u32) -> Result<(), Reported> {
        use WindowBorderType::*;
        let frame = self.lex.windows[w as usize].frame();
        let (unit, from, to) = (frame.unit, frame.from.border_type, frame.to.border_type);
        if from == UnboundedFollowing {
            return Err(self.window_error(ER_WINDOW_FRAME_START_ILLEGAL, w));
        }
        for is_to in [false, true] {
            if is_to {
                if to == UnboundedPreceding {
                    return Err(self.window_error(ER_WINDOW_FRAME_END_ILLEGAL, w));
                }
                let crossed = matches!(
                    (from, to),
                    (CurrentRow, ValuePreceding) | (ValueFollowing, CurrentRow | ValuePreceding)
                );
                if crossed {
                    return Err(self.window_error(ER_WINDOW_FRAME_ILLEGAL, w));
                }
            }
            let border = self.lex.windows[w as usize].border_mut(is_to);
            let Some(mut value) = border.value else {
                continue;
            };
            if unit == WindowFrameUnit::Rows && border.int_type.is_some() {
                return Err(self.window_error(ER_WINDOW_ROWS_INTERVAL_USE, w));
            }
            // `check_constant_bound`
            let saved = std::mem::replace(&mut self.lex.where_, "window frame bound");
            if !self.items[value].base.fixed {
                self.fix_fields(&mut value)?;
                self.lex.windows[w as usize].border_mut(is_to).value = Some(value);
            }
            let base = &self.items[value].base;
            if !base.const_for_execution() || base.has(PROP_SUBQUERY) {
                return Err(self.window_error(ER_WINDOW_RANGE_BOUND_NOT_CONSTANT, w));
            }
            self.lex.where_ = saved;
            self.items_context()
                .propagate_default_type(value, FieldType::Longlong)?;
        }
        Ok(())
    }

    /// `eliminate_unused_objects`: windows without functions go, and of windows that are sorted alike only the first is sorted.
    pub(super) fn eliminate_unused_windows(&mut self, block: QueryBlockId) {
        let all = self.lex[block].windows.clone();
        let used = |r: &Self, w: u32| {
            let own = &r.lex.windows[w as usize];
            let has_subquery = |o: &Order| r.items[r.items.slot(o.item)].base.has(PROP_SUBQUERY);
            let is_ancestor = |o: u32| {
                let ancestor = |a: u32| r.lex.windows[a as usize].ancestor;
                !r.lex.windows[o as usize].functions.is_empty()
                    && std::iter::successors(ancestor(o), |&a| ancestor(a)).any(|a| a == w)
            };
            !own.functions.is_empty()
                || own.partition_by.iter().chain(&own.order_by).any(has_subquery)
                || all.iter().any(|&o| is_ancestor(o))
        };
        let mut windows: Vec<u32> = all.iter().copied().filter(|&w| used(self, w)).collect();
        let count = windows.len();
        let sorted_alike = |r: &Self, a: u32, b: u32| {
            let (a, b) = (
                &r.lex.windows[a as usize].sorting_order,
                &r.lex.windows[b as usize].sorting_order,
            );
            !a.is_empty()
                && a.len() == b.len()
                && a.iter().zip(b).all(|(x, y)| {
                    (x.direction == OrderDirection::Desc) == (y.direction == OrderDirection::Desc)
                        && r.items.eq(r.items.slot(x.item), r.items.slot(y.item))
                })
        };
        let mut redundant = vec![false; count];
        for i in 0..count.saturating_sub(1) {
            if let Some(j) = (i + 1..count).find(|&j| sorted_alike(self, windows[i], windows[j])) {
                windows.swap(i + 1, j);
                redundant[i + 1] = true;
            }
        }
        for (&w, redundant) in windows.iter().zip(redundant) {
            if redundant {
                self.lex.windows[w as usize].sorting_order.clear();
            }
        }
        if let Some(&last) = windows.last() {
            self.lex.windows[last as usize].is_last = true;
        }
        self.lex[block].windows = windows;
    }

    /// `setup_windows2`: what only an execution knows, as the value of a parameter.
    pub(crate) fn setup_windows2(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        use WindowFunctionKind::*;
        for w in self.lex[block].windows.clone() {
            self.check_border_sanity2(w)?;
            for id in self.lex.windows[w as usize].functions.clone() {
                let Some((f, args)) = self.window_function(id) else {
                    continue;
                };
                // The argument, and the least value it may have.
                let (arg, least, null_allowed) = match f.kind {
                    Ntile => (args[0], 1, false),
                    NthValue { .. } => (args[1], 1, true),
                    LeadLag { .. } if args.len() > 1 => (args[1], 0, false),
                    _ => continue,
                };
                if self.is_wrong_pinned_param(arg) {
                    return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["EXECUTE".into()]));
                }
                let is_int =
                    self.items[arg].base.const_for_execution() && self.items[arg].result_type() == ItemResult::Int;
                let value = match is_int {
                    true => self.eval(|cx| cx.val_int(arg))?,
                    false => Some(-1),
                };
                if value.map_or(!null_allowed, |v| v < least) {
                    return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &[f.func_name().into()]));
                }
            }
        }
        Ok(())
    }

    /// `Item_param::set_from_user_var`: whether a parameter that has to be an integer was given something else.
    fn is_wrong_pinned_param(&self, param: ItemId) -> bool {
        let place = self.lex.param_list.iter().position(|&id| id == param);
        let given = place.and_then(|i| self.lex.param_values.get(i));
        given.is_some_and(|given| !matches!(given.value, CachedValue::Null | CachedValue::Int(_)))
    }

    /// `check_border_sanity2`
    fn check_border_sanity2(&mut self, w: u32) -> Result<(), Reported> {
        for is_to in [false, true] {
            let border = self.lex.windows[w as usize].border_mut(is_to);
            let (Some(value), int_type) = (border.value, border.int_type) else {
                continue;
            };
            let unit = self.lex.windows[w as usize].frame().unit;
            let suits = match int_type {
                Some(int_type) => matches!(self.eval(|cx| get_interval_value(cx, value, int_type))?, Ok(i) if !i.neg),
                None if unit == WindowFrameUnit::Rows && self.items[value].result_type() != ItemResult::Int => false,
                None => self.eval(|cx| cx.val_real(value))?.is_some_and(|v| v >= 0.0),
            };
            if !suits {
                return Err(self.window_error(ER_WINDOW_FRAME_ILLEGAL, w));
            }
        }
        Ok(())
    }
}
