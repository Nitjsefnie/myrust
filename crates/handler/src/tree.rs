// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/tree.cc, include/my_tree.h.

//! A red-black tree. Its nodes stand in one vector and are named by their number. Its shape is MySQL's, since `record_pos` guesses by it.

use crate::{HA_POS_ERROR, RkeyFunction};
use std::cmp::Ordering;

/// `null_element`
const NIL: u32 = 0;

/// `sizeof(TREE_ELEMENT)`
pub const SIZEOF_TREE_ELEMENT: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Left = 0,
    Right = 1,
}
use Side::*;

impl Side {
    fn other(self) -> Side {
        match self {
            Left => Right,
            Right => Left,
        }
    }
}

/// `TREE_ELEMENT`
#[derive(Debug, Default)]
struct Node<K> {
    child: [u32; 2],
    red: bool,
    key: K,
    rec: u32,
}

/// `TREE`: keys with the number of a record. `K` holds a key, or is `()` where the record tells it.
#[derive(Debug)]
pub struct Tree<K> {
    nodes: Vec<Node<K>>,
    free: Vec<u32>,
    root: u32,
    pub elements_in_tree: u32,
    /// The way to the node of the last change, kept for its memory.
    parents: Vec<Link>,
}

/// The way from the root to a node (`TREE_ELEMENT *parents[]`), and the place of the current one in it.
#[derive(Clone, Debug, Default)]
pub struct Path {
    parents: Vec<u32>,
}

/// Where a node hangs: at the root (`None`), or on a side of another.
type Link = Option<(u32, Side)>;

impl<K: Default> Default for Tree<K> {
    fn default() -> Tree<K> {
        Tree {
            nodes: vec![Node::default()],
            free: Vec::new(),
            root: NIL,
            elements_in_tree: 0,
            parents: Vec::new(),
        }
    }
}

impl<K: Default> Tree<K> {
    fn child(&self, node: u32, side: Side) -> u32 {
        self.nodes[node as usize].child[side as usize]
    }

    fn at(&self, link: Link) -> u32 {
        link.map_or(self.root, |(node, side)| self.child(node, side))
    }

    fn set(&mut self, link: Link, to: u32) {
        match link {
            None => self.root = to,
            Some((node, side)) => self.nodes[node as usize].child[side as usize] = to,
        }
    }

    fn is_red(&self, node: u32) -> bool {
        self.nodes[node as usize].red
    }

    fn colour(&mut self, node: u32, red: bool) {
        self.nodes[node as usize].red = red;
    }

    /// `left_rotate` for `Left`, `right_rotate` for `Right`: the node goes down to that side, its other child comes up.
    fn rotate(&mut self, link: Link, side: Side) {
        let leaf = self.at(link);
        let up = self.child(leaf, side.other());
        self.set(Some((leaf, side.other())), self.child(up, side));
        self.set(link, up);
        self.set(Some((up, side)), leaf);
    }

    /// The way to where `compare` says `Equal`, or to where it would be. `compare` tells the order of a node with the key that is looked for.
    fn descend(&mut self, mut compare: impl FnMut(&K, u32) -> Ordering) -> (Vec<Link>, bool) {
        let mut parents = std::mem::take(&mut self.parents);
        parents.clear();
        parents.push(None);
        let mut element = self.root;
        while element != NIL {
            let node = &self.nodes[element as usize];
            let side = match compare(&node.key, node.rec) {
                Ordering::Equal => return (parents, true),
                Ordering::Less => Right,
                Ordering::Greater => Left,
            };
            parents.push(Some((element, side)));
            element = self.child(element, side);
        }
        (parents, false)
    }

    /// `tree_insert`, with `TREE_NO_DUPS`: `false` if an equal key is there.
    pub fn insert(&mut self, key: impl FnOnce() -> K, rec: u32, compare: impl FnMut(&K, u32) -> Ordering) -> bool {
        let (parents, found) = self.descend(compare);
        if found {
            self.parents = parents;
            return false;
        }
        self.elements_in_tree += 1;
        let node = Node {
            child: [NIL; 2],
            red: true,
            key: key(),
            rec,
        };
        let leaf = match self.free.pop() {
            Some(leaf) => {
                self.nodes[leaf as usize] = node;
                leaf
            }
            None => {
                self.nodes.push(node);
                (self.nodes.len() - 1) as u32
            }
        };
        self.set(parents[parents.len() - 1], leaf);
        self.rb_insert(&parents, leaf);
        self.parents = parents;
        true
    }

