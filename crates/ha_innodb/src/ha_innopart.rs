// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innopart.cc, sql/partitioning/partition_handler.cc (Partition_helper).

//! Tables with partitions. InnoDB has a table of its own for each of them (`t#p#p0.ibd`), and `HaInnopart` a `HaInnobase` for each of these.

use crate::create_info::is_shared_tablespace;
use crate::ha_innodb::{
    HaInnobase, autoinc_max, changes_in_read_only_mode, convert_error, refuse_in_read_only_mode, warn_read_only_mode,
};
use crate::hton::{InnobaseHton, dd_set_autoinc, open_dict_table};
use dd::{Partition, PartitionIndex, Table as DdTable};
use errors::{ER_ILLEGAL_HA_CREATE_OPTION, ER_READ_ONLY_MODE, HaError};
use handler::*;
use innodb::db0err::*;
use innodb::dict0dict::dict_sys;
use innodb::dict0mem::dict_table_t;
use innodb::dict0persist::dict_persist_evict;
use innodb::fil0fil::fil_path_to_space_name;
use innodb::srv0srv::high_level_read_only;
use innodb::univ::{TRX_SYS_SPACE, table_id_t};
use parking_lot::Mutex;
use session::Thd;
use std::any::Any;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;
use strings::{my_charset_filename, my_charset_utf8mb3_general_ci as system_charset_info, my_convert};

/// Those with rows of their own, each with the partition it is a part of.
pub fn leaf_partitions(t: &DdTable) -> Vec<(&Partition, Option<&Partition>)> {
    let of = |p: &'_ Partition| -> bool { p.subpartitions.is_empty() };
    let mut all = Vec::new();
    for part in &t.partitions {
        if of(part) {
            all.push((part, None));
        }
        all.extend(part.subpartitions.iter().map(|sub| (part, Some(sub))));
    }
    all
}

fn leaf_partitions_mut(t: &mut DdTable) -> Vec<&mut Partition> {
    let mut all = Vec::new();
    for part in &mut t.partitions {
        if part.subpartitions.is_empty() {
            all.push(part);
        } else {
            all.extend(&mut part.subpartitions);
        }
    }
    all
}

/// `dict_name::convert_to_space`: the name of the tablespace in the dictionary, from that of its file. What is encoded has no `#`.
pub(crate) fn space_name(path: &str) -> String {
    let decoded = |name: &str| {
        let mut to = vec![0; name.len() * 3 + 1];
        let (length, errors) = my_convert(&mut to, system_charset_info, name.as_bytes(), my_charset_filename);
        to.truncate(length);
        match String::from_utf8(to) {
            Ok(to) if errors == 0 => to,
            _ => name.to_owned(),
        }
    };
    let name = fil_path_to_space_name(path);
    let parts = name.split('/').map(|name| match name.starts_with("#sql") {
        true => name.to_owned(),
        false => name.split('#').map(decoded).collect::<Vec<_>>().join("#"),
    });
    parts.collect::<Vec<_>>().join("/")
}

/// A name as it stands in that of a file
pub(crate) fn file_name(name: &[u8]) -> String {
    let mut to = vec![0; name.len() * 5 + 1];
    let (length, _) = my_convert(&mut to, my_charset_filename, name, system_charset_info);
    String::from_utf8_lossy(&to[..length]).into_owned()
}

/// `dict_name::build_partition`: what stands behind the name of the table in that of the file, `#p#p0#sp#p0sp0`.
pub(crate) fn partition_suffix((part, sub): (&Partition, Option<&Partition>)) -> String {
    let encoded = |name: &str| {
        let mut name = name.as_bytes().to_vec();
        system_charset_info.casedn(&mut name);
        file_name(&name)
    };
    let mut suffix = format!("#p#{}", encoded(&part.name));
    if let Some(sub) = sub {
        suffix += &format!("#sp#{}", encoded(&sub.name));
    }
    suffix
}

/// A partition as the table that it is for InnoDB.
fn partition_table(t: &DdTable, leaf: (&Partition, Option<&Partition>)) -> DdTable {
    let p = leaf.1.unwrap_or(leaf.0);
    let mut table = DdTable {
        name: t.name.clone() + &space_name(&partition_suffix(leaf)),
        se_private_id: p.se_private_id,
        se_private_data: p.se_private_data.clone(),
        tablespace_id: p.tablespace_id,
        partitions: Vec::new(),
        columns: t.columns.clone(),
        indexes: t.indexes.clone(),
        row_format: t.row_format,
        engine: t.engine.clone(),
        schema_ref: t.schema_ref.clone(),
        options: t.options.clone(),
        ..DdTable::default()
    };
    for index in &p.indexes {
        if let Some(of_table) = table.indexes.get_mut(index.index_opx as usize) {
            of_table.se_private_data = index.se_private_data.clone();
            of_table.tablespace_id = index.tablespace_id;
        }
    }
    table
}

/// What InnoDB has written into `partition_table` goes back to the partition.
fn store_partition(t: &mut DdTable, number: usize, table: &DdTable) {
    for (to, from) in t.columns.iter_mut().zip(&table.columns) {
        if !to.se_private_data.exists("table_id") {
            to.se_private_data = from.se_private_data.clone();
        }
    }
    let p = leaf_partitions_mut(t).swap_remove(number);
    p.se_private_id = table.se_private_id;
    p.se_private_data = table.se_private_data.clone();
    p.tablespace_id = table.tablespace_id;
    let index = |(i, index): (usize, &dd::Index)| PartitionIndex {
        se_private_data: index.se_private_data.clone(),
        index_opx: i as u32,
        tablespace_id: index.tablespace_id,
        ..PartitionIndex::default()
    };
    p.indexes = table.indexes.iter().enumerate().map(index).collect();
}

pub(crate) fn open_leaf(t: &DdTable, leaf: (&Partition, Option<&Partition>)) -> DbResult<Arc<dict_table_t>> {
    let id = leaf.1.unwrap_or(leaf.0).se_private_id;
    match dict_sys().get(id) {
        Some(table) => Ok(table),
        None => {
            let mut table = partition_table(t, leaf);
            // The counter of AUTO_INCREMENT belongs to the whole table, and so does its version.
            if let Some(version) = t.se_private_data.get::<u64>("version") {
                table.se_private_data.set("version", version);
            }
            open_dict_table(&table)
        }
    }
}

/// The table of InnoDB with a number, which is the whole table or a partition of it.
pub(crate) fn open_table_or_partition(t: &DdTable, id: table_id_t) -> DbResult<Arc<dict_table_t>> {
    let mut leaves = leaf_partitions(t).into_iter();
    match leaves.find(|leaf| leaf.1.unwrap_or(leaf.0).se_private_id == id) {
        Some(leaf) => open_leaf(t, leaf),
        None => open_dict_table(t),
    }
}

