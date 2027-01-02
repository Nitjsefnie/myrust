// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/partition_pruning.cc.

//! Which partitions a condition leaves: its intervals on the partitioning columns, as if these were a key, and for each the partitions that
//! its values are in.

use crate::range_optimizer::*;
use crate::sql_optimizer::Optimizer;
use handler::{
    Bitmap, InInterval, KeyPart, PartInterval, PartitionInfo, PartitionIterator, TablePartitions, TableShare,
    store_key_image_to_rec,
};
use item::{INNER_TABLE_BIT, ItemId, TableId};
use session::{Reported, Thd};
use std::rc::Rc;
use std::sync::Arc;

/// `PART_PRUNE_PARAM`
struct Pruning<'a> {
    thd: &'a mut Thd,
    share: Arc<TableShare>,
    info: Arc<PartitionInfo>,
    part_info: &'a mut TablePartitions,
    key: &'a [KeyPart],
    used: Bitmap,
    /// How many of the parts are columns of the partitions; the rest are those of the subpartitions.
    part_fields: usize,
    ignore_part_fields: bool,
    min_key: Vec<u8>,
    max_key: Vec<u8>,
    min_flag: u32,
    max_flag: u32,
    /// The partitions that the intervals on the way here leave.
    parts: Vec<u32>,
    /// `arg_stack`: the part and the value of each interval on the way.
    args: Vec<(u16, Rc<[u8]>)>,
}

/// What `find_used_partitions` says: nothing is left, something is, or all of it is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    Nothing,
    Some,
    All,
}