    fn rb_insert(&mut self, parents: &[Link], mut leaf: u32) {
        let mut depth = parents.len() - 1;
        while leaf != self.root {
            let par = self.at(parents[depth - 1]);
            if !self.is_red(par) {
                break;
            }
            let par2 = self.at(parents[depth - 2]);
            let side = if par == self.child(par2, Left) { Left } else { Right };
            let uncle = self.child(par2, side.other());
            if self.is_red(uncle) {
                self.colour(par, false);
                self.colour(uncle, false);
                leaf = par2;
                depth -= 2;
                self.colour(leaf, true);
                continue;
            }
            let mut par = par;
            if leaf == self.child(par, side.other()) {
                self.rotate(parents[depth - 1], side);
                par = leaf;
            }
            self.colour(par, false);
            self.colour(par2, true);
            self.rotate(parents[depth - 2], side.other());
            break;
        }
        self.colour(self.root, false);
    }

    /// `tree_delete`: gives the key back, `None` if there is no such one.
    pub fn delete(&mut self, compare: impl FnMut(&K, u32) -> Ordering) -> Option<K> {
        let (mut parents, found) = self.descend(compare);
        if !found {
            self.parents = parents;
            return None;
        }
        let place = parents.len() - 1;
        let element = self.at(parents[place]);
        let black = if self.child(element, Left) == NIL {
            self.set(parents[place], self.child(element, Right));
            !self.is_red(element)
        } else if self.child(element, Right) == NIL {
            self.set(parents[place], self.child(element, Left));
            !self.is_red(element)
        } else {
            // The next node takes its place.
            parents.push(Some((element, Right)));
            let mut next = self.child(element, Right);
            while self.child(next, Left) != NIL {
                parents.push(Some((next, Left)));
                next = self.child(next, Left);
            }
            self.set(parents[parents.len() - 1], self.child(next, Right));
            let black = !self.is_red(next);
            self.set(parents[place], next);
            parents[place + 1] = Some((next, Right));
            let (left, right) = (self.child(element, Left), self.child(element, Right));
            self.nodes[next as usize].child = [left, right];
            self.colour(next, self.is_red(element));
            black
        };
        if black {
            self.rb_delete_fixup(&mut parents);
        }
        self.parents = parents;
        let node = std::mem::take(&mut self.nodes[element as usize]);
        self.elements_in_tree -= 1;
        self.free.push(element);
        Some(node.key)
    }

    fn rb_delete_fixup(&mut self, parents: &mut Vec<Link>) {
        let mut depth = parents.len() - 1;
        let mut x = self.at(parents[depth]);
        while x != self.root && !self.is_red(x) {
            let par = self.at(parents[depth - 1]);
            let side = if x == self.child(par, Left) { Left } else { Right };
            let other = side.other();
            let mut w = self.child(par, other);
            if self.is_red(w) {
                self.colour(w, false);
                self.colour(par, true);
                self.rotate(parents[depth - 1], side);
                parents.truncate(depth + 1);
                parents[depth] = Some((w, side));
                parents.push(Some((par, side)));
                depth += 1;
                w = self.child(par, other);
            }
            if !self.is_red(self.child(w, side)) && !self.is_red(self.child(w, other)) {
                self.colour(w, true);
                x = par;
                depth -= 1;
                continue;
            }
            if !self.is_red(self.child(w, other)) {
                self.colour(self.child(w, side), false);
                self.colour(w, true);
                self.rotate(Some((par, other)), other);
                w = self.child(par, other);
            }
            self.colour(w, self.is_red(par));
            self.colour(par, false);
            self.colour(self.child(w, other), false);
            self.rotate(parents[depth - 1], side);
            x = self.root;
            break;
        }
        self.colour(x, false);
    }

    /// `delete_tree`
    pub fn clear(&mut self) {
        *self = Tree::default();
    }