impl InnobaseHton {
    /// `ha_innopart::create`
    pub(crate) fn create_partitioned(
        thd: &mut Thd,
        name: &str,
        share: &TableShare,
        info: &HaCreateInfo,
        t: &mut DdTable,
    ) -> HaResult<()> {
        if t.columns.iter().any(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut t.se_private_data, info.auto_increment_value);
        }
        let all: Vec<u32> = (0..leaf_partitions(t).len() as u32).collect();
        Self::create_leaves(thd, name, share, info, t, &all)
    }

    fn create_leaves(
        thd: &mut Thd,
        name: &str,
        share: &TableShare,
        info: &HaCreateInfo,
        t: &mut DdTable,
        numbers: &[u32],
    ) -> HaResult<()> {
        // `partition_get_tablespace`: only the name of `innodb_file_per_table` is kept as an option.
        let is_shared = |p: &Partition| {
            let named = p.options.get_bool("explicit_tablespace").unwrap_or(false);
            named.then(|| p.options.get_str("tablespace").is_none())
        };
        let of_table = is_shared_tablespace(info.tablespace.as_deref());
        let of_leaf = |(part, sub): &(&Partition, Option<&Partition>)| {
            let own = sub.and_then(is_shared).or_else(|| is_shared(part));
            own.unwrap_or(of_table)
        };
        if of_table || leaf_partitions(t).iter().any(of_leaf) {
            let text = b"InnoDB : A partitioned table is not allowed in a shared tablespace.".to_vec();
            let _ = thd.my_message(ER_ILLEGAL_HA_CREATE_OPTION, text);
            return Err(HaError::INTERNAL_ERROR);
        }
        crate::dict0dd::get_extra_columns_and_keys(t);
        for &number in numbers {
            let leaf = leaf_partitions(t)[number as usize];
            let path = name.to_owned() + &partition_suffix(leaf);
            let mut table = partition_table(t, leaf);
            Self::create(thd, &path, share, info, &mut table)?;
            t.row_format = table.row_format;
            store_partition(t, number as usize, &table);
        }
        Ok(())
    }

    /// Does the same with the table of each partition, with what stands behind its name.
    pub(crate) fn for_each_partition(t: &DdTable, mut f: impl FnMut(&str, &DdTable) -> HaResult<()>) -> HaResult<()> {
        for leaf in leaf_partitions(t) {
            f(&partition_suffix(leaf), &partition_table(t, leaf))?;
        }
        Ok(())
    }

    /// `truncate_partition_low`, `alter_parts`: see `Handlerton::change_partitions`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn change_leaves(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &TableShare,
        info: &HaCreateInfo,
        old: &DdTable,
        new: &mut DdTable,
        drop: &[u32],
        create: &[u32],
    ) -> HaResult<()> {
        if high_level_read_only() {
            return Err(HaError::TABLE_READONLY);
        }
        // The numbers of AUTO_INCREMENT go on behind the greatest of all partitions.
        let mut autoinc = 0;
        let mut counters = Vec::new();
        for leaf in leaf_partitions(old) {
            let table = open_leaf(old, leaf).map_err(convert_error)?;
            autoinc = autoinc.max(*table.state.autoinc.enter());
            counters.push(table);
        }
        if drop.is_empty() && create.is_empty() {
            autoinc = info.auto_increment_value;
        }
        let stay = counters
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(&(*i as u32)));
        for (_, table) in stay {
            dict_persist_evict(table.id);
            crate::ddl::write_remove_cache_log(thd, table.id);
        }
        std::mem::drop(counters);
        for &number in drop {
            let leaf = leaf_partitions(old)[number as usize];
            let path = name.to_owned() + &partition_suffix(leaf);
            self.delete_table(thd, &path, &partition_table(old, leaf))?;
        }
        let all = drop.len() == leaf_partitions(old).len();
        let mut info = info.clone();
        info.auto_increment_value = if all { 0 } else { autoinc };
        if new.columns.iter().any(|c| c.is_auto_increment) {
            dd_set_autoinc(&mut new.se_private_data, info.auto_increment_value);
        }
        info.autoextend_size = dd::dd_table::get_implicit_tablespace_options(thd, old).map_err(|_| HaError::GENERIC)?;
        // Those that stay have theirs, whatever the default is by now.
        let row_format = if all { new.row_format } else { old.row_format };
        info.row_type = match row_format {
            dd::EnumRowFormat::Redundant => RowType::Redundant,
            dd::EnumRowFormat::Compact => RowType::Compact,
            dd::EnumRowFormat::Compressed => RowType::Compressed,
            _ => RowType::Dynamic,
        };
        Self::create_leaves(thd, name, share, &info, new, create)
    }

    /// `exchange_partition_low`: the files change their names, and the two objects of the dictionary what InnoDB keeps in them.
    pub(crate) fn exchange_leaf(
        &self,
        thd: &mut Thd,
        name: &str,
        swap_name: &str,
        part_id: u32,
        part: &mut DdTable,
        swap: &mut DdTable,
    ) -> HaResult<()> {
        if high_level_read_only() {
            let _ = thd.my_error(ER_READ_ONLY_MODE, &[]);
            return Err(HaError::TABLE_READONLY);
        }
        let leaf = leaf_partitions(part)[part_id as usize];
        let path = name.to_owned() + &partition_suffix(leaf);
        let temporary = format!("{path}#tmp");
        let mut of_part = partition_table(part, leaf);
        self.rename_table(thd, &path, &temporary, &of_part, &mut ())?;
        self.rename_table(thd, swap_name, &path, &*swap, &mut ())?;
        self.rename_table(thd, &temporary, swap_name, &of_part, &mut ())?;
        let mut of_swap = partition_table(part, leaf);
        for (a, b) in of_swap.indexes.iter_mut().zip(&swap.indexes) {
            a.se_private_data = b.se_private_data.clone();
            a.tablespace_id = b.tablespace_id;
        }
        of_swap.se_private_id = swap.se_private_id;
        of_swap.se_private_data = swap.se_private_data.clone();
        store_partition(part, part_id as usize, &of_swap);
        swap.se_private_id = of_part.se_private_id;
        swap.se_private_data = std::mem::take(&mut of_part.se_private_data);
        for (a, b) in swap.indexes.iter_mut().zip(&of_part.indexes) {
            a.se_private_data = b.se_private_data.clone();
            a.tablespace_id = b.tablespace_id;
        }
        for c in &mut swap.columns {
            c.se_private_data.set("table_id", of_part.se_private_id);
        }
        Ok(())
    }
}

/// `Ha_innopart_share`, `Partition_share`: what all openings of the table share.
#[derive(Default)]
struct InnopartShare {
    /// `next_auto_inc_val`, once it is known.
    next_auto_inc_val: Mutex<Option<u64>>,
}

