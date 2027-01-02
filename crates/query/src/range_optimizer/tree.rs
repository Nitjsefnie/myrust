// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/tree.h, sql/range_optimizer/tree.cc.

//! What a condition says about the parts of keys: for each key a tree of intervals, each of which may lead on to intervals of a later part.
//!
//! MySQL keeps the intervals of a part in a red-black tree, whose form no one sees; here they are a sorted list.

use handler::{Field, RkeyFunction};
use session::SqlMode;
use std::cell::Cell;
use std::cmp::Ordering;
use std::rc::Rc;

pub const NO_MIN_RANGE: u32 = 1;
pub const NO_MAX_RANGE: u32 = 2;
pub const NEAR_MIN: u32 = 4;
pub const NEAR_MAX: u32 = 8;
/// The range is one value, and of a unique key one row; the value is NULL.
pub const UNIQUE_RANGE: u32 = 16;
pub const EQ_RANGE: u32 = 32;
pub const NULL_RANGE: u32 = 64;
/// The range is what lies to a rectangle as `rkey_func_flag` says.
pub const GEOM_FLAG: u32 = 128;

/// `SEL_ROOT::Type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootType {
    KeyRange,
    /// The value it is compared with is not known yet.
    MaybeKey,
    Impossible,
}

/// `SEL_ROOT`: the intervals of one part of a key.
#[derive(Clone, Debug)]
pub struct SelRoot {
    pub kind: RootType,
    pub part: u16,
    pub is_ascending: bool,
    pub field: Rc<Field>,
    pub args: Vec<SelArg>,
}

/// `SEL_ARG`: an interval. A value is an image of the part as it stands in a key, with its NULL byte.
#[derive(Clone, Debug, Default)]
pub struct SelArg {
    pub min_value: Rc<[u8]>,
    pub max_value: Rc<[u8]>,
    pub min_flag: u32,
    pub max_flag: u32,
    pub maybe_flag: bool,
    /// With `GEOM_FLAG`
    pub rkey_func_flag: Option<RkeyFunction>,
    pub next_key_part: Option<Rc<SelRoot>>,
}

/// A place on the line of values: before all, just before or behind a value, or behind all.
#[derive(Clone, Debug)]
enum Place {
    Start,
    At(Rc<[u8]>, bool),
    End,
}

/// The two values as a key has them, NULL first.
fn compare_values(field: &Field, sql_mode: SqlMode, a: &[u8], b: &[u8]) -> Ordering {
    if !field.is_nullable() {
        return field.key_cmp_keys(sql_mode, a, b);
    }
    match (a[0] != 0, b[0] != 0) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => field.key_cmp_keys(sql_mode, &a[1..], &b[1..]),
    }
}

impl Place {
    /// `sel_cmp`
    fn cmp(&self, other: &Place, field: &Field, sql_mode: SqlMode) -> Ordering {
        match (self, other) {
            (Place::Start, Place::Start) | (Place::End, Place::End) => Ordering::Equal,
            (Place::Start, _) | (_, Place::End) => Ordering::Less,
            (Place::End, _) | (_, Place::Start) => Ordering::Greater,
            (Place::At(a, x), Place::At(b, y)) => compare_values(field, sql_mode, a, b).then(x.cmp(y)),
        }
    }
}

impl SelArg {
    /// The interval of one value.
    pub fn value(value: Vec<u8>) -> SelArg {
        let value: Rc<[u8]> = value.into();
        SelArg {
            min_value: value.clone(),
            max_value: value,
            ..Default::default()
        }
    }

    /// `set_gis_index_read_function`
    pub fn set_gis_index_read_function(&mut self, f: RkeyFunction) {
        (self.min_flag, self.max_flag) = (GEOM_FLAG, NO_MAX_RANGE);
        self.rkey_func_flag = Some(f);
    }

    fn is_geometric(&self) -> bool {
        self.min_flag & GEOM_FLAG != 0
    }

