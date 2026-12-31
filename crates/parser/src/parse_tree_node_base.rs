// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_node_base.h.

//! `Node`: the box in which a child node of the tree lies.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::{Deref, DerefMut};

/// How deep boxes free each other by calls; what lies deeper waits in a list.
const DEEP: u32 = 200;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    static WAITING: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// A box for nodes that contain nodes of their kind. A statement may nest them ten thousands deep (`1+1+1+...`), and the
/// drop of plain boxes would need a call for each level.
pub struct Node<T: 'static>(Option<Box<T>>);

impl<T> Node<T> {
    pub fn new(value: T) -> Node<T> {
        Node(Some(Box::new(value)))
    }

    pub fn into_inner(mut self) -> T {
        *self.0.take().unwrap()
    }
}

impl<T: Clone> Clone for Node<T> {
    fn clone(&self) -> Node<T> {
        Node(self.0.clone())
    }
}

impl<T> Deref for Node<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_ref().unwrap()
    }
}

impl<T> DerefMut for Node<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().unwrap()
    }
}

impl<T: fmt::Debug> fmt::Debug for Node<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<T> Drop for Node<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else { return };
        let depth = DEPTH.get();
        if depth == DEEP {
            WAITING.with_borrow_mut(|waiting| waiting.push(value));
            return;
        }
        DEPTH.set(depth + 1);
        drop(value);
        if depth == 0 {
            while let Some(next) = WAITING.with_borrow_mut(Vec::pop) {
                drop(next);
            }
        }
        DEPTH.set(depth);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_nodes_are_freed() {
        struct Deep(#[allow(dead_code)] Option<Node<Deep>>);
        let mut deep = Deep(None);
        for _ in 0..1_000_000 {
            deep = Deep(Some(Node::new(deep)));
        }
        drop(deep);
        assert_eq!(DEPTH.get(), 0);
        assert!(WAITING.with_borrow(Vec::is_empty));
    }
}
