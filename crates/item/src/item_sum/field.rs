// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_sum.cc (create_tmp_field, reset_field, update_field, Item_aggr_field and its subclasses).

//! Aggregates whose groups are rows of a temporary table: a row is taken in by loading what the group has so far from its column, adding to
//! it, and storing it again. The value of a complete group is computed from the column, too.

use super::*;
use handler::Field;

/// How an aggregate keeps an unfinished group in a column.
pub trait SumField {
    /// Bytes of the column if it is not of the type of the result (`create_tmp_field` with `group`).
    fn state_length(&self, _items: &Items, _me: &ItemBase, _sum: &ItemSum) -> Option<u32> {
        None
    }
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum, column: ItemId) -> Result<(), Reported>;
    fn load(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum, column: ItemId) -> Result<(), Reported>;
}

/// The field a column item reads, its table, and its row.
fn place<'c>(cx: &'c mut EvalContext, column: ItemId) -> (&'c Field, &'c mut session::Thd, &'c mut Record) {
    let items = cx.items;
    let ItemKind::Field(f) = &items[column].kind else {
        unreachable!("a column of a temporary table");
    };
    let table = &mut cx.tables[f.table.expect("it is resolved")];
    let field = items.field_of(column).expect("it is resolved");
    (field, cx.thd, &mut table.record[0])
}

fn state<'c>(cx: &'c mut EvalContext, column: ItemId, length: usize) -> &'c mut [u8] {
    let (field, _, row) = place(cx, column);
    &mut row.buf[field.offset as usize..][..length]
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// Stores a value of the type of the result, or NULL.
pub(super) fn store_value(
    cx: &mut EvalContext,
    me: &ItemBase,
    column: ItemId,
    value: &CachedValue,
) -> Result<(), Reported> {
    let (field, thd, row) = place(cx, column);
    if matches!(value, CachedValue::Null) {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return thd.check_error();
    }
    if field.is_nullable() {
        field.set_notnull(row);
    }
    let _ = match value {
        CachedValue::Null => unreachable!("looked at above"),
        CachedValue::Int(v) => field.store_int(thd, row, *v, me.unsigned_flag),
        CachedValue::Real(v) => field.store_real(thd, row, *v),
        CachedValue::Decimal(v) => field.store_decimal(thd, row, v),
        CachedValue::String(v) => field.store_str(thd, row, v.as_bytes(), v.charset()),
        CachedValue::Date(v) => field.store_date(thd, row, *v),
        CachedValue::Time(v) => field.store_time(thd, row, *v, me.decimals),
        CachedValue::Datetime(v) => field.store_datetime(thd, row, v, me.decimals),
        CachedValue::Json(v) => field.store_json(thd, row, json::JsonRef::Dom(v)),
    };
    thd.check_error()
}

impl SumField for ItemSumCount {
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        store_value(cx, me, column, &CachedValue::Int(self.count.get()))
    }
    fn load(&self, cx: &mut EvalContext, _: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        self.count.set(cx.val_int(column)?.unwrap_or(0));
        Ok(())
    }
}

impl ItemSumSum {
    /// `f_precision`, `f_scale`, `dec_bin_size` of AVG.
    fn binary_format(items: &Items, sum: &ItemSum) -> (u32, u32, usize) {
        let arg = &items[sum.args[0]];
        let precision = arg.decimal_precision() + DECIMAL_LONGLONG_DIGITS as u32;
        let (precision, scale) = (
            precision.min(crate::DECIMAL_MAX_PRECISION),
            u32::from(arg.base.decimals),
        );
        (precision, scale, my_decimal_get_binary_size(precision, scale))
    }
}