    fn start(&self) -> Place {
        match self.min_flag & NO_MIN_RANGE != 0 {
            true => Place::Start,
            false => Place::At(self.min_value.clone(), self.min_flag & NEAR_MIN != 0),
        }
    }

    fn end(&self) -> Place {
        match self.max_flag & NO_MAX_RANGE != 0 {
            true => Place::End,
            false => Place::At(self.max_value.clone(), self.max_flag & NEAR_MAX == 0),
        }
    }

    fn between(start: &Place, end: &Place, maybe_flag: bool, next_key_part: Option<Rc<SelRoot>>) -> SelArg {
        let mut arg = SelArg {
            maybe_flag,
            next_key_part,
            ..Default::default()
        };
        match start {
            Place::At(value, after) => {
                arg.min_value = value.clone();
                arg.min_flag = if *after { NEAR_MIN } else { 0 };
            }
            _ => arg.min_flag = NO_MIN_RANGE,
        }
        match end {
            Place::At(value, after) => {
                arg.max_value = value.clone();
                arg.max_flag = if *after { 0 } else { NEAR_MAX };
            }
            _ => arg.max_flag = NO_MAX_RANGE,
        }
        arg
    }

    pub fn is_everything(&self) -> bool {
        self.min_flag & NO_MIN_RANGE != 0 && self.max_flag & NO_MAX_RANGE != 0
    }

    /// `is_null_interval`
    pub fn is_null_interval(&self, field: &Field) -> bool {
        field.is_nullable()
            && self.max_flag & NO_MAX_RANGE == 0
            && self.max_value.first().is_some_and(|&b| b != 0)
            && self.min_flag & NO_MIN_RANGE == 0
            && self.min_value.first().is_some_and(|&b| b != 0)
            && self.max_flag & NEAR_MAX == 0
            && self.min_flag & NEAR_MIN == 0
    }

    /// Both ends are the same value.
    pub fn is_single_value(&self, field: &Field, sql_mode: SqlMode) -> bool {
        self.min_flag == 0
            && self.max_flag == 0
            && compare_values(field, sql_mode, &self.min_value, &self.max_value).is_eq()
    }

    /// The next part, if it is the one behind `part` and has intervals.
    pub fn following(&self, part: u16) -> Option<&Rc<SelRoot>> {
        let next = self.next_key_part.as_ref()?;
        (next.part == part + 1 && next.kind == RootType::KeyRange).then_some(next)
    }
}

impl SelRoot {
    pub fn new(field: &Rc<Field>, part: u16, is_ascending: bool, arg: SelArg) -> SelRoot {
        SelRoot {
            kind: RootType::KeyRange,
            part,
            is_ascending,
            field: field.clone(),
            args: vec![arg],
        }
    }

    pub fn of_type(kind: RootType, field: &Rc<Field>, part: u16) -> SelRoot {
        SelRoot {
            kind,
            part,
            is_ascending: true,
            field: field.clone(),
            args: vec![SelArg {
                maybe_flag: kind == RootType::MaybeKey,
                ..Default::default()
            }],
        }
    }

    pub fn may_become_smaller(&self) -> bool {
        self.kind == RootType::MaybeKey || self.args.iter().any(|a| a.maybe_flag)
    }

    /// The intervals in the order of the key.
    pub fn in_key_order(&self) -> Box<dyn Iterator<Item = &SelArg> + '_> {
        match self.is_ascending {
            true => Box::new(self.args.iter()),
            false => Box::new(self.args.iter().rev()),
        }
    }
}

type Key = Option<Rc<SelRoot>>;

/// The memory that intervals may take (`range_optimizer_max_mem_size`, 0: without limit), counted as MySQL takes it: from a
/// `MEM_ROOT`, which gives nothing back. Conditions on many parts of a key multiply their intervals.
pub struct RangeMemory {
    pub sql_mode: SqlMode,
    left: Cell<u64>,
}

impl RangeMemory {
    /// `sizeof(SEL_ROOT)`, `sizeof(SEL_ARG)`
    const ROOT: u64 = 32;
    const ARG: u64 = 88;

