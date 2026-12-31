// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/priority_queue.h.

/// `Priority_queue`: the greatest element is on top. The order, `less`, is given with each call, since it looks at what the caller holds. Which of
/// equal elements comes first is MySQL's.
#[derive(Debug, Default)]
pub struct PriorityQueue<T> {
    container: Vec<T>,
}

impl<T: Copy> PriorityQueue<T> {
    pub fn with_capacity(n: usize) -> PriorityQueue<T> {
        PriorityQueue {
            container: Vec::with_capacity(n),
        }
    }

    pub fn top(&self) -> T {
        self.container[0]
    }

    pub fn len(&self) -> usize {
        self.container.len()
    }

    pub fn is_empty(&self) -> bool {
        self.container.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.container.iter()
    }

    fn heapify(&mut self, mut i: usize, less: impl Fn(&T, &T) -> bool) {
        let a = &mut self.container;
        loop {
            let (left, right) = (2 * i + 1, 2 * i + 2);
            let mut largest = i;
            if left < a.len() && less(&a[i], &a[left]) {
                largest = left;
            }
            if right < a.len() && less(&a[largest], &a[right]) {
                largest = right;
            }
            if largest == i {
                return;
            }
            a.swap(i, largest);
            i = largest;
        }
    }

    pub fn push(&mut self, x: T, less: impl Fn(&T, &T) -> bool) {
        self.container.push(x);
        let a = &mut self.container;
        let mut i = a.len() - 1;
        while i > 0 {
            let parent = (i - 1) / 2;
            if less(&a[i], &a[parent]) {
                break;
            }
            a.swap(parent, i);
            i = parent;
        }
    }

    /// Takes the top element out.
    pub fn pop(&mut self, less: impl Fn(&T, &T) -> bool) {
        self.container.swap_remove(0);
        self.heapify(0, less);
    }

    /// The top element has changed.
    pub fn update_top(&mut self, less: impl Fn(&T, &T) -> bool) {
        self.heapify(0, less);
    }
}