/// `partition_index_scan_type`, and where the scan begins.
#[derive(Clone, Debug, Default)]
enum IndexScan {
    #[default]
    None,
    Read {
        key: Vec<u8>,
        keypart_map: KeyPartMap,
        flag: RkeyFunction,
        last: bool,
    },
    First,
    Last,
}

/// `ha_innopart`
#[derive(Default)]
pub struct HaInnopart {
    /// Answers what does not depend on a table.
    any: HaInnobase,
    parts: Vec<HaInnobase>,
    innopart_share: Arc<InnopartShare>,
    stats: HaStatistics,
    /// `estimate_rows_upper_bound` of the partitions in use
    rows_upper_bound: u64,
    /// `m_last_part`: the partition of the row that was read or written last.
    last_part: u32,
    /// The partitions that the statement has locked.
    locked: Vec<u32>,
    /// What `store_lock` and `set_locked_row_action` were told.
    lock_type: Option<ThrLockType>,
    action: Option<ThrLockedRowAction>,
    /// The partition that a scan of the table is in.
    rnd_part: Option<u32>,
    index: u32,
    ordered: bool,
    ordered_scan_ongoing: bool,
    reverse_order: bool,
    scan: IndexScan,
    /// `m_part_spec`: the partitions that the scan still goes through.
    part_spec: Range<u32>,
    /// `m_ordered_rec_buffer`: the next row of each partition.
    rows: Vec<Option<Record>>,
    queue: PriorityQueue<u32>,
    /// `key_and_rowid_cmp`: of a table without a primary key, the rows of an equal key are wanted in the order of their row ids.
    by_rowid: bool,
    /// `m_key_not_found_partitions`: these had no row with the key, but have others.
    key_not_found: Vec<u32>,
    /// What is behind the numbers that the statement has reserved.
    reserved: Option<u64>,
    /// `next_insert_id`: the next of these that the statement would use.
    next_insert_id: u64,
}

/// The same call for the handler of one partition.
fn inner<'b>(cx: &'b mut HaContext<'_>) -> HaContext<'b> {
    HaContext {
        thd: &mut *cx.thd,
        share: cx.share,
        read_set: cx.read_set,
        write_set: cx.write_set,
        key_read: cx.key_read,
        state: &mut *cx.state,
        next_number_field: None,
        autoinc_is_explicit: cx.autoinc_is_explicit,
        index_cond: None,
        part_info: None,
    }
}

fn partitions<'c>(cx: &'c mut HaContext<'_>) -> (&'c mut TablePartitions, &'c mut Thd, &'c Arc<TableShare>) {
    let part_info = cx.part_info.as_deref_mut().expect("the table has partitions");
    (part_info, &mut *cx.thd, cx.share)
}

fn used(cx: &HaContext) -> Vec<u32> {
    let part_info = cx.part_info.as_deref();
    part_info.map_or_else(Vec::new, |p| p.read_partitions.iter().collect())
}

impl HaInnopart {
    /// Which of two partitions has its row first: `Key_rec_less`, the other way round.
    fn compare(&self, cx: &HaContext, a: u32, b: u32) -> Ordering {
        let share = cx.share;
        let mut keys = vec![&share.keys[self.index as usize]];
        if share.primary_key < MAX_KEY && share.primary_key != self.index {
            keys.push(&share.keys[share.primary_key as usize]);
        }
        let row = |part: u32| self.rows[part as usize].as_ref().expect("it is in the queue");
        let all = Bitmap::full(share.fields.len() as u32);
        let order = key_rec_cmp(cx.thd.variables.sql_mode, &share.fields, &all, &keys, row(a), row(b));
        let row_id = |part: u32| &self.parts[part as usize].row_id;
        match self.by_rowid {
            true => order.then_with(|| row_id(a).cmp(row_id(b))),
            false => order,
        }
    }

    fn with_queue(&mut self, cx: &HaContext, f: impl FnOnce(&mut PriorityQueue<u32>, &dyn Fn(&u32, &u32) -> bool)) {
        let mut queue = std::mem::take(&mut self.queue);
        let reverse = self.reverse_order;
        f(&mut queue, &|&a, &b| {
            let order = self.compare(cx, a, b);
            if reverse { order.is_lt() } else { order.is_gt() }
        });
        self.queue = queue;
    }

    /// One read in a partition, with the condition that was pushed down.
    fn in_part(
        &mut self,
        cx: &mut HaContext,
        part: u32,
        cond: &mut Option<&mut IndexCondition<'_>>,
        buf: &mut Record,
        read: impl FnOnce(&mut HaInnobase, &mut HaContext, &mut Record) -> HaResult<()>,
    ) -> HaResult<()> {
        let mut again;
        let mut in_part = inner(cx);
        if let Some(cond) = cond.as_deref_mut() {
            again = move |thd: &mut Thd, row: &Record| cond(thd, row);
            in_part.index_cond = Some(&mut again);
        }
        read(&mut self.parts[part as usize], &mut in_part, buf)?;
        if self.is_behind_range(cx, buf) {
            self.parts[part as usize].unlock_row();
            return Err(HaError::END_OF_FILE);
        }
        Ok(())
    }

    /// The first row of the scan in a partition.
    fn first_in_part(
        &mut self,
        cx: &mut HaContext,
        part: u32,
        cond: &mut Option<&mut IndexCondition<'_>>,
        buf: &mut Record,
    ) -> HaResult<()> {
        let (index, sorted) = (self.index, self.ordered);
        let scan = std::mem::take(&mut self.scan);
        let read = self.in_part(cx, part, cond, buf, |h, cx, buf| {
            h.index_init(cx, index, sorted)?;
            match &scan {
                IndexScan::Read {
                    key,
                    keypart_map,
                    flag,
                    last,
                } => {
                    let key = KeyRange {
                        key,
                        keypart_map: *keypart_map,
                        flag: *flag,
                    };
                    if *last {
                        h.index_read_last(cx, buf, key)
                    } else {
                        h.index_read(cx, buf, key)
                    }
                }
                IndexScan::First => h.index_first(cx, buf),
                IndexScan::Last => h.index_last(cx, buf),
                IndexScan::None => Err(HaError::END_OF_FILE),
            }
        });
        self.scan = scan;
        read
    }