    pub fn new(thd: &session::Thd) -> RangeMemory {
        let most = thd.variables.range_optimizer_max_mem_size;
        RangeMemory {
            sql_mode: thd.variables.sql_mode,
            left: Cell::new(if most == 0 { u64::MAX } else { most }),
        }
    }

    /// `has_errors`: no more is there, and what was made is not whole.
    pub fn is_exceeded(&self) -> bool {
        self.left.get() == 0
    }

    pub fn take(&self, bytes: u64) {
        self.left.set(self.left.get().saturating_sub(bytes));
    }

    pub fn take_root(&self, args: usize) {
        self.take(Self::ROOT + Self::ARG * args as u64);
    }

    /// The intervals, to be changed: `clone_tree` if others see them too.
    fn own(&self, root: Rc<SelRoot>) -> SelRoot {
        if Rc::strong_count(&root) > 1 {
            self.take_root(root.args.len());
        }
        Rc::unwrap_or_clone(root)
    }
}

/// `eq_tree`
fn eq_tree(a: &Key, b: &Key, sql_mode: SqlMode) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Rc::ptr_eq(a, b) || same_roots(a, b, sql_mode),
        _ => false,
    }
}

fn same_roots(a: &SelRoot, b: &SelRoot, sql_mode: SqlMode) -> bool {
    a.kind == b.kind
        && a.part == b.part
        && a.args.len() == b.args.len()
        && a.args.iter().zip(&b.args).all(|(x, y)| {
            x.start().cmp(&y.start(), &a.field, sql_mode).is_eq()
                && x.end().cmp(&y.end(), &a.field, sql_mode).is_eq()
                && x.maybe_flag == y.maybe_flag
                && eq_tree(&x.next_key_part, &y.next_key_part, sql_mode)
        })
}

/// `get_sel_root_for_keypart`: the intervals of a part, where they are the same behind all intervals of the parts before it. `None`: they are
/// not.
#[expect(clippy::option_option)]
pub fn get_sel_root_for_keypart(part: usize, tree: Option<&SelRoot>, sql_mode: SqlMode) -> Option<Option<&SelRoot>> {
    let Some(root) = tree.filter(|r| r.kind == RootType::KeyRange && usize::from(r.part) != part) else {
        return Some(tree);
    };
    let mut behind = root
        .args
        .iter()
        .map(|arg| get_sel_root_for_keypart(part, arg.next_key_part.as_deref(), sql_mode));
    let first = behind.next()??;
    for next in behind {
        let is_same = match (first, next?) {
            (None, None) => true,
            (Some(a), Some(b)) => same_roots(a, b, sql_mode),
            _ => false,
        };
        if !is_same {
            return None;
        }
    }
    Some(first)
}

/// `and_all_keys`: every interval of the first goes on with the second.
fn and_all_keys(key1: Rc<SelRoot>, key2: Rc<SelRoot>, memory: &RangeMemory) -> Rc<SelRoot> {
    let mut root = memory.own(key1);
    if root.kind == RootType::MaybeKey {
        root.args[0].next_key_part = key_and(root.args[0].next_key_part.take(), Some(key2), memory);
        return Rc::new(root);
    }
    root.args.retain_mut(|arg| {
        let next = key_and(arg.next_key_part.take(), Some(key2.clone()), memory);
        let possible = next.as_ref().is_none_or(|n| n.kind != RootType::Impossible);
        arg.next_key_part = next;
        possible
    });
    if root.args.is_empty() {
        return Rc::new(SelRoot::of_type(RootType::Impossible, &root.field, root.part));
    }
    Rc::new(root)
}

