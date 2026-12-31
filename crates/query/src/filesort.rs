// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/filesort.h, sql/filesort.cc, sql/filesort_utils.cc, sql/priority_queue.h, sql/bounded_queue.h; the sort
// itself does what `std::sort` and `std::nth_element` of libstdc++ do, since they decide on the order of rows with the same key.

//! Sorting: the keys, and the algorithm.
//! shortcut: all rows stay in memory; MySQL sorts as many as `sort_buffer_size` holds and merges them from a file, port merge_buffers for that.

use handler::{FieldType, ItemResult};
use item::{Buf, EvalContext, ItemId, ItemKind};
use session::Reported;
use strings::Pad;

/// `Filesort`: what to sort by, and how many rows are wanted.
#[derive(Clone, Debug)]
pub struct Filesort {
    pub order: Vec<SortField>,
    pub limit: u64,
}

/// `st_sort_field`
#[derive(Clone, Copy, Debug)]
pub struct SortField {
    pub item: ItemId,
    pub reverse: bool,
}

/// `Sort_param::make_sortkey`: for each field a byte that says that it is not NULL, and the value so that bytes compare as values do. A text
/// has its length before it where a longer one counts as greater.
pub fn make_sortkey(cx: &mut EvalContext, order: &[SortField], out: &mut Vec<u8>) -> Result<(), Reported> {
    for field in order {
        let start = out.len();
        out.extend([1, 0, 0, 0, 0]);
        let found = make_sortkey_from_item(cx, field.item, out)?;
        cx.thd.check_error()?;
        if !found {
            out.truncate(start + 5);
            out[start] = 0;
        }
        let length = (out.len() - start - 5) as u32;
        out[start + 1..start + 5].copy_from_slice(&length.to_le_bytes());
    }
    Ok(())
}

/// `make_sortkey_from_item`; `false`: it is NULL.
fn make_sortkey_from_item(cx: &mut EvalContext, id: ItemId, out: &mut Vec<u8>) -> Result<bool, Reported> {
    let items = cx.items;
    let item = &items[id];
    let is_enum = matches!(&item.kind, ItemKind::Field(_))
        && items
            .field_of(id)
            .is_some_and(|f| matches!(f.real_type(), FieldType::Enum | FieldType::Set));
    let result = if is_enum || item.base.is_temporal() {
        ItemResult::Int
    } else {
        item.result_type()
    };
    match result {
        ItemResult::String => {
            let cs = item.base.collation.collation;
            let mut text = Buf::new();
            if cx.val_str(id, &mut text)?.is_none() {
                return Ok(false);
            }
            let mut bytes = text.as_bytes();
            if cs.pad_attribute == Pad::PadSpace {
                // Padded to the full length in MySQL, which orders the same but for characters below the space.
                bytes = &bytes[..cs.lengthsp(bytes)];
            }
            let start = out.len();
            let max = cx.thd.variables.max_sort_length as usize;
            out.resize(start + cs.strnxfrmlen(bytes.len().max(1) * cs.mbmaxlen as usize), 0);
            let length = cs.strnxfrm(&mut out[start..], bytes.len() as u32, bytes, 0);
            out.truncate(start + length.min(max));
        }
        ItemResult::Int => {
            let base = &item.base;
            let value = match base.data_type {
                FieldType::Time => cx.val_time(id)?.map(|t| t.for_comparison()),
                FieldType::Date | FieldType::Datetime | FieldType::Timestamp => cx.val_date_temporal(id)?,
                _ => cx.val_int(id)?,
            };
            let Some(value) = value else {
                return Ok(false);
            };
            let unsigned = base.unsigned_flag || is_enum;
            let bits = value as u64 ^ if unsigned { 0 } else { 1 << 63 };
            out.extend(bits.to_be_bytes());
        }
        ItemResult::Decimal => {
            let Some(value) = cx.val_decimal(id)? else {
                return Ok(false);
            };
            let base = &item.base;
            let precision = (base.max_length - u32::from(base.decimals > 0)).clamp(1, 65) as i32;
            let start = out.len();
            let size = mysys::my_decimal::my_decimal_get_binary_size(precision as u32, base.decimals.into());
            out.resize(start + size, 0);
            mysys::decimal::decimal2bin(&value, &mut out[start..], precision, base.decimals.into());
        }
        ItemResult::Real => {
            let Some(value) = cx.val_real(id)? else {
                return Ok(false);
            };
            out.extend(handler::change_double_for_sort(value));
        }
        ItemResult::Row => unreachable!("rows are not sorted by a row"),
    }
    Ok(true)
}

/// `cmp_varlen_keys`: whether `a` comes before `b`.
pub fn key_less(order: &[SortField], mut a: &[u8], mut b: &[u8]) -> bool {
    for field in order {
        let part = |key: &[u8]| {
            let length = u32::from_le_bytes([key[1], key[2], key[3], key[4]]) as usize;
            5 + length
        };
        let (n, m) = (part(a), part(b));
        let of_part = a[0].cmp(&b[0]).then_with(|| a[5..n].cmp(&b[5..m]));
        if of_part.is_ne() {
            return of_part.is_lt() != field.reverse;
        }
        (a, b) = (&a[n..], &b[m..]);
    }
    false
}