impl Pruning<'_> {
    fn begin(&mut self) {
        self.ignore_part_fields = false;
        self.min_key.clear();
        self.max_key.clear();
        (self.min_flag, self.max_flag) = (0, 0);
        self.parts = (0..self.info.num_parts).collect();
        self.args.clear();
    }

    fn mark(&mut self, part: u32, subparts: impl Iterator<Item = u32>) {
        let n = self.info.num_subparts.max(1);
        subparts.for_each(|sub| self.used.set(part * n + sub));
    }

    fn is_last(&self, part: usize, of_subparts: bool) -> bool {
        match of_subparts {
            true => part + 1 == self.key.len() && part >= self.part_fields,
            false => part + 1 == self.part_fields,
        }
    }

    /// `find_used_partitions`
    fn find(&mut self, root: &SelRoot) -> Left {
        let mut left = Left::Nothing;
        for arg in root.in_key_order() {
            match self.find_in(root, arg) {
                Left::All => return Left::All,
                Left::Some => left = Left::Some,
                Left::Nothing => {}
            }
        }
        left
    }

    fn find_in(&mut self, root: &SelRoot, arg: &SelArg) -> Left {
        let part = root.part as usize;
        self.args.push((root.part, arg.min_value.clone()));
        let found = if self.ignore_part_fields && part < self.part_fields {
            self.next(arg)
        } else if root.kind == RootType::KeyRange {
            self.range(root, arg, part)
        } else {
            self.next(arg)
        };
        self.args.pop();
        found
    }

    fn next(&mut self, arg: &SelArg) -> Left {
        match &arg.next_key_part {
            Some(next) => self.find(&next.clone()),
            None => Left::All,
        }
    }

    /// Goes on with what an interval leaves of the partitions; if that says nothing, they are used whole.
    fn next_with_parts(&mut self, arg: &SelArg, parts: Vec<u32>, ignore: bool) -> Left {
        let all = std::mem::replace(&mut self.parts, parts);
        let before = std::mem::replace(&mut self.ignore_part_fields, ignore);
        let mut left = self.next(arg);
        self.ignore_part_fields = before;
        let parts = std::mem::replace(&mut self.parts, all);
        if left == Left::All {
            left = if parts.is_empty() { Left::Nothing } else { Left::Some };
            let n = self.info.num_subparts.max(1);
            parts.into_iter().for_each(|part| self.mark(part, 0..n));
        }
        left
    }

    fn range(&mut self, root: &SelRoot, arg: &SelArg, part: usize) -> Left {
        let of_parts = part < self.part_fields;
        let (min, min_flag, max, max_flag) = get_ends(arg, root.is_ascending);
        if of_parts && self.part_info.can_use_interval(&self.share, false) {
            let before = (self.min_key.len(), self.max_key.len());
            let flags = (self.min_flag, self.max_flag);
            self.push(min, min_flag, max, max_flag);
            let next = arg
                .following(root.part)
                .filter(|next| (next.part as usize) < self.part_fields);
            let is_equality = min_flag == 0 && max_flag == 0 && min == max;
            let left = match next {
                Some(next) if is_equality => self.find(&next.clone()),
                next => {
                    if let Some(next) = next {
                        self.push_ends(next);
                    }
                    self.interval(arg, part)
                }
            };
            self.min_key.truncate(before.0);
            self.max_key.truncate(before.1);
            (self.min_flag, self.max_flag) = flags;
            return left;
        }
        if !of_parts && self.is_last(part, true) && self.part_info.can_use_interval(&self.share, true) {
            return self.subpart_interval(min, min_flag, max, max_flag);
        }
        let is_single = min_flag == 0 && max_flag == 0 && min == max;
        if !is_single {
            if part + 1 >= self.part_fields {
                return Left::All;
            }
            let parts = self.parts.clone();
            return match self.next_with_parts(arg, parts, true) {
                left @ (Left::Nothing | Left::Some) => left,
                Left::All => Left::All,
            };
        }
        let on_way = |this: &Self, range: std::ops::Range<usize>| {
            range.clone().all(|p| this.args.iter().any(|a| a.0 as usize == p))
        };
        if self.is_last(part, false) && on_way(self, 0..self.part_fields) {
            let row = self.row();
            let share = self.share.clone();
            return match self.part_info.get_part_partition_id(self.thd, &share, &row) {
                Ok(id) => self.next_with_parts(arg, vec![id], false),
                Err(_) => Left::Nothing,
            };
        }
        if self.is_last(part, true) && on_way(self, self.part_fields..self.key.len()) {
            let row = self.row();
            let share = self.share.clone();
            let Ok(sub) = self.part_info.get_subpartition_id(self.thd, &share, &row) else {
                return Left::Nothing;
            };
            return self.mark_subparts(&[sub]);
        }
        self.next(arg)
    }

    fn push(&mut self, min: &[u8], min_flag: u32, max: &[u8], max_flag: u32) {
        if min_flag & NO_MIN_RANGE == 0 && self.min_flag & (NO_MIN_RANGE | NEAR_MIN) == 0 {
            self.min_key.extend(min);
        }
        if max_flag & NO_MAX_RANGE == 0 && self.max_flag & (NO_MAX_RANGE | NEAR_MAX) == 0 {
            self.max_key.extend(max);
        }
        self.min_flag |= min_flag;
        self.max_flag |= max_flag;
    }

    /// `store_min_key`, `store_max_key`: what the columns behind say about the two ends.
    fn push_ends(&mut self, next: &Rc<SelRoot>) {
        let mut at = Some(next.clone());
        while let Some(root) = at.filter(|root| (root.part as usize) < self.part_fields) {
            if self.min_flag & (NO_MIN_RANGE | NEAR_MIN) != 0 {
                break;
            }
            let Some(first) = root.in_key_order().next() else { break };
            let (min, flag, ..) = get_ends(first, root.is_ascending);
            self.push(min, flag, &[], 0);
            at = first.following(root.part).cloned();
        }
        let mut at = Some(next.clone());
        while let Some(root) = at.filter(|root| (root.part as usize) < self.part_fields) {
            if self.max_flag & (NO_MAX_RANGE | NEAR_MAX) != 0 {
                break;
            }
            let Some(last) = root.in_key_order().last() else { break };
            let (.., max, flag) = get_ends(last, root.is_ascending);
            self.push(&[], 0, max, flag);
            at = last.following(root.part).cloned();
        }
    }

    /// An interval of the columns of the partitions.
    fn interval(&mut self, arg: &SelArg, part: usize) -> Left {
        let mut iterator = InInterval::All;
        if self.args.first().is_some_and(|a| a.0 == 0) {
            let store_length: Vec<u32> = self.key.iter().map(|p| u32::from(p.store_length)).collect();
            let interval = PartInterval {
                store_length: &store_length,
                min: &self.min_key.clone(),
                max: &self.max_key.clone(),
                no_min_range: self.min_key.is_empty(),
                no_max_range: self.max_key.is_empty(),
                near_min: self.min_flag & NEAR_MIN != 0,
                near_max: self.max_flag & NEAR_MAX != 0,
            };
            let share = self.share.clone();
            iterator = self
                .part_info
                .part_iter_for_interval(self.thd, &share, &interval, false);
        }
        let parts = match iterator {
            InInterval::None => return Left::Nothing,
            InInterval::All => PartitionIterator::of(0..self.info.num_parts).partitions(&self.info),
            InInterval::Some(iterator) => iterator.partitions(&self.info),
        };
        self.next_with_parts(arg, parts, part + 1 < self.part_fields)
    }

    fn subpart_interval(&mut self, min: &[u8], min_flag: u32, max: &[u8], max_flag: u32) -> Left {
        let interval = PartInterval {
            store_length: &[],
            min,
            max,
            no_min_range: min_flag & NO_MIN_RANGE != 0,
            no_max_range: max_flag & NO_MAX_RANGE != 0,
            near_min: min_flag & NEAR_MIN != 0,
            near_max: max_flag & NEAR_MAX != 0,
        };
        let share = self.share.clone();
        match self.part_info.part_iter_for_interval(self.thd, &share, &interval, true) {
            InInterval::None => Left::Nothing,
            InInterval::All => Left::All,
            InInterval::Some(iterator) => {
                let subs = iterator.partitions(&PartitionInfo::default());
                self.mark_subparts(&subs)
            }
        }
    }

    fn mark_subparts(&mut self, subs: &[u32]) -> Left {
        for part in self.parts.clone() {
            self.mark(part, subs.iter().copied());
        }
        Left::Some
    }

    /// `store_selargs_to_rec`: a row with the values of the intervals on the way.
    fn row(&mut self) -> handler::Record {
        let mut row = self.share.new_record();
        for (part, value) in &self.args {
            let field = &self.share.fields[self.key[*part as usize].field_index as usize];
            store_key_image_to_rec(self.thd, field, &mut row, value);
        }
        row
    }
}