/// `key_and`: the intervals that are in both.
pub fn key_and(key1: Key, key2: Key, memory: &RangeMemory) -> Key {
    if memory.is_exceeded() {
        return None;
    }
    let (mut key1, mut key2) = match (key1, key2) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a.or(b),
    };
    if key1.kind == RootType::Impossible {
        return Some(key1);
    }
    if key2.kind == RootType::Impossible {
        return Some(key2);
    }
    if key1.part != key2.part {
        if key1.part > key2.part {
            std::mem::swap(&mut key1, &mut key2);
        }
        return Some(and_all_keys(key1, key2, memory));
    }
    if key1.kind == RootType::MaybeKey {
        std::mem::swap(&mut key1, &mut key2);
    }
    if key2.kind == RootType::MaybeKey {
        let next = key2.args[0].next_key_part.clone();
        let mut root = memory.own(key1);
        if root.kind == RootType::MaybeKey {
            root.args[0].next_key_part = key_and(root.args[0].next_key_part.take(), next, memory);
            return Some(Rc::new(root));
        }
        // `maybe_smaller`
        root.args.iter_mut().for_each(|a| a.maybe_flag = true);
        let root = Rc::new(root);
        return Some(match next {
            Some(next) => and_all_keys(root, next, memory),
            None => root,
        });
    }
    // Rectangles have no order in which ranges could be cut: one of the two is taken.
    if key1.args[0].is_geometric() || key2.args[0].is_geometric() {
        return Some(key1);
    }
    let field = &key1.field;
    let mut args = Vec::new();
    let (mut i, mut j) = (0, 0);
    while let (Some(a), Some(b)) = (key1.args.get(i), key2.args.get(j)) {
        let (start_a, start_b) = (a.start(), b.start());
        let (end_a, end_b) = (a.end(), b.end());
        let start = if start_a.cmp(&start_b, field, memory.sql_mode).is_lt() {
            &start_b
        } else {
            &start_a
        };
        let a_ends_first = end_a.cmp(&end_b, field, memory.sql_mode).is_lt();
        let end = if a_ends_first { &end_a } else { &end_b };
        if start.cmp(end, field, memory.sql_mode).is_lt() {
            let next = key_and(a.next_key_part.clone(), b.next_key_part.clone(), memory);
            if next.as_ref().is_none_or(|n| n.kind != RootType::Impossible) {
                args.push(SelArg::between(start, end, a.maybe_flag | b.maybe_flag, next));
            }
        }
        if a_ends_first {
            i += 1;
        } else {
            j += 1;
        }
    }
    if args.is_empty() {
        return Some(Rc::new(SelRoot::of_type(RootType::Impossible, field, key1.part)));
    }
    memory.take_root(args.len());
    Some(Rc::new(SelRoot {
        args,
        field: key1.field.clone(),
        ..*key1
    }))
}

