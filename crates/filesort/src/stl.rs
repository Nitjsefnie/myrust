// Copyright (c) 2026, the myrust authors.

//! `std::sort`, `std::nth_element` and `std::unique` with the steps of the C++ library that MySQL is built with (GNU). They do not keep the order
//! of equal elements, a client sees in which one rows with the same key come, and so the steps are part of the behaviour: introsort with
//! the median of three, ranges up to 16 left to one insertion sort at the end, and a heap where the recursion gets too deep.
//!
//! `less` is the order. `std::stable_sort` is the `sort_by` of a slice.

/// Ranges up to this length are left unsorted by the partitioning.
const THRESHOLD: usize = 16;

/// How deep partitioning may go before the heap takes over.
fn depth_limit(n: usize) -> u32 {
    2 * n.ilog2()
}

pub fn sort<T: Copy>(a: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    if a.is_empty() {
        return;
    }
    introsort(a, depth_limit(a.len()), less);
    if a.len() > THRESHOLD {
        insertion_sort(&mut a[..THRESHOLD], less);
        for i in THRESHOLD..a.len() {
            sink(a, i, less);
        }
    } else {
        insertion_sort(a, less);
    }
}

fn introsort<T: Copy>(mut a: &mut [T], mut depth: u32, less: &mut impl FnMut(&T, &T) -> bool) {
    while a.len() > THRESHOLD {
        if depth == 0 {
            make_heap(a, less);
            for end in (1..a.len()).rev() {
                pop_heap(a, end, end, less);
            }
            return;
        }
        depth -= 1;
        let cut = partition_around_pivot(a, less);
        let (left, right) = a.split_at_mut(cut);
        introsort(right, depth, less);
        a = left;
    }
}

/// The first `nth + 1` elements become the least ones, the last of them the greatest.
pub fn nth_element<T: Copy>(mut a: &mut [T], mut nth: usize, less: &mut impl FnMut(&T, &T) -> bool) {
    if nth >= a.len() {
        return;
    }
    let mut depth = depth_limit(a.len());
    while a.len() > 3 {
        if depth == 0 {
            // A heap of the least `nth + 1`.
            make_heap(&mut a[..=nth], less);
            for i in nth + 1..a.len() {
                if less(&a[i], &a[0]) {
                    pop_heap(a, nth + 1, i, less);
                }
            }
            a.swap(0, nth);
            return;
        }
        depth -= 1;
        let cut = partition_around_pivot(a, less);
        if cut <= nth {
            a = &mut a[cut..];
            nth -= cut;
        } else {
            a = &mut a[..cut];
        }
    }
    insertion_sort(a, less);
}

/// Keeps the first of equal neighbours; returns how many are left.
pub fn unique<T: Copy>(a: &mut [T], equal: &mut impl FnMut(&T, &T) -> bool) -> usize {
    if a.is_empty() {
        return 0;
    }
    let mut last = 0;
    for i in 1..a.len() {
        if !equal(&a[last], &a[i]) {
            last += 1;
            a[last] = a[i];
        }
    }
    last + 1
}

/// The median of the second, the middle and the last element goes to the front; where the greater ones begin is returned.
fn partition_around_pivot<T: Copy>(a: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) -> usize {
    let (x, y, z) = (1, a.len() / 2, a.len() - 1);
    let median = if less(&a[x], &a[y]) {
        if less(&a[y], &a[z]) {
            y
        } else if less(&a[x], &a[z]) {
            z
        } else {
            x
        }
    } else if less(&a[x], &a[z]) {
        x
    } else if less(&a[y], &a[z]) {
        z
    } else {
        y
    };
    a.swap(0, median);
    let pivot = a[0];
    let (mut first, mut last) = (1, a.len());
    loop {
        while less(&a[first], &pivot) {
            first += 1;
        }
        last -= 1;
        while less(&pivot, &a[last]) {
            last -= 1;
        }
        if first >= last {
            return first;
        }
        a.swap(first, last);
        first += 1;
    }
}