impl SumField for ItemSumSum {
    fn state_length(&self, items: &Items, me: &ItemBase, sum: &ItemSum) -> Option<u32> {
        let of_sum = match me.result_type() {
            ItemResult::Decimal => Self::binary_format(items, sum).2 as u32,
            _ => 8,
        };
        self.is_avg.then_some(of_sum + 8)
    }
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let count = self.count.get();
        let is_decimal = me.result_type() == ItemResult::Decimal;
        if !self.is_avg {
            let value = match count {
                0 => CachedValue::Null,
                _ if is_decimal => CachedValue::Decimal(self.dec_sum.get()),
                _ => CachedValue::Real(self.sum.get()),
            };
            return store_value(cx, me, column, &value);
        }
        let mut bytes = self.sum.get().to_le_bytes().to_vec();
        if is_decimal {
            let (precision, scale, size) = Self::binary_format(cx.items, sum);
            bytes.resize(size, 0);
            let (precision, scale) = (precision as i32, scale as i32);
            my_decimal2binary(
                cx.thd,
                E_DEC_FATAL_ERROR,
                &self.dec_sum.get(),
                &mut bytes,
                precision,
                scale,
            );
        }
        bytes.extend(count.to_le_bytes());
        state(cx, column, bytes.len()).copy_from_slice(&bytes);
        cx.thd.check_error()
    }
    fn load(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let is_decimal = me.result_type() == ItemResult::Decimal;
        if !self.is_avg {
            let mut found = false;
            if is_decimal {
                let value = cx.val_decimal(column)?;
                found |= value.is_some();
                self.dec_sum.set(value.unwrap_or_default());
            } else {
                let value = cx.val_real(column)?;
                found |= value.is_some();
                self.sum.set(value.unwrap_or(0.0));
            }
            self.count.set(found.into());
            return Ok(());
        }
        let (precision, scale, size) = match is_decimal {
            true => Self::binary_format(cx.items, sum),
            false => (0, 0, 8),
        };
        let bytes = state(cx, column, size + 8).to_vec();
        self.count.set(u64_at(&bytes, size));
        if is_decimal {
            let mut value = MyDecimal::default();
            let (precision, scale) = (precision as i32, scale as i32);
            binary2my_decimal(
                cx.thd,
                E_DEC_FATAL_ERROR,
                &bytes[..size],
                &mut value,
                precision,
                scale,
                false,
            );
            self.dec_sum.set(value);
        } else {
            self.sum.set(f64::from_bits(u64_at(&bytes, 0)));
        }
        Ok(())
    }
}

impl SumField for ItemSumVariance {
    fn state_length(&self, _: &Items, _: &ItemBase, _: &ItemSum) -> Option<u32> {
        Some(24)
    }
    fn store(&self, cx: &mut EvalContext, _: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let count = self.count.get();
        let (m, s) = match count {
            0 => (0.0, 0.0),
            _ => (self.recurrence_m.get(), self.recurrence_s.get()),
        };
        let bytes = state(cx, column, 24);
        bytes[..8].copy_from_slice(&m.to_le_bytes());
        bytes[8..16].copy_from_slice(&s.to_le_bytes());
        bytes[16..].copy_from_slice(&count.to_le_bytes());
        Ok(())
    }
    fn load(&self, cx: &mut EvalContext, _: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let bytes = state(cx, column, 24);
        self.recurrence_m.set(f64::from_bits(u64_at(bytes, 0)));
        self.recurrence_s.set(f64::from_bits(u64_at(bytes, 8)));
        self.count.set(u64_at(bytes, 16));
        Ok(())
    }
}

impl SumField for ItemSumHybrid {
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let value = self.value(cx, me)?;
        store_value(cx, me, column, &value)
    }
    fn load(&self, cx: &mut EvalContext, _: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let (cache, ..) = self.cmp.as_ref().expect("it is resolved");
        let items = cx.items;
        let value = cx.value_to_cache(column, &items[*cache].base)?;
        self.has_value.set(!matches!(value, CachedValue::Null));
        *cell_of(items, *cache).borrow_mut() = Some(value);
        Ok(())
    }
}

impl SumField for ItemSumBit {
    fn store(&self, cx: &mut EvalContext, me: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        let value = self.value(cx, me)?;
        store_value(cx, me, column, &value)
    }
    fn load(&self, cx: &mut EvalContext, me: &ItemBase, _: &ItemSum, column: ItemId) -> Result<(), Reported> {
        if me.result_type() == ItemResult::Int {
            self.bits.set(cx.val_int(column)?.unwrap_or(0) as u64);
            return Ok(());
        }
        let mut buf = Buf::new();
        let _ = cx.val_str(column, &mut buf)?;
        *self.value.borrow_mut() = Some(buf.as_bytes().to_vec());
        Ok(())
    }
}