/// `Filesort_buffer::sort_buffer`: puts the numbers of the rows in order; only the first `max_output_rows` of them count then.
pub fn sort_buffer(rows: &mut Vec<usize>, max_output_rows: u64, less: &dyn Fn(usize, usize) -> bool) {
    let n = rows.len();
    let wanted = max_output_rows.min(n as u64) as usize;
    if n > 1 && wanted > 0 {
        let mut end = n;
        if max_output_rows < n as u64 / 2 {
            nth_element(rows, wanted - 1, less);
            end = wanted;
        }
        // Keys of a fixed length are sorted stably when there are more than 100 rows; those of texts never.
        if n > 100 {
            let order = |a: &usize, b: &usize| less(*b, *a).cmp(&less(*a, *b));
            rows[..end].sort_by(order);
        } else {
            std_sort(&mut rows[..end], less);
        }
    }
    rows.truncate(wanted);
}

const THRESHOLD: usize = 16;

/// `std::sort` of libstdc++: quicksort down to 16 elements, then insertion.
pub fn std_sort(v: &mut [usize], less: &dyn Fn(usize, usize) -> bool) {
    let Some(depth) = v.len().checked_ilog2() else {
        return;
    };
    introsort_loop(v, 2 * depth, less);
    insertion_sort(v, less);
}

fn introsort_loop(mut v: &mut [usize], mut depth: u32, less: &dyn Fn(usize, usize) -> bool) {
    while v.len() > THRESHOLD {
        if depth == 0 {
            // `std::partial_sort`, a heap sort: only data made for it comes here.
            v.sort_by(|a, b| less(*b, *a).cmp(&less(*a, *b)));
            return;
        }
        depth -= 1;
        let cut = partition_pivot(v, less);
        let (left, right) = v.split_at_mut(cut);
        introsort_loop(right, depth, less);
        v = left;
    }
}

/// `__unguarded_partition_pivot`
fn partition_pivot(v: &mut [usize], less: &dyn Fn(usize, usize) -> bool) -> usize {
    let (a, b, c) = (1, v.len() / 2, v.len() - 1);
    let median = if less(v[a], v[b]) {
        if less(v[b], v[c]) {
            b
        } else if less(v[a], v[c]) {
            c
        } else {
            a
        }
    } else if less(v[a], v[c]) {
        a
    } else if less(v[b], v[c]) {
        c
    } else {
        b
    };
    v.swap(0, median);
    let (mut first, mut last) = (1, v.len());
    loop {
        while less(v[first], v[0]) {
            first += 1;
        }
        last -= 1;
        while less(v[0], v[last]) {
            last -= 1;
        }
        if first >= last {
            return first;
        }
        v.swap(first, last);
        first += 1;
    }
}

fn insertion_sort(v: &mut [usize], less: &dyn Fn(usize, usize) -> bool) {
    for i in 1..v.len() {
        let value = v[i];
        let mut k = i;
        if less(value, v[0]) {
            k = 0;
        } else {
            while less(value, v[k - 1]) {
                k -= 1;
            }
        }
        v.copy_within(k..i, k + 1);
        v[k] = value;
    }
}

/// `std::nth_element`
fn nth_element(v: &mut [usize], nth: usize, less: &dyn Fn(usize, usize) -> bool) {
    let (mut first, mut last) = (0, v.len());
    let mut depth = 2 * v.len().ilog2();
    while last - first > 3 {
        if depth == 0 {
            v[first..last].sort_by(|a, b| less(*b, *a).cmp(&less(*a, *b)));
            return;
        }
        depth -= 1;
        let cut = first + partition_pivot(&mut v[first..last], less);
        if cut <= nth {
            first = cut;
        } else {
            last = cut;
        }
    }
    insertion_sort(&mut v[first..last], less);
}

/// `Bounded_queue` with its `Priority_queue`: the numbers of the places that hold the rows, the greatest first.
#[derive(Default)]
pub struct BoundedQueue {
    heap: Vec<usize>,
}

impl BoundedQueue {
    /// The place for the next row: a new one until there are `capacity`, then that of the greatest.
    pub fn next_place(&self, capacity: usize) -> Option<usize> {
        self.heap.first().copied().filter(|_| self.heap.len() == capacity)
    }

    /// The row in the last place, which is new, has its key.
    pub fn push(&mut self, less: &dyn Fn(usize, usize) -> bool) {
        let mut i = self.heap.len();
        self.heap.push(i);
        while i != 0 && !less(self.heap[i], self.heap[(i - 1) / 2]) {
            self.heap.swap(i, (i - 1) / 2);
            i = (i - 1) / 2;
        }
    }

    /// `update_top`: the greatest has given way to another row.
    pub fn update_top(&mut self, less: &dyn Fn(usize, usize) -> bool) {
        let mut i = 0;
        loop {
            let mut largest = i;
            for child in [2 * i + 1, 2 * i + 2] {
                if child < self.heap.len() && less(self.heap[largest], self.heap[child]) {
                    largest = child;
                }
            }
            if largest == i {
                return;
            }
            self.heap.swap(i, largest);
            i = largest;
        }
    }
}