    /// Takes all keys out, in no order; for a node that was deleted before comes a default.
    pub fn drain(&mut self) -> impl Iterator<Item = K> + '_ {
        self.free.clear();
        (self.root, self.elements_in_tree) = (NIL, 0);
        self.nodes.drain(1..).map(|node| node.key)
    }

    /// `reset_tree`: as `clear`, but the memory stays.
    pub fn reset(&mut self) {
        self.nodes.truncate(1);
        self.free.clear();
        (self.root, self.elements_in_tree) = (NIL, 0);
    }

    /// `tree_search_key`: the record of the first or last key that `flag` asks for.
    pub fn search_key(
        &self,
        path: &mut Path,
        flag: RkeyFunction,
        mut compare: impl FnMut(&K, u32) -> Ordering,
    ) -> Option<u32> {
        use RkeyFunction::*;
        let (mut left_step, mut right_step, mut equal) = (None, None, None);
        path.parents.clear();
        path.parents.push(NIL);
        let mut element = self.root;
        while element != NIL {
            path.parents.push(element);
            let here = Some(path.parents.len());
            let node = &self.nodes[element as usize];
            let mut order = compare(&node.key, node.rec);
            if order == Ordering::Equal {
                order = match flag {
                    ReadKeyExact | ReadKeyOrNext => {
                        equal = here;
                        Ordering::Greater
                    }
                    ReadBeforeKey => Ordering::Greater,
                    ReadAfterKey => Ordering::Less,
                    ReadPrefixLast | ReadPrefixLastOrPrev => {
                        equal = here;
                        Ordering::Less
                    }
                    _ => return self.found(path, None),
                };
            }
            if order == Ordering::Less {
                right_step = here;
                element = self.child(element, Right);
            } else {
                left_step = here;
                element = self.child(element, Left);
            }
        }
        let last = match flag {
            ReadKeyExact | ReadPrefixLast => equal,
            ReadKeyOrNext => equal.or(left_step),
            ReadAfterKey => left_step,
            ReadPrefixLastOrPrev => equal.or(right_step),
            ReadBeforeKey => right_step,
            _ => None,
        };
        self.found(path, last)
    }

    /// The path ends at the node it found: `last_pos`.
    fn found(&self, path: &mut Path, length: Option<usize>) -> Option<u32> {
        path.parents.truncate(length.unwrap_or(0));
        length.map(|_| self.nodes[path.parents[path.parents.len() - 1] as usize].rec)
    }

    /// `tree_search_edge`: the first record, or with `last` the last one.
    pub fn search_edge(&self, path: &mut Path, last: bool) -> Option<u32> {
        let side = if last { Right } else { Left };
        path.parents.clear();
        path.parents.push(NIL);
        let mut element = self.root;
        while element != NIL {
            path.parents.push(element);
            element = self.child(element, side);
        }
        let length = path.parents.len();
        self.found(path, (length > 1).then_some(length))
    }

    /// `tree_search_next`: the record behind the one the path leads to, or with `back` the one before it.
    pub fn search_next(&self, path: &mut Path, back: bool) -> Option<u32> {
        let forward = if back { Left } else { Right };
        let mut x = path.current();
        if x == NIL {
            return None;
        }
        if self.child(x, forward) != NIL {
            x = self.child(x, forward);
            path.parents.push(x);
            while self.child(x, forward.other()) != NIL {
                x = self.child(x, forward.other());
                path.parents.push(x);
            }
            return Some(self.nodes[x as usize].rec);
        }
        loop {
            path.parents.pop();
            let y = path.current();
            if y == NIL {
                return None;
            }
            if x != self.child(y, forward) {
                return Some(self.nodes[y as usize].rec);
            }
            x = y;
        }
    }

    /// `tree_record_pos`: about how many keys are before this one, as the way to it tells.
    pub fn record_pos(&self, flag: RkeyFunction, mut compare: impl FnMut(&K, u32) -> Ordering) -> u64 {
        let (mut left, mut right) = (1.0, self.elements_in_tree as f64);
        let after = match flag {
            RkeyFunction::ReadKeyExact | RkeyFunction::ReadBeforeKey => false,
            RkeyFunction::ReadAfterKey => true,
            _ => return HA_POS_ERROR,
        };
        let mut element = self.root;
        while element != NIL {
            let node = &self.nodes[element as usize];
            let order = compare(&node.key, node.rec);
            if order == Ordering::Less || (order == Ordering::Equal && after) {
                element = self.child(element, Right);
                left = (left + right) / 2.0;
            } else {
                element = self.child(element, Left);
                right = (left + right) / 2.0;
            }
        }
        (if after { left } else { right }) as u64
    }
}

impl Path {
    /// `last_pos` is no pointer: there is no current node.
    pub fn is_empty(&self) -> bool {
        self.parents.is_empty()
    }

    pub fn clear(&mut self) {
        self.parents.clear();
    }

    fn current(&self) -> u32 {
        self.parents.last().copied().unwrap_or(NIL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The black nodes on the way down, the same on every one; no red node has a red child.
    fn check(tree: &Tree<u16>, node: u32) -> u32 {
        if node == NIL {
            return 0;
        }
        let [left, right] = tree.nodes[node as usize].child;
        assert!(!tree.is_red(node) || (!tree.is_red(left) && !tree.is_red(right)));
        let black = check(tree, left);
        assert_eq!(black, check(tree, right));
        black + u32::from(!tree.is_red(node))
    }

    #[test]
    fn stays_a_red_black_tree() {
        let mut tree = Tree::default();
        let mut seed = 1_u32;
        let mut model = std::collections::BTreeSet::new();
        for step in 0..6000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let n = (seed >> 16) as u16 % 700;
            let compare = |a: &u16, _: u32| a.cmp(&n);
            // It grows, then shrinks.
            if seed >> 8 & 7 < if step < 3000 { 5 } else { 2 } {
                assert_eq!(tree.insert(|| n, n.into(), compare), model.insert(u32::from(n)));
            } else {
                assert_eq!(tree.delete(compare).is_some(), model.remove(&n.into()));
            }
            if step % 50 == 0 {
                check(&tree, tree.root);
                let mut path = Path::default();
                let mut found = Vec::new();
                let mut next = tree.search_edge(&mut path, false);
                while let Some(rec) = next {
                    found.push(rec);
                    next = tree.search_next(&mut path, false);
                }
                assert!(found.iter().eq(&model));
            }
        }
    }
}