/// `key_or`: the intervals that are in one of them. `None`: nothing is known about the part.
pub fn key_or(key1: Key, key2: Key, memory: &RangeMemory) -> Key {
    if memory.is_exceeded() {
        return None;
    }
    let (key1, key2) = (key1?, key2?);
    if key1.kind == RootType::Impossible {
        return Some(key2);
    }
    if key2.kind == RootType::Impossible {
        return Some(key1);
    }
    if key1.part != key2.part {
        return None;
    }
    if key1.kind == RootType::MaybeKey {
        return Some(key1);
    }
    if key2.kind == RootType::MaybeKey {
        return Some(key2);
    }
    if key1.args[0].is_geometric() || key2.args[0].is_geometric() {
        return None;
    }
    let field = &key1.field;
    // Every place where an interval begins or ends, in order.
    let mut places: Vec<Place> = Vec::new();
    for arg in key1.args.iter().chain(&key2.args) {
        places.extend([arg.start(), arg.end()]);
    }
    places.sort_by(|a, b| a.cmp(b, field, memory.sql_mode));
    places.dedup_by(|a, b| a.cmp(b, field, memory.sql_mode).is_eq());
    let (mut i, mut j) = (0, 0);
    let mut args: Vec<SelArg> = Vec::new();
    for pair in places.windows(2) {
        let covering = |args: &[SelArg], at: &mut usize| {
            while args
                .get(*at)
                .is_some_and(|a| a.end().cmp(&pair[0], field, memory.sql_mode).is_le())
            {
                *at += 1;
            }
            let found = args
                .get(*at)
                .filter(|a| a.start().cmp(&pair[0], field, memory.sql_mode).is_le());
            found.cloned()
        };
        let (next, maybe) = match (covering(&key1.args, &mut i), covering(&key2.args, &mut j)) {
            (None, None) => continue,
            (Some(a), None) | (None, Some(a)) => (a.next_key_part, a.maybe_flag),
            (Some(a), Some(b)) => (
                key_or(a.next_key_part, b.next_key_part, memory),
                a.maybe_flag | b.maybe_flag,
            ),
        };
        let new = SelArg::between(&pair[0], &pair[1], maybe, next);
        match args.last_mut() {
            Some(last)
                if last.end().cmp(&pair[0], field, memory.sql_mode).is_eq()
                    && last.maybe_flag == new.maybe_flag
                    && eq_tree(&last.next_key_part, &new.next_key_part, memory.sql_mode) =>
            {
                (last.max_value, last.max_flag) = (new.max_value, new.max_flag);
            }
            _ => args.push(new),
        }
    }
    if let [all] = &args[..]
        && all.is_everything()
        && all.next_key_part.is_none()
    {
        let maybe = SelRoot::of_type(RootType::MaybeKey, field, key1.part);
        return all.maybe_flag.then(|| Rc::new(maybe));
    }
    // MySQL puts the new ones between those of the first.
    memory.take_root(args.len().saturating_sub(key1.args.len()));
    Some(Rc::new(SelRoot {
        args,
        field: key1.field.clone(),
        ..*key1
    }))
}

/// `sel_add`: puts the intervals of a part in front of those of later parts.
pub fn sel_add(key1: Key, key2: Key, memory: &RangeMemory) -> Key {
    key_and(key1, key2, memory)
}

/// `SEL_TREE::Type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreeType {
    Impossible,
    Always,
    #[default]
    Key,
}

/// `SEL_TREE`: what a condition says about each key; `None` where a function returns one says that it says nothing.
#[derive(Clone, Debug, Default)]
pub struct SelTree {
    pub kind: TreeType,
    pub keys: Vec<Key>,
    /// `merges`: disjunctions of which each side can use a key of its own (`SEL_IMERGE`).
    pub merges: Vec<Vec<SelTree>>,
    /// `ror_scans_map`: the keys whose ranges give the rows in the order of their positions.
    pub ror_scans: u64,
    /// The intervals have rows for which the condition does not hold.
    pub inexact: bool,
}

impl SelTree {
    pub fn new(keys: usize) -> SelTree {
        SelTree {
            keys: vec![None; keys],
            ..Default::default()
        }
    }
    pub fn of_type(kind: TreeType, keys: usize) -> SelTree {
        SelTree {
            kind,
            ..SelTree::new(keys)
        }
    }
    pub fn has_keys(&self) -> bool {
        self.keys.iter().any(Option::is_some)
    }
}

/// `tree_and`
pub fn tree_and(tree1: Option<SelTree>, tree2: Option<SelTree>, memory: &RangeMemory) -> Option<SelTree> {
    let (mut tree1, tree2) = match (tree1, tree2) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => {
            let mut one = a.or(b)?;
            one.inexact = true;
            return Some(one);
        }
    };
    if tree1.kind == TreeType::Impossible || tree2.kind == TreeType::Always {
        return Some(tree1);
    }
    if tree2.kind == TreeType::Impossible || tree1.kind == TreeType::Always {
        return Some(tree2);
    }
    for (key1, key2) in tree1.keys.iter_mut().zip(tree2.keys) {
        *key1 = key_and(key1.take(), key2, memory);
        if key1.as_ref().is_some_and(|k| k.kind == RootType::Impossible) {
            tree1.kind = TreeType::Impossible;
            return Some(tree1);
        }
    }
    tree1.inexact |= tree2.inexact;
    tree1.merges.extend(tree2.merges);
    Some(tree1)
}