    /// `common_index_read`, `common_first_last`
    fn begin_scan(&mut self, cx: &mut HaContext, buf: &mut Record, scan: IndexScan) -> HaResult<()> {
        let index = self.index;
        let (part_info, thd, share) = partitions(cx);
        self.part_spec = match &scan {
            IndexScan::Read {
                key, keypart_map, flag, ..
            } => {
                let key = KeyRange {
                    key,
                    keypart_map: *keypart_map,
                    flag: *flag,
                };
                part_info.get_partition_set(thd, share, index, Some(&key))
            }
            _ => part_info.get_partition_set(thd, share, index, None),
        };
        if self.part_spec.is_empty() {
            self.ordered_scan_ongoing = false;
            return Err(HaError::END_OF_FILE);
        }
        let backwards = match &scan {
            IndexScan::Read { flag, last, .. } => {
                *last
                    || matches!(
                        flag,
                        RkeyFunction::ReadKeyOrPrev
                            | RkeyFunction::ReadPrefixLast
                            | RkeyFunction::ReadPrefixLastOrPrev
                            | RkeyFunction::ReadBeforeKey
                    )
            }
            IndexScan::Last => true,
            _ => false,
        };
        self.reverse_order = backwards;
        self.ordered_scan_ongoing = backwards || self.ordered && self.part_spec.len() > 1;
        self.scan = scan;
        if self.ordered_scan_ongoing {
            self.ordered_index_scan(cx, buf)
        } else {
            self.unordered_scan_next_partition(cx, buf)
        }
    }

    /// Whether a row of a partition stands behind the end of the range, as `read_range_first_in_part` and `read_range_next_in_part` ask; a
    /// scan that goes down is none of a range for them.
    fn is_behind_range(&self, cx: &HaContext, row: &Record) -> bool {
        let range = cx.state.end_range.as_ref();
        let range = range.filter(|range| !range.descending && !cx.state.in_range_check_pushed_down);
        let index = &cx.share.keys[self.index as usize];
        range.is_some_and(|range| range.compare(cx.thd.variables.sql_mode, row, cx.share, index).is_gt())
    }

    /// `handle_unordered_scan_next_partition`
    fn unordered_scan_next_partition(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        let mut cond = cx.index_cond.take();
        let mut saved = HaError::END_OF_FILE;
        for part in self.in_spec(cx) {
            self.part_spec.start = part;
            match self.first_in_part(cx, part, &mut cond, buf) {
                Ok(()) => {
                    self.last_part = part;
                    return Ok(());
                }
                Err(HaError::KEY_NOT_FOUND) => saved = HaError::KEY_NOT_FOUND,
                Err(HaError::END_OF_FILE) => {}
                Err(e) => return Err(e),
            }
        }
        if saved == HaError::END_OF_FILE {
            self.part_spec = 0..0;
        }
        Err(saved)
    }

    /// Those of `part_spec` that are read.
    fn in_spec(&self, cx: &HaContext) -> Vec<u32> {
        let parts = used(cx).into_iter();
        parts.filter(|p| self.part_spec.contains(p)).collect()
    }

    /// `handle_unordered_next`
    fn unordered_next(&mut self, cx: &mut HaContext, buf: &mut Record, same: Option<&[u8]>) -> HaResult<()> {
        if self.part_spec.is_empty() {
            return Err(HaError::END_OF_FILE);
        }
        let part = self.part_spec.start;
        let mut cond = cx.index_cond.take();
        let read = self.in_part(cx, part, &mut cond, buf, |h, cx, buf| match same {
            Some(key) => h.index_next_same(cx, buf, key),
            None => h.index_next(cx, buf),
        });
        if read != Err(HaError::END_OF_FILE) {
            self.last_part = part;
            return read;
        }
        self.part_spec.start += 1;
        let mut again;
        let mut cx = HaContext {
            thd: &mut *cx.thd,
            share: cx.share,
            read_set: cx.read_set,
            write_set: cx.write_set,
            key_read: cx.key_read,
            state: &mut *cx.state,
            next_number_field: None,
            autoinc_is_explicit: false,
            index_cond: None,
            part_info: cx.part_info.as_deref_mut(),
        };
        if let Some(cond) = cond {
            again = move |thd: &mut Thd, row: &Record| cond(thd, row);
            cx.index_cond = Some(&mut again);
        }
        self.unordered_scan_next_partition(&mut cx, buf)
    }

    /// The row that comes next of all: `return_top_record`
    fn return_top_record(&mut self, buf: &mut Record) {
        self.last_part = self.queue.top();
        let row = self.rows[self.last_part as usize].as_ref();
        buf.copy_from(row.expect("it is in the queue"));
    }

    fn take_row(&mut self, cx: &HaContext, part: u32) -> Record {
        self.rows.resize_with(self.parts.len(), || None);
        let row = self.rows[part as usize].take();
        row.unwrap_or_else(|| cx.share.new_record())
    }

    /// `handle_ordered_index_scan`: the first row of each partition, of which the least is given.
    fn ordered_index_scan(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        self.key_not_found.clear();
        self.queue = PriorityQueue::with_capacity(self.part_spec.len());
        let mut cond = cx.index_cond.take();
        for part in self.in_spec(cx) {
            let mut row = self.take_row(cx, part);
            let read = self.first_in_part(cx, part, &mut cond, &mut row);
            self.rows[part as usize] = Some(row);
            match read {
                Ok(()) => self.with_queue(cx, |queue, less| queue.push(part, less)),
                Err(HaError::KEY_NOT_FOUND) => self.key_not_found.push(part),
                Err(HaError::END_OF_FILE) => {}
                Err(e) => return Err(e),
            }
        }
        if self.queue.is_empty() {
            return Err(match self.key_not_found.is_empty() {
                true => HaError::END_OF_FILE,
                false => HaError::KEY_NOT_FOUND,
            });
        }
        self.return_top_record(buf);
        Ok(())
    }

    /// `handle_ordered_next`, `handle_ordered_prev`
    fn ordered_next(&mut self, cx: &mut HaContext, buf: &mut Record, same: Option<&[u8]>, prev: bool) -> HaResult<()> {
        if self.reverse_order != prev {
            return Err(HaError::WRONG_COMMAND);
        }
        let mut cond = cx.index_cond.take();
        let top = (!self.queue.is_empty()).then(|| self.queue.top());
        let waiting = std::mem::take(&mut self.key_not_found);
        if same.is_none() && !waiting.is_empty() {
            // `handle_ordered_index_scan_key_not_found`: now they give the row behind the place of the key.
            let before = self.queue.len();
            for part in waiting {
                let mut row = self.take_row(cx, part);
                let read = self.in_part(cx, part, &mut cond, &mut row, |h, cx, row| match prev {
                    true => h.index_prev(cx, row),
                    false => h.index_next(cx, row),
                });
                self.rows[part as usize] = Some(row);
                match read {
                    Ok(()) => self.with_queue(cx, |queue, less| queue.push(part, less)),
                    Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => {}
                    Err(e) => return Err(e),
                }
            }
            if self.queue.len() > before && top != Some(self.queue.top()) {
                self.return_top_record(buf);
                return Ok(());
            }
        }
        let Some(part) = top else {
            return Err(HaError::END_OF_FILE);
        };
        let mut row = self.take_row(cx, part);
        let read = self.in_part(cx, part, &mut cond, &mut row, |h, cx, row| match same {
            Some(key) => h.index_next_same(cx, row, key),
            None if prev => h.index_prev(cx, row),
            None => h.index_next(cx, row),
        });
        self.rows[part as usize] = Some(row);
        match read {
            Ok(()) => self.with_queue(cx, |queue, less| queue.update_top(less)),
            Err(HaError::END_OF_FILE) => {
                self.with_queue(cx, |queue, less| queue.pop(less));
                if self.queue.is_empty() {
                    return Err(HaError::END_OF_FILE);
                }
            }
            Err(e) => return Err(e),
        }
        self.return_top_record(buf);
        Ok(())
    }

