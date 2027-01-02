// Copyright (c) 2026, the myrust authors.
// After std::sort of libstdc++ 14 (bits/stl_algo.h, bits/stl_heap.h), with which MySQL is built.

//! `std::sort`. Where elements are equal, or an order contradicts itself, the steps of the algorithm say what comes first, and a client sees it.

const THRESHOLD: usize = 16;

pub(super) fn sort<T: Clone>(list: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    if !list.is_empty() {
        introsort_loop(list, 2 * list.len().ilog2(), less);
        insertion_sort(list, less);
    }
}

fn introsort_loop<T: Clone>(mut list: &mut [T], mut depth_limit: u32, less: &mut impl FnMut(&T, &T) -> bool) {
    while list.len() > THRESHOLD {
        if depth_limit == 0 {
            heap_sort(list, less);
            return;
        }
        depth_limit -= 1;
        let cut = partition_pivot(list, less);
        let (left, right) = list.split_at_mut(cut);
        introsort_loop(right, depth_limit, less);
        list = left;
    }
}

/// `__unguarded_partition_pivot`; the bounds are for an order that contradicts itself.
fn partition_pivot<T>(list: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) -> usize {
    let n = list.len();
    let (a, b, c) = (1, n / 2, n - 1);
    let median = if less(&list[a], &list[b]) {
        if less(&list[b], &list[c]) {
            b
        } else if less(&list[a], &list[c]) {
            c
        } else {
            a
        }
    } else if less(&list[a], &list[c]) {
        a
    } else if less(&list[b], &list[c]) {
        c
    } else {
        b
    };
    list.swap(0, median);
    let (mut first, mut last) = (1, n);
    loop {
        while first < n && less(&list[first], &list[0]) {
            first += 1;
        }
        last -= 1;
        while last > 0 && less(&list[0], &list[last]) {
            last -= 1;
        }
        if first >= last {
            return first.min(n - 1);
        }
        list.swap(first, last);
        first += 1;
    }
}

/// `__final_insertion_sort`
fn insertion_sort<T>(list: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    for i in 1..list.len() {
        if i < THRESHOLD && less(&list[i], &list[0]) {
            list[..=i].rotate_right(1);
            continue;
        }
        let mut at = i;
        while at > 0 && less(&list[at], &list[at - 1]) {
            list.swap(at, at - 1);
            at -= 1;
        }
    }
}

/// `__partial_sort` of the whole list
fn heap_sort<T: Clone>(list: &mut [T], less: &mut impl FnMut(&T, &T) -> bool) {
    for parent in (0..list.len() / 2).rev() {
        let value = list[parent].clone();
        adjust_heap(list, parent, value, less);
    }
    for last in (1..list.len()).rev() {
        let value = list[last].clone();
        list[last] = list[0].clone();
        adjust_heap(&mut list[..last], 0, value, less);
    }
}

/// `__adjust_heap`
fn adjust_heap<T: Clone>(list: &mut [T], top: usize, value: T, less: &mut impl FnMut(&T, &T) -> bool) {
    let (len, mut hole, mut child) = (list.len(), top, top);
    while child < (len - 1) / 2 {
        child = 2 * (child + 1);
        if less(&list[child], &list[child - 1]) {
            child -= 1;
        }
        list[hole] = list[child].clone();
        hole = child;
    }
    if len % 2 == 0 && child == (len - 2) / 2 {
        list[hole] = list[2 * child + 1].clone();
        hole = 2 * child + 1;
    }
    while hole > top && less(&list[(hole - 1) / 2], &value) {
        list[hole] = list[(hole - 1) / 2].clone();
        hole = (hole - 1) / 2;
    }
    list[hole] = value;
}