fn insertion_sort<T: Copy>(a: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    for i in 1..a.len() {
        if less(&a[i], &a[0]) {
            a[..=i].rotate_right(1);
        } else {
            sink(a, i, less);
        }
    }
}

/// Moves an element down to its place; one that is not greater stands before it.
fn sink<T: Copy>(a: &mut [T], mut i: usize, less: &mut impl FnMut(&T, &T) -> bool) {
    let value = a[i];
    while less(&value, &a[i - 1]) {
        a[i] = a[i - 1];
        i -= 1;
    }
    a[i] = value;
}

fn make_heap<T: Copy>(a: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    for parent in (0..a.len() / 2).rev() {
        let value = a[parent];
        adjust_heap(a, parent, value, less);
    }
}

/// The top of the heap `a[..end]` goes to `to`, what stood there into the heap.
fn pop_heap<T: Copy>(a: &mut [T], end: usize, to: usize, less: &mut impl FnMut(&T, &T) -> bool) {
    let value = a[to];
    a[to] = a[0];
    adjust_heap(&mut a[..end], 0, value, less);
}

/// Fills the hole with the greater child down to the bottom, then lets `value` rise from there.
fn adjust_heap<T: Copy>(a: &mut [T], top: usize, value: T, less: &mut impl FnMut(&T, &T) -> bool) {
    let mut hole = top;
    while 2 * hole + 2 < a.len() {
        let right = 2 * hole + 2;
        let child = if less(&a[right], &a[right - 1]) {
            right - 1
        } else {
            right
        };
        a[hole] = a[child];
        hole = child;
    }
    if 2 * hole + 2 == a.len() {
        a[hole] = a[2 * hole + 1];
        hole = 2 * hole + 1;
    }
    while hole > top {
        let parent = (hole - 1) / 2;
        if !less(&a[parent], &value) {
            break;
        }
        a[hole] = a[parent];
        hole = parent;
    }
    a[hole] = value;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(a: &[(i64, i64)]) -> i64 {
        a.iter().fold(1, |h, x| (h * 31 + x.1) % 1_000_000_007)
    }

    /// 400 arrays with many equal elements, some made against the median of three, end up as they do in C++: the number is that of a
    /// program of this very shape with `std::sort`, `std::nth_element` and `std::unique` of GCC 14.
    #[test]
    fn equal_elements_stand_as_in_cpp() {
        let mut seed = 1_u32;
        let mut random = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            i64::from(seed >> 16)
        };
        let less = &mut |a: &(i64, i64), b: &(i64, i64)| a.0 < b.0;
        let mut all = 0;
        for case in 0..400 {
            let n = random() % if case < 200 { 60 } else { 3000 } + 1;
            let range = [2, n, 10, 100_000][case % 4];
            let key = |i: i64, random: &mut dyn FnMut() -> i64| match case % 10 {
                9 if i % 2 != 0 => n - i,
                9 => i,
                _ => random() % range,
            };
            let mut a: Vec<(i64, i64)> = (0..n).map(|i| (key(i, &mut random), i)).collect();
            if case % 10 == 8 {
                let half = n / 2;
                for i in 1..=half {
                    if i % 2 != 0 {
                        a[i as usize - 1].0 = i;
                        a[i as usize].0 = half + i;
                    }
                    a[(half + i) as usize - 1].0 = 2 * i;
                }
            }
            let mut sorted = a.clone();
            sort(&mut sorted, less);
            nth_element(&mut a, (random() % n) as usize, less);
            let whole = hash(&sorted);
            let left = unique(&mut sorted, &mut |a, b| a.0 == b.0);
            let unique = hash(&sorted[..left]);
            all = (whole * 7 + hash(&a) * 3 + unique + all * 31) % 1_000_000_007;
        }
        assert_eq!(all, 357_411_722);
    }
}