    fn part_of(&self, cx: &mut HaContext, row: &Record) -> HaResult<u32> {
        let (part_info, thd, share) = partitions(cx);
        part_info.get_partition_id(thd, share, row)
    }

    /// The partition of a new row, which has to be one that the statement has locked.
    fn locked_part_of(&self, cx: &mut HaContext, row: &Record) -> HaResult<u32> {
        let part = self.part_of(cx, row)?;
        let is_locked = partitions(cx).0.lock_partitions.is_set(part);
        if is_locked {
            Ok(part)
        } else {
            Err(HaError::NOT_IN_LOCK_PARTITIONS)
        }
    }

    /// `initialize_auto_increment`
    fn next_auto_inc_val(&self) -> u64 {
        let of_parts = self.parts.iter().filter_map(HaInnobase::autoinc);
        of_parts.max().unwrap_or(0).max(1)
    }

    /// `set_auto_increment_if_higher`
    fn set_auto_increment_if_higher(&mut self, cx: &mut HaContext, row: &Record, part: u32) -> HaResult<()> {
        let Some(number) = cx.share.found_next_number_field else {
            return Ok(());
        };
        let field = &cx.share.fields[number as usize];
        let value = field.val_int(cx.thd, row).unwrap_or(0);
        if !field.is_unsigned() && value <= 0 {
            return Ok(());
        }
        let value = value as u64;
        let mut next = self.innopart_share.next_auto_inc_val.lock();
        let known = next.unwrap_or_else(|| self.next_auto_inc_val());
        *next = Some(if value >= known { value.saturating_add(1) } else { known });
        drop(next);
        let max = autoinc_max(field);
        if value > max {
            return Ok(());
        }
        self.parts[part as usize].set_max_autoinc(cx.thd, value, max)
    }

    fn each(&mut self, parts: &[u32], mut f: impl FnMut(&mut HaInnobase) -> HaResult<()>) -> HaResult<()> {
        let mut result = Ok(());
        for &part in parts {
            result = result.and(f(&mut self.parts[part as usize]));
        }
        result
    }
}