impl EvalContext<'_> {
    /// `reset_field` and `update_field`: the first row of a group, and each further one, whose state stands in `column`.
    pub fn sum_in_field(&mut self, id: ItemId, column: ItemId, first: bool) -> Result<(), Reported> {
        let items = self.items;
        let Item { base, kind } = &items[id];
        let ItemKind::Sum(sum) = kind else {
            unreachable!("only aggregates take rows");
        };
        let how = sum.imp.in_field().expect("allow_group_via_temp_table");
        sum.imp.clear();
        if !first {
            how.load(self, base, sum, column)?;
        }
        sum.imp.add(self, base, sum)?;
        how.store(self, base, sum, column)
    }
}

/// `Item_aggr_avg_field`, `Item_aggr_variance_field`, `Item_aggr_std_field`, `Item_aggr_bit_field`: the value of a complete group.
#[derive(Clone)]
pub struct ItemAggrField {
    pub sum: ItemId,
    pub column: ItemId,
}

impl ItemAggrField {
    fn load<'i>(&self, cx: &mut EvalContext<'i>) -> Result<(&'i ItemBase, &'i ItemSum), Reported> {
        let items: &'i Items = cx.items;
        let Item { base, kind } = &items[self.sum];
        let ItemKind::Sum(sum) = kind else {
            unreachable!("it is made for an aggregate");
        };
        sum.imp.clear();
        let how = sum.imp.in_field().expect("allow_group_via_temp_table");
        how.load(cx, base, sum, self.column)?;
        Ok((base, sum))
    }
}

impl FuncImpl for ItemAggrField {
    fn func_name(&self) -> &'static str {
        "aggr_field"
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    fn used_tables(&self, items: &Items, _: &ItemBase, _: &[ItemId], _: TableMap) -> TableMap {
        items[self.column].base.used_tables | 1
    }
    fn result_type(&self, me: &ItemBase) -> ItemResult {
        me.result_type()
    }
    fn val_int(&self, cx: &mut EvalContext, _: &ItemBase, _: &[ItemId]) -> Val<i64> {
        let (me, sum) = self.load(cx)?;
        sum.imp.val_int(cx, me, sum)
    }
    fn val_real(&self, cx: &mut EvalContext, _: &ItemBase, _: &[ItemId]) -> Val<f64> {
        let (me, sum) = self.load(cx)?;
        sum.imp.val_real(cx, me)
    }
    fn val_decimal(&self, cx: &mut EvalContext, _: &ItemBase, _: &[ItemId]) -> Val<MyDecimal> {
        let (me, sum) = self.load(cx)?;
        sum.imp.val_decimal(cx, me)
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        self.val_decimal(cx, me, args)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        self.val_real(cx, me, args)
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        self.val_int(cx, me, args)
    }
    fn str_op(&self, cx: &mut EvalContext, _: &ItemBase, _: &[ItemId], out: &mut SqlString) -> Val<()> {
        let (me, sum) = self.load(cx)?;
        sum.imp.val_str(cx, me, out)
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        self.str_op(cx, me, args, out)
    }
    fn print(&self, p: &mut Printer, _: &ItemBase, _: &[ItemId]) {
        p.item(self.column);
    }
    func_boilerplate!();
}

impl Items {
    /// `result_item`: what stands for an aggregate once its groups are rows of a temporary table.
    pub fn sum_result_item(&mut self, sum: ItemId, column: ItemId) -> ItemId {
        let ItemKind::Sum(s) = &self[sum].kind else {
            unreachable!("the caller has an aggregate");
        };
        let how = s.imp.in_field();
        let needs_value = how.is_some_and(|how| how.state_length(self, &self[sum].base, s).is_some());
        if !needs_value {
            return column;
        }
        let mut base = self[sum].base.clone();
        base.accum_properties = 0;
        base.used_tables = self[column].base.used_tables | 1;
        base.not_null_tables = 0;
        let imp = Box::new(ItemAggrField { sum, column });
        self.add(Item {
            base,
            kind: ItemKind::Func(ItemFunc {
                args: SmallVec::new(),
                imp,
            }),
        })
    }
}