/// `sel_trees_can_be_ored`
fn sel_trees_can_be_ored(tree1: &SelTree, tree2: &SelTree) -> bool {
    let same_part = |(a, b): (&Key, &Key)| matches!((a, b), (Some(a), Some(b)) if a.part == b.part);
    tree1.keys.iter().zip(&tree2.keys).any(same_part)
}

/// `remove_nonrange_trees`: a key that is not limited from its first part on cannot be read by ranges. `true`: none is left.
fn remove_nonrange_trees(tree: &mut SelTree) -> bool {
    for key in &mut tree.keys {
        if key.as_ref().is_some_and(|k| k.part > 0) {
            *key = None;
        }
    }
    !tree.has_keys()
}

/// `SEL_IMERGE::or_sel_tree_with_checks`: adds a side to a disjunction, or widens one that has the same key. `None`: all rows.
fn or_to_merge(
    remove_jump_scans: bool,
    mut merge: Vec<SelTree>,
    tree: &SelTree,
    memory: &RangeMemory,
) -> Option<Vec<SelTree>> {
    for side in &mut merge {
        if sel_trees_can_be_ored(side, tree) {
            let wider = tree_or(remove_jump_scans, Some(side.clone()), Some(tree.clone()), memory);
            *side = wider.filter(|t| t.kind != TreeType::Always)?;
            return Some(merge);
        }
    }
    merge.push(tree.clone());
    Some(merge)
}

/// `tree_or`
pub fn tree_or(
    remove_jump_scans: bool,
    tree1: Option<SelTree>,
    tree2: Option<SelTree>,
    memory: &RangeMemory,
) -> Option<SelTree> {
    let (mut tree1, mut tree2) = (tree1?, tree2?);
    if tree1.kind == TreeType::Impossible || tree2.kind == TreeType::Always {
        return Some(tree2);
    }
    if tree2.kind == TreeType::Impossible || tree1.kind == TreeType::Always {
        return Some(tree1);
    }
    let count = tree1.keys.len();
    let inexact = tree1.inexact | tree2.inexact;
    for tree in [&mut tree1, &mut tree2] {
        let mut keys = tree.keys.iter().flatten();
        if keys.any(|k| k.kind == RootType::KeyRange) {
            tree.merges.clear();
        }
    }
    if sel_trees_can_be_ored(&tree1, &tree2) {
        for (key1, key2) in tree1.keys.iter_mut().zip(tree2.keys) {
            *key1 = key_or(key1.take(), key2, memory);
        }
        tree1.inexact = inexact;
        return tree1.has_keys().then_some(tree1);
    }
    let all = |merges: Vec<Vec<SelTree>>| match merges.is_empty() {
        true => None,
        false => Some(SelTree {
            merges,
            inexact,
            ..SelTree::new(count)
        }),
    };
    match (tree1.merges.is_empty(), tree2.merges.is_empty()) {
        (true, true) => {
            if remove_jump_scans && (remove_nonrange_trees(&mut tree1) | remove_nonrange_trees(&mut tree2)) {
                return None;
            }
            all(vec![vec![tree1, tree2]])
        }
        (false, false) => {
            // `imerge_list_or_list`: only the first of each.
            let mut merge = tree1.merges.swap_remove(0);
            for side in &tree2.merges[0] {
                merge = or_to_merge(remove_jump_scans, merge, side, memory)?;
            }
            all(vec![merge])
        }
        (first, _) => {
            if first {
                std::mem::swap(&mut tree1, &mut tree2);
            }
            if remove_jump_scans && remove_nonrange_trees(&mut tree2) {
                return None;
            }
            // `imerge_list_or_tree`
            let merges = tree1.merges.into_iter();
            all(merges
                .filter_map(|m| or_to_merge(remove_jump_scans, m, &tree2, memory))
                .collect())
        }
    }
}