impl Handler for HaInnopart {
    fn table_type(&self) -> &'static str {
        self.any.table_type()
    }
    fn table_flags(&self, thd: &Thd) -> TableFlags {
        // `HA_INNOPART_DISABLED_TABLE_FLAGS`
        HA_CAN_REPAIR
            | self.any.table_flags(thd)
                & !(HA_CAN_FULLTEXT
                    | HA_CAN_FULLTEXT_EXT
                    | HA_CAN_GEOMETRY
                    | HA_DUPLICATE_POS
                    | HA_READ_BEFORE_WRITE_REMOVAL
                    | HA_CAN_FULLTEXT_HINTS)
    }
    fn index_flags(&self, share: &TableShare, idx: u32, part: u32, all_parts: bool) -> IndexFlags {
        self.any.index_flags(share, idx, part, all_parts)
    }
    fn max_supported_keys(&self) -> u32 {
        self.any.max_supported_keys()
    }
    fn max_supported_key_length(&self) -> u32 {
        self.any.max_supported_key_length()
    }
    fn max_supported_key_part_length(&self, info: &HaCreateInfo) -> u32 {
        self.any.max_supported_key_part_length(info)
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        self.any.get_default_index_algorithm()
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        self.any.is_index_algorithm_supported(algorithm)
    }
    fn get_real_row_type(&self, info: &HaCreateInfo) -> RowType {
        self.any.get_real_row_type(info)
    }
    fn primary_key_is_clustered(&self) -> bool {
        true
    }
    fn ref_length(&self) -> u32 {
        self.parts.first().unwrap_or(&self.any).ref_length() + PARTITION_BYTES_IN_POS as u32
    }

    fn open(&mut self, cx: &mut HaContext, _: &str, _: u32) -> HaResult<()> {
        let dd = cx.share.dd_table.as_ref().and_then(|d| d.downcast_ref::<DdTable>());
        let dd = dd.ok_or(HaError::NO_SUCH_TABLE)?;
        let mut parts = Vec::new();
        for leaf in leaf_partitions(dd) {
            let table = open_leaf(dd, leaf).map_err(convert_error)?;
            dict_set_compression(&table, dd);
            let mut part = HaInnobase::default();
            part.open_dict(&mut inner(cx), table)?;
            parts.push(part);
        }
        self.parts = parts;
        let shared = cx.share.ha_share.get_or_init(|| Arc::<InnopartShare>::default());
        if let Ok(shared) = shared.clone().downcast::<InnopartShare>() {
            self.innopart_share = shared;
        }
        self.info(cx, HA_STATUS_VARIABLE | HA_STATUS_CONST | HA_STATUS_NO_LOCK)
    }

    fn close(&mut self) -> HaResult<()> {
        *self = Self::default();
        Ok(())
    }

    fn external_lock(&mut self, cx: &mut HaContext, lock: ExternalLock) -> HaResult<()> {
        if lock == ExternalLock::Unlock {
            let locked = std::mem::take(&mut self.locked);
            let mut cx = inner(cx);
            return self.each(&locked, |h| h.external_lock(&mut cx, lock));
        }
        refuse_in_read_only_mode(cx.thd, lock)?;
        let wanted: Vec<u32> = partitions(cx).0.lock_partitions.iter().collect();
        let mut cx = inner(cx);
        for part in wanted {
            let h = &mut self.parts[part as usize];
            if let Some(action) = self.action {
                h.set_locked_row_action(action);
            }
            if let Some(lock_type) = self.lock_type {
                h.store_lock(cx.thd, lock_type);
            }
            h.external_lock(&mut cx, lock)?;
            self.locked.push(part);
        }
        Ok(())
    }

    fn start_stmt(&mut self, cx: &mut HaContext, lock: ThrLockType) -> HaResult<()> {
        let locked = self.locked.clone();
        let mut cx = inner(cx);
        self.each(&locked, |h| h.start_stmt(&mut cx, lock))
    }

    fn store_lock(&mut self, thd: &mut Thd, lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        if lock_type != ThrLockType::Ignore {
            self.lock_type = Some(lock_type);
            let writes = (ThrLockType::WriteConcurrentInsert..=ThrLockType::Write).contains(&lock_type);
            if changes_in_read_only_mode(thd, writes) {
                warn_read_only_mode(thd);
                return None;
            }
            for &part in &self.locked {
                self.parts[part as usize].store_lock(thd, lock_type);
            }
        }
        None
    }

    fn select_lock(&self) -> u32 {
        let locked = self.locked.first().and_then(|&part| self.parts.get(part as usize));
        locked.map_or(0, HaInnobase::select_lock)
    }
    fn set_select_lock(&mut self, lock: u32) {
        self.parts.iter_mut().for_each(|h| h.set_select_lock(lock));
    }
    fn has_ds_mrr(&self) -> bool {
        true
    }

    fn init_table_handle_for_handler(&mut self, cx: &mut HaContext) {
        let mut cx = inner(cx);
        self.parts
            .iter_mut()
            .for_each(|h| h.init_table_handle_for_handler(&mut cx));
    }

    fn set_locked_row_action(&mut self, action: ThrLockedRowAction) {
        self.action = Some(action);
    }

    fn reset(&mut self) -> HaResult<()> {
        self.rnd_part = None;
        self.scan = IndexScan::None;
        self.part_spec = 0..0;
        self.rows.clear();
        self.queue = PriorityQueue::default();
        self.key_not_found.clear();
        self.parts.iter_mut().try_for_each(HaInnobase::reset)
    }

    fn rnd_init(&mut self, cx: &mut HaContext, scan: bool) -> HaResult<()> {
        let parts = used(cx);
        self.rnd_part = None;
        if !scan {
            let mut cx = inner(cx);
            return self.each(&parts, |h| h.rnd_init(&mut cx, false));
        }
        let Some(&first) = parts.first() else { return Ok(()) };
        self.rnd_part = Some(first);
        self.parts[first as usize].rnd_init(&mut inner(cx), true)
    }

    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        while let Some(part) = self.rnd_part {
            let read = self.parts[part as usize].rnd_next_in_part(&mut inner(cx), buf);
            if read != Err(HaError::END_OF_FILE) {
                self.last_part = part;
                return read;
            }
            self.rnd_part = used(cx).into_iter().find(|&p| p > part);
            if let Some(next) = self.rnd_part {
                self.parts[next as usize].rnd_init(&mut inner(cx), true)?;
            }
        }
        Err(HaError::END_OF_FILE)
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        let part = u16::from_le_bytes([pos[0], pos[1]]).into();
        self.last_part = part;
        self.parts[part as usize].rnd_pos(&mut inner(cx), buf, &pos[PARTITION_BYTES_IN_POS..])
    }

    fn position(&mut self, share: &TableShare, record: &Record, pos: &mut Vec<u8>) {
        self.parts[self.last_part as usize].position(share, record, pos);
        pos.splice(0..0, (self.last_part as u16).to_le_bytes());
    }

    fn cmp_ref(&self, a: &[u8], b: &[u8]) -> Ordering {
        let n = PARTITION_BYTES_IN_POS;
        let part = |pos: &[u8]| u16::from_le_bytes([pos[0], pos[1]]);
        let order = self.parts[0].cmp_ref(&a[n..], &b[n..]);
        order.then(part(a).cmp(&part(b)))
    }

    fn ref_order(&self) -> RefOrder {
        let of_part = self.parts[0].ref_order();
        Box::new(move |a, b| {
            let n = PARTITION_BYTES_IN_POS;
            let part = |pos: &[u8]| u16::from_le_bytes([pos[0], pos[1]]);
            of_part(&a[n..], &b[n..]).then(part(a).cmp(&part(b)))
        })
    }

    fn index_init(&mut self, _: &mut HaContext, idx: u32, sorted: bool) -> HaResult<()> {
        self.index = idx;
        self.ordered = sorted;
        self.by_rowid = false;
        self.ordered_scan_ongoing = false;
        self.part_spec = 0..0;
        Ok(())
    }

    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        let scan = IndexScan::Read {
            key: key.key.to_vec(),
            keypart_map: key.keypart_map,
            flag: key.flag,
            last: false,
        };
        self.begin_scan(cx, buf, scan)
    }

    fn index_read_last(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        let scan = IndexScan::Read {
            key: key.key.to_vec(),
            keypart_map: key.keypart_map,
            flag: RkeyFunction::ReadPrefixLast,
            last: true,
        };
        self.begin_scan(cx, buf, scan)
    }

    fn index_read_idx(&mut self, cx: &mut HaContext, buf: &mut Record, idx: u32, key: KeyRange) -> HaResult<()> {
        let (part_info, thd, share) = partitions(cx);
        let spec = part_info.get_partition_set(thd, share, idx, Some(&key));
        let mut saved = Err(HaError::KEY_NOT_FOUND);
        for part in used(cx).into_iter().filter(|p| spec.contains(p)) {
            let key = again(&key);
            saved = self.parts[part as usize].index_read_idx(&mut inner(cx), buf, idx, key);
            if !matches!(saved, Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE)) {
                self.last_part = part;
                break;
            }
        }
        saved
    }

    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        if self.ordered_scan_ongoing {
            return self.ordered_next(cx, buf, None, false);
        }
        self.unordered_next(cx, buf, None)
    }

    fn index_next_same(&mut self, cx: &mut HaContext, buf: &mut Record, key: &[u8]) -> HaResult<()> {
        if self.ordered_scan_ongoing {
            return self.ordered_next(cx, buf, Some(key), false);
        }
        self.unordered_next(cx, buf, Some(key))
    }

    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        self.ordered_next(cx, buf, None, true)
    }

    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        self.begin_scan(cx, buf, IndexScan::First)
    }

    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        self.begin_scan(cx, buf, IndexScan::Last)
    }

    fn idx_cond_push(&mut self, idx: u32) -> bool {
        self.parts.first_mut().is_some_and(|h| h.idx_cond_push(idx))
    }

    fn records_in_range(&mut self, cx: &mut HaContext, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        let parts = used(cx);
        let mut rows = 0;
        for &part in &parts {
            let h = &self.parts[part as usize];
            let Some(n) = h.estimate_n_rows(idx, min.as_ref().map(again), max.as_ref().map(again)) else {
                return HA_POS_ERROR;
            };
            rows += n;
        }
        if parts.is_empty() { 0 } else { rows.max(1) }
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        let numbered = cx.next_number_field.is_some();
        if numbered {
            cx.update_auto_increment(self, row)?;
            self.next_insert_id = cx.state.next_insert_id;
        }
        let part = self.locked_part_of(cx, row)?;
        self.last_part = part;
        let written = self.parts[part as usize].write_row(&mut inner(cx), row);
        if numbered && written.is_ok() {
            self.set_auto_increment_if_higher(cx, row, part)?;
        }
        written
    }

    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        let old_part = self.part_of(cx, old)?;
        let new_part = self.locked_part_of(cx, new)?;
        if old_part != self.last_part {
            return Err(HaError::ROW_IN_WRONG_PARTITION);
        }
        self.last_part = new_part;
        if old_part == new_part {
            self.parts[new_part as usize].update_row(&mut inner(cx), old, new)?;
        } else {
            self.parts[new_part as usize].write_row(&mut inner(cx), new)?;
            self.parts[old_part as usize].delete_row(&mut inner(cx), old)?;
        }
        let number = cx.share.found_next_number_field;
        if number.is_some_and(|f| cx.write_set.is_set(f.into())) {
            self.set_auto_increment_if_higher(cx, new, new_part)?;
        }
        Ok(())
    }

    fn delete_row(&mut self, cx: &mut HaContext, row: &Record) -> HaResult<()> {
        let part = self.locked_part_of(cx, row)?;
        if part != self.last_part {
            return Err(HaError::ROW_IN_WRONG_PARTITION);
        }
        self.parts[part as usize].delete_row(&mut inner(cx), row)
    }

    /// `get_auto_increment_first_field`
    fn get_auto_increment(
        &mut self,
        _: &mut HaContext,
        _: &Record,
        _: u64,
        increment: u64,
        nb_desired: u64,
    ) -> (u64, u64) {
        let nb = nb_desired.max(1);
        let mut next = self.innopart_share.next_auto_inc_val.lock();
        let first = next.unwrap_or_else(|| self.next_auto_inc_val());
        let behind = first.saturating_add(nb.saturating_mul(increment));
        *next = Some(behind);
        self.reserved = Some(behind);
        (first, nb)
    }

    fn unlock_row(&mut self) {
        self.parts[self.last_part as usize].unlock_row();
    }

    fn was_semi_consistent_read(&self) -> bool {
        self.parts[self.last_part as usize].was_semi_consistent_read()
    }

    fn try_semi_consistent_read(&mut self, yes: bool) {
        self.parts.iter_mut().for_each(|h| h.try_semi_consistent_read(yes));
    }

    fn column_bitmaps_signal(&mut self) {
        self.parts.iter_mut().for_each(HaInnobase::column_bitmaps_signal);
    }

    /// `info_low`: the sums of the partitions in use; how often a value comes is asked of the one with the most rows.
    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()> {
        let parts = match &cx.part_info {
            Some(_) => used(cx),
            None => (0..self.parts.len() as u32).collect(),
        };
        let all: Vec<u32> = (0..self.parts.len() as u32).collect();
        if flag & (HA_STATUS_VARIABLE | HA_STATUS_CONST) != 0 {
            // With the time the engine tells of an empty table that it is empty.
            let mut cx = inner(cx);
            self.each(&all, |h| h.info(&mut cx, flag | HA_STATUS_TIME))?;
        }
        if flag & HA_STATUS_VARIABLE != 0 {
            let of_parts = || parts.iter().map(|&p| self.parts[p as usize].stats());
            // The system tablespace counts once.
            let in_system = |p: u32| self.parts[p as usize].table().is_ok_and(|t| t.space == TRX_SYS_SPACE);
            let first_in_system = parts.iter().copied().find(|&p| in_system(p));
            let counts = |p: &&u32| !in_system(**p) || Some(**p) == first_in_system;
            let free = parts
                .iter()
                .filter(counts)
                .map(|&p| self.parts[p as usize].stats().delete_length);
            let st = HaStatistics {
                records: of_parts().map(|s| s.records).sum(),
                data_file_length: of_parts().map(|s| s.data_file_length).sum(),
                index_file_length: of_parts().map(|s| s.index_file_length).sum(),
                delete_length: if flag & HA_STATUS_NO_LOCK == 0 { free.sum() } else { 0 },
                update_time: of_parts().filter_map(|s| s.update_time).max(),
                block_size: innodb::univ::srv_page_size() as u32,
                rec_per_key: std::mem::take(&mut self.stats.rec_per_key),
                auto_increment_value: self.stats.auto_increment_value,
                ..HaStatistics::default()
            };
            self.stats = st;
            if self.stats.records == 0 && flag & HA_STATUS_TIME == 0 {
                self.stats.records = 1;
            }
            let most = |&p: &u32| self.parts[p as usize].estimate_rows_upper_bound();
            self.rows_upper_bound = parts.iter().map(most).sum();
            let length = self.stats.data_file_length.checked_div(self.stats.records);
            self.stats.mean_rec_length = length.unwrap_or(0) as u32;
        }
        if flag & HA_STATUS_CONST != 0 {
            let rows = |p: &&u32| (self.parts[**p as usize].stats().records, std::cmp::Reverse(**p));
            if let Some(&biggest) = all.iter().max_by_key(rows) {
                let of_biggest = self.parts[biggest as usize].stats().rec_per_key.clone();
                self.stats.rec_per_key = of_biggest;
            }
        }
        if flag & HA_STATUS_AUTO != 0 && cx.share.found_next_number_field.is_some() {
            let mut next = self.innopart_share.next_auto_inc_val.lock();
            self.stats.auto_increment_value = *next.get_or_insert_with(|| self.next_auto_inc_val());
        }
        Ok(())
    }

    fn analyze(&mut self, cx: &mut HaContext, flags: u32) -> HaAdmin {
        for part in used(cx) {
            let result = self.parts[part as usize].analyze(&mut inner(cx), flags);
            if result != HaAdmin::Ok {
                return result;
            }
        }
        HaAdmin::Ok
    }

    fn optimize(&mut self, _: &mut HaContext, _: u32) -> HaAdmin {
        HaAdmin::TryAlter
    }

    /// `check_misplaced_rows` with the repair: rows go where the partitioning wants them.
    fn repair(&mut self, cx: &mut HaContext, _: u32) -> HaAdmin {
        let all = Bitmap::full(cx.share.fields.len() as u32);
        for part in used(cx) {
            let mut cx = HaContext {
                read_set: &all,
                part_info: cx.part_info.as_deref_mut(),
                ..inner_parts(cx.thd, cx.share, &all, cx.state)
            };
            self.parts.iter_mut().for_each(HaInnobase::column_bitmaps_signal);
            let mut row = cx.share.new_record();
            let mut moved = 0u64;
            let mut read = self.parts[part as usize].rnd_init(&mut inner(&mut cx), true);
            while read.is_ok() {
                read = self.parts[part as usize].rnd_next(&mut inner(&mut cx), &mut row);
                if read.is_err() {
                    break;
                }
                let correct = self.part_of(&mut cx, &row);
                read = correct.and_then(|correct| {
                    if correct == part {
                        return Ok(());
                    }
                    moved += 1;
                    self.parts[correct as usize].write_row(&mut inner(&mut cx), &mut row)?;
                    self.parts[part as usize].delete_row(&mut inner(&mut cx), &row)
                });
            }
            if read != Err(HaError::END_OF_FILE) {
                let text = format!("Failed to move/insert a row from part {part}");
                cx.state.admin_messages.push(("error", text));
                return HaAdmin::Corrupt;
            }
            if moved > 0 {
                let text = format!("Moved {moved} misplaced rows");
                cx.state.admin_messages.push(("warning", text));
            }
        }
        HaAdmin::Ok
    }

    fn check(&mut self, cx: &mut HaContext, flags: u32) -> HaAdmin {
        for part in used(cx) {
            let mut result = self.parts[part as usize].check(&mut inner(cx), flags);
            if result == HaAdmin::Ok && flags & (T_MEDIUM | T_EXTEND) != 0 {
                result = self.check_misplaced_rows(cx, part);
            }
            if result != HaAdmin::Ok {
                let info = &partitions(cx).0.info;
                let kind = if info.is_sub_partitioned() {
                    "Subpartition"
                } else {
                    "Partition"
                };
                let name = info
                    .leaves()
                    .nth(part as usize)
                    .map(|(p, sub)| &sub.unwrap_or(p).partition_name);
                let text = format!("{kind} {} returned error", name.map_or("", |n| n));
                cx.state.admin_messages.push(("error", text));
                return result;
            }
        }
        HaAdmin::Ok
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }

    fn errkey(&self) -> Option<u32> {
        self.parts.get(self.last_part as usize)?.errkey()
    }

    fn extra(&mut self, operation: HaExtra) -> HaResult<()> {
        if operation == HaExtra::SecondarySortRowid {
            self.by_rowid = self.parts[0].clust_index_was_generated;
            return Ok(());
        }
        self.parts.iter_mut().try_for_each(|h| h.extra(operation))
    }

    fn scan_time(&self) -> f64 {
        // `srv_page_size` bytes are a page.
        (self.stats.data_file_length / innodb::univ::srv_page_size() as u64).max(1) as f64
    }

    fn read_time(&self, idx: u32, ranges: u32, rows: u64) -> f64 {
        match self.parts.first() {
            Some(h) => h.read_time_of(idx, ranges, rows, self.scan_time(), self.rows_upper_bound),
            None => (u64::from(ranges) + rows) as f64,
        }
    }

    fn get_memory_buffer_size(&self) -> Option<u64> {
        self.any.get_memory_buffer_size()
    }

    fn release_auto_increment(&mut self) {
        // `release_auto_inc_if_possible`: nobody has taken any behind them.
        let mut next = self.innopart_share.next_auto_inc_val.lock();
        if let (Some(reserved), Some(known)) = (self.reserved.take(), *next)
            && reserved >= known
            && self.next_insert_id != 0
            && self.next_insert_id < known
        {
            *next = Some(self.next_insert_id);
        }
        self.next_insert_id = 0;
    }
}