impl Optimizer<'_, '_> {
    /// `prune_partitions`: leaves only the partitions to be read in which rows for the condition can be.
    pub fn prune_partitions(&mut self, table: TableId, cond: Option<ItemId>) -> Result<(), Reported> {
        let open = &self.r.tables[table];
        let share = open.share.clone();
        let (Some(part_info), Some(cond)) = (&open.part_info, cond) else {
            return Ok(());
        };
        if part_info.read_partitions.iter().next().is_none() {
            return Ok(());
        }
        let info = part_info.info.clone();
        // `create_partition_index_description`
        let fields = info.part_fields.iter().chain(&info.subpart_fields);
        let mut key = Vec::new();
        for (i, &number) in fields.enumerate() {
            let field = &share.fields[number as usize];
            // Text that an expression sees as weights cannot be told by intervals.
            if info.charset_fields.contains(&number) && i < info.part_fields.len() {
                return Ok(());
            }
            key.push(KeyPart::init_from_field(field));
        }
        let param = RangeOptParam {
            table,
            tab: usize::MAX,
            keys: vec![0],
            spatial: 0,
            fields: share.fields.iter().cloned().map(Rc::new).collect(),
            key_parts: vec![key.clone()],
            prev_tables: INNER_TABLE_BIT,
            read_tables: INNER_TABLE_BIT,
            current_table: self.r.lex[table].map,
            remove_jump_scans: false,
            use_index_statistics: Default::default(),
            memory: RangeMemory::new(self.r.thd),
        };
        let tree = self.with_ranges(None, |ranges| ranges.range_tree(&param, cond))?;
        let Some(tree) = tree.filter(|tree| tree.kind != TreeType::Always) else {
            return Ok(());
        };
        let thd = &mut *self.r.thd;
        let mut part_info = self.r.tables[table].part_info.take().expect("seen above");
        let count = part_info.read_partitions.len();
        let mut pruning = Pruning {
            thd,
            share,
            part_fields: info.part_fields.len(),
            info,
            part_info: &mut part_info,
            key: &key,
            used: Bitmap::new(count),
            ignore_part_fields: false,
            min_key: Vec::new(),
            max_key: Vec::new(),
            min_flag: 0,
            max_flag: 0,
            parts: Vec::new(),
            args: Vec::new(),
        };
        let mut says_something = true;
        if tree.kind == TreeType::Impossible {
        } else if tree.merges.is_empty() {
            pruning.begin();
            says_something = match &tree.keys[0] {
                Some(root) => pruning.find(root) != Left::All,
                None => false,
            };
        } else {
            // `find_used_partitions_imerge_list`: what every one of the disjunctions leaves
            let mut all = Bitmap::full(count);
            for merge in &tree.merges {
                pruning.used.clear_all();
                let is_all = merge.iter().any(|tree| {
                    pruning.begin();
                    tree.keys[0].as_ref().is_none_or(|root| pruning.find(root) == Left::All)
                });
                if !is_all {
                    all.intersect(&pruning.used);
                }
            }
            pruning.used = all;
        }
        let used = pruning.used;
        if says_something {
            part_info.read_partitions.intersect(&used);
        }
        self.r.tables[table].part_info = Some(part_info);
        self.r.thd.check_error()
    }

    /// `prune_table_partitions`
    pub fn prune_table_partitions(&mut self, where_cond: Option<ItemId>) -> Result<(), Reported> {
        for table in self.r.lex[self.block].leaf_tables.clone() {
            let open = self.r.tables.tables.get(table.0 as usize);
            if open.is_none_or(|t| t.as_ref().is_none_or(|t| t.part_info.is_none())) {
                continue;
            }
            let cond = self.r.lex[table].join_cond.or(where_cond);
            self.prune_partitions(table, cond)?;
        }
        Ok(())
    }
}