impl HaInnopart {
    /// `check_misplaced_rows`, without the repair
    fn check_misplaced_rows(&mut self, cx: &mut HaContext, part: u32) -> HaAdmin {
        let all = Bitmap::full(cx.share.fields.len() as u32);
        let mut row = cx.share.new_record();
        let mut cx = HaContext {
            read_set: &all,
            part_info: cx.part_info.as_deref_mut(),
            ..inner_parts(cx.thd, cx.share, cx.write_set, cx.state)
        };
        self.parts[part as usize].column_bitmaps_signal();
        let mut found = 0u64;
        let begun = self.parts[part as usize].rnd_init(&mut inner(&mut cx), true);
        if begun.is_err() {
            return HaAdmin::Corrupt;
        }
        loop {
            match self.parts[part as usize].rnd_next(&mut inner(&mut cx), &mut row) {
                Ok(()) => {}
                Err(HaError::END_OF_FILE) => break,
                Err(_) => return HaAdmin::Corrupt,
            }
            let correct = self.part_of(&mut cx, &row);
            if correct == Ok(part) {
                continue;
            }
            found += 1;
            let should = correct.unwrap_or(NOT_A_PARTITION_ID);
            let mut text = format!("Found a misplaced row in part {part} should be in part {should}:\n");
            let fields = partitions(&mut cx).0.info.full_part_field_set.clone();
            for field in fields.iter().map(|f| &cx.share.fields[f as usize]) {
                let mut value = strings::SqlString::default();
                let value = match field.is_null(&row) {
                    true => "NULL".into(),
                    false => match field.val_str(cx.thd, &row, &mut value) {
                        Ok(text) => String::from_utf8_lossy(text).into_owned(),
                        Err(_) => String::new(),
                    },
                };
                text += &format!(" {}:{value}", field.field_name);
            }
            cx.state.admin_messages.push(("error", text));
            break;
        }
        if found == 0 { HaAdmin::Ok } else { HaAdmin::NeedsUpgrade }
    }
}

fn again<'k>(key: &KeyRange<'k>) -> KeyRange<'k> {
    KeyRange { ..*key }
}

fn inner_parts<'b>(
    thd: &'b mut Thd,
    share: &'b Arc<TableShare>,
    write_set: &'b Bitmap,
    state: &'b mut HandlerState,
) -> HaContext<'b> {
    HaContext {
        thd,
        share,
        read_set: write_set,
        write_set,
        key_read: false,
        state,
        next_number_field: None,
        autoinc_is_explicit: false,
        index_cond: None,
        part_info: None,
    }
}

/// The dictionary's tables that two calls of the engine get
pub(crate) fn two_tables<'a>(a: &'a mut dyn Any, b: &'a mut dyn Any) -> HaResult<(&'a mut DdTable, &'a mut DdTable)> {
    match (a.downcast_mut(), b.downcast_mut()) {
        (Some(a), Some(b)) => Ok((a, b)),
        _ => Err(HaError::INTERNAL_ERROR),
    }
}

#[cfg(test)]
mod tests {
    use super::space_name;

    #[test]
    fn names_of_tablespaces_are_not_encoded() {
        for (file, name) in [
            ("./z/a@0020b.ibd", "z/a b"),
            ("./z/part#p#@0p.ibd", "z/part#p#é"),
            ("./a@002db/t#p#p0#sp#p@0020s.ibd", "a-b/t#p#p0#sp#p s"),
            ("./z/a@0023p.ibd", "z/a#p"),
            ("./z/#sql-ib5-7.ibd", "z/#sql-ib5-7"),
            ("./z/part#p#@0p#tmp.ibd", "z/part#p#é#tmp"),
        ] {
            assert_eq!(space_name(file), name);
        }
    }
}
