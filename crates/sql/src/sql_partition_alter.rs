// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_partition.cc (prep_alter_part_table), sql/sql_partition_admin.cc.

//! What ALTER TABLE does with partitions: the new partitioning of the table, TRUNCATE PARTITION and EXCHANGE PARTITION.

use crate::handler::{open_as, table_storage_engine};
use crate::lock::lock_table_names;
use crate::partition_info::*;
use crate::sql_partition::check_constants;
use crate::sql_table::build_table_filename;
use crate::table::{TableName, same_ident};
use crate::table_generators::{has_enforced_checks, open_generators, set_base_columns};
use dd::{AbstractTable, DictionaryClient, Table as DdTable};
use errors::*;
use handler::*;
use parser::{PtAlterTableStandaloneAction as Action, PtPartition};
use session::{Reported, Thd};
use std::sync::Arc;

/// `Alter_info::ALTER_…_PARTITION` and what goes with each.
#[derive(Clone, Debug)]
pub enum PartitionChange {
    By(Box<PartitionInfo>),
    Remove,
    Add(Box<PartitionInfo>),
    Drop(Vec<String>),
    Coalesce(u32),
    Reorganize(Vec<String>, Box<PartitionInfo>),
    /// `ALTER_TABLE_REORG`: as many as the engine would take by itself.
    ReorganizeAll,
    /// `None`: all of them.
    Rebuild(Option<Vec<String>>),
}

fn names(list: Vec<parser::LexString>) -> Vec<String> {
    list.iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// `PARTITION BY ...` behind the other changes
pub fn partition_by(thd: &mut Thd, text: &[u8], tree: PtPartition) -> Result<PartitionChange, Reported> {
    let (mut info, _) = partition_info_of(thd, text, tree)?;
    fix_parser_data(thd, &mut info)?;
    Ok(PartitionChange::By(Box::new(info)))
}

/// The change of a statement that has no other; `Err` gives back one that is none of the partitioning.
pub fn change_of(thd: &mut Thd, text: &[u8], action: Action) -> Result<Result<PartitionChange, Box<Action>>, Reported> {
    let of_definitions = |thd: &mut Thd, list| {
        let mut info = PartitionInfo::new();
        add_definitions(thd, text, &mut info, list)?;
        Ok(Box::new(info))
    };
    Ok(Ok(match action {
        Action::AddPartition { .. } => PartitionChange::Add(Box::new(PartitionInfo::new())),
        Action::AddPartitionDefList { def_list, .. } => PartitionChange::Add(of_definitions(thd, def_list)?),
        Action::AddPartitionNum { num_parts, .. } => PartitionChange::Add(Box::new(PartitionInfo {
            num_parts: num_parts as u32,
            ..PartitionInfo::new()
        })),
        Action::DropPartition { partitions } => PartitionChange::Drop(names(partitions)),
        Action::CoalescePartition { num_parts, .. } => PartitionChange::Coalesce(num_parts as u32),
        Action::ReorganizePartition { .. } => PartitionChange::ReorganizeAll,
        Action::ReorganizePartitionInto {
            partition_names, into, ..
        } => PartitionChange::Reorganize(names(partition_names), of_definitions(thd, into)?),
        Action::RebuildPartition { names: list, .. } => PartitionChange::Rebuild(list.map(names)),
        other => return Ok(Err(Box::new(other))),
    }))
}

/// What becomes of the table's partitioning, and whether its rows have to find their partitions again.
pub struct NewPartitioning {
    pub info: Option<Box<PartitionInfo>>,
    pub moves_rows: bool,
}

fn is_in(list: &[String], name: &str) -> bool {
    list.iter().any(|other| same_ident(other, name))
}

/// `prep_alter_part_table`
pub fn prep_alter_part_table(
    thd: &mut Thd,
    share: &TableShare,
    hton: &Arc<dyn Handlerton>,
    engine_is_set: bool,
    change: Option<PartitionChange>,
) -> Result<NewPartitioning, Reported> {
    let engine = hton.name();
    let old = share.part_info.as_deref();
    let (mut info, moves_rows) = match (change, old) {
        (None, None) => {
            return Ok(NewPartitioning {
                info: None,
                moves_rows: false,
            });
        }
        (None, Some(old)) => (old.clone(), false),
        (Some(PartitionChange::By(info)), _) => (*info, true),
        (Some(PartitionChange::Remove), Some(_)) => {
            return Ok(NewPartitioning {
                info: None,
                moves_rows: true,
            });
        }
        (Some(_), None) => return Err(thd.my_error(ER_PARTITION_MGMT_ON_NONPARTITIONED, &[])),
        (Some(change), Some(old)) => changed(thd, share, old, change)?,
    };
    if engine_is_set {
        let all = info.partitions.iter_mut();
        for part in
            all.flat_map(|p| std::iter::once(&mut p.engine).chain(p.subpartitions.iter_mut().map(|s| &mut s.engine)))
        {
            *part = Some(engine.into());
        }
    }
    check_partition_info(thd, &mut info, engine, true)?;
    if !hton.can_partition() {
        return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["native partitioning".into()]));
    }
    Ok(NewPartitioning {
        info: Some(Box::new(info)),
        moves_rows,
    })
}

fn changed(
    thd: &mut Thd,
    share: &TableShare,
    old: &PartitionInfo,
    change: PartitionChange,
) -> Result<(PartitionInfo, bool), Reported> {
    let mut info = old.clone();
    // These leave the other partitions of RANGE and LIST as they are.
    let only_some = matches!(change, PartitionChange::Add(_) | PartitionChange::Drop(_));
    let by_value = matches!(old.part_type, PartitionType::Range | PartitionType::List);
    let n = old.num_parts as usize;
    match change {
        PartitionChange::By(_) | PartitionChange::Remove => unreachable!("the caller looked"),
        PartitionChange::ReorganizeAll => {
            if old.part_type != PartitionType::Hash || old.use_default_num_partitions {
                return Err(thd.my_error(ER_REORG_NO_PARAM_ERROR, &[]));
            }
            // InnoDB's number is 1.
            return if n == 1 {
                Ok((info, false))
            } else {
                changed(thd, share, old, PartitionChange::Coalesce(n as u32 - 1))
            };
        }
        PartitionChange::Rebuild(list) => {
            if let Some(list) = list
                && old
                    .partitions
                    .iter()
                    .filter(|p| is_in(&list, &p.partition_name))
                    .count()
                    != list.len()
            {
                return Err(thd.my_error(ER_DROP_PARTITION_NON_EXISTENT, &["REBUILD".into()]));
            }
            return Ok((info, true));
        }
        PartitionChange::Add(mut alt) => {
            fit_definitions(thd, old, &mut alt)?;
            if old.defined_max_value {
                return Err(thd.my_error(ER_PARTITION_MAXVALUE_ERROR, &[]));
            }
            if alt.num_parts == 0 {
                return Err(thd.my_error(ER_ADD_PARTITION_NO_NEW_PARTITION, &[]));
            }
            if old.is_sub_partitioned() {
                if alt.num_subparts == 0 {
                    alt.num_subparts = old.num_subparts;
                } else if alt.num_subparts != old.num_subparts {
                    return Err(thd.my_error(ER_ADD_PARTITION_SUBPART_ERROR, &[]));
                }
            }
            if u64::from(old.num_parts + alt.num_parts) * u64::from(alt.num_subparts.max(1)) > MAX_PARTITIONS.into() {
                return Err(thd.my_error(ER_TOO_MANY_PARTITIONS_ERROR, &[]));
            }
            (alt.part_type, alt.subpart_type) = (old.part_type, old.subpart_type);
            set_up_defaults_for_partitioning(thd, &mut alt, old.num_parts)?;
            if !alt.use_default_partitions {
                info.use_default_partitions = false;
            }
            info.use_default_num_partitions = false;
            info.defined_max_value |= alt.defined_max_value;
            info.partitions.append(&mut alt.partitions);
            take_over_subpartitions(&mut info, &alt);
        }
        PartitionChange::Drop(list) => {
            if !by_value {
                return Err(thd.my_error(ER_ONLY_ON_RANGE_LIST_PARTITION, &["DROP".into()]));
            }
            if list.len() >= n {
                return Err(thd.my_error(ER_DROP_LAST_PARTITION, &[]));
            }
            info.partitions.retain(|p| !is_in(&list, &p.partition_name));
            if info.partitions.len() + list.len() != n {
                return Err(thd.my_error(ER_DROP_PARTITION_NON_EXISTENT, &["DROP".into()]));
            }
            info.defined_max_value = info.partitions.iter().any(|p| p.max_value);
        }
        PartitionChange::Coalesce(count) => {
            if by_value {
                return Err(thd.my_error(ER_COALESCE_ONLY_ON_HASH_PARTITION, &[]));
            }
            if count == 0 {
                return Err(thd.my_error(ER_COALESCE_PARTITION_NO_PARTITION, &[]));
            }
            if count as usize >= n {
                return Err(thd.my_error(ER_DROP_LAST_PARTITION, &[]));
            }
            info.partitions.truncate(n - count as usize);
            info.use_default_num_partitions = false;
        }
        PartitionChange::Reorganize(list, mut alt) => {
            fit_definitions(thd, old, &mut alt)?;
            if list.len() > n {
                return Err(thd.my_error(ER_REORG_PARTITION_NOT_EXIST, &[]));
            }
            if !by_value && alt.partitions.len() != list.len() {
                return Err(thd.my_error(ER_REORG_HASH_ONLY_ON_SAME_NO, &[]));
            }
            if old.is_sub_partitioned() && alt.num_subparts != 0 && alt.num_subparts != old.num_subparts {
                return Err(thd.my_error(ER_PARTITION_WRONG_NO_SUBPART_ERROR, &[]));
            }
            (alt.part_type, alt.subpart_type) = (old.part_type, old.subpart_type);
            alt.num_subparts = old.num_subparts;
            info.use_default_partitions = false;
            set_up_defaults_for_partitioning(thd, &mut alt, 0)?;
            let places: Vec<usize> = (0..n)
                .filter(|&i| is_in(&list, &old.partitions[i].partition_name))
                .collect();
            if places.windows(2).any(|pair| pair[0] + 1 != pair[1]) {
                return Err(thd.my_error(ER_CONSECUTIVE_REORG_PARTITIONS, &[]));
            }
            if places.len() != list.len() || places.is_empty() {
                return Err(thd.my_error(ER_DROP_PARTITION_NON_EXISTENT, &["REORGANIZE".into()]));
            }
            let (first, last) = (places[0], places[places.len() - 1]);
            let count = alt.partitions.len();
            info.partitions
                .splice(first..=last, std::mem::take(&mut alt.partitions));
            info.defined_max_value = info.partitions.iter().any(|p| p.max_value);
            take_over_subpartitions(&mut info, &alt);
            info.num_parts = info.partitions.len() as u32;
            if old.part_type == PartitionType::Range {
                check_range_kept(thd, share, old, &mut info, last, first + count - 1)?;
            }
        }
    }
    info.num_parts = info.partitions.len() as u32;
    Ok((info, !(by_value && only_some)))
}

fn take_over_subpartitions(info: &mut PartitionInfo, alt: &PartitionInfo) {
    if info.use_default_subpartitions && !alt.use_default_subpartitions {
        (info.use_default_subpartitions, info.use_default_num_subpartitions) = (false, false);
    }
}

/// Whether the new definitions are of the kind that the table has.
fn fit_definitions(thd: &mut Thd, old: &PartitionInfo, alt: &mut PartitionInfo) -> Result<(), Reported> {
    let (range, list) = (["RANGE".into(), "LESS THAN".into()], ["LIST".into(), "IN".into()]);
    if alt.part_type != old.part_type {
        let (code, args) = match (alt.part_type, old.part_type) {
            (PartitionType::None, PartitionType::Range) if alt.partitions.is_empty() => {
                return Err(thd.my_error(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, &["RANGE".into()]));
            }
            (PartitionType::None, PartitionType::List) if alt.partitions.is_empty() => {
                return Err(thd.my_error(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, &["LIST".into()]));
            }
            (PartitionType::None, PartitionType::Range) => (ER_PARTITION_REQUIRES_VALUES_ERROR, range),
            (PartitionType::None, PartitionType::List) => (ER_PARTITION_REQUIRES_VALUES_ERROR, list),
            (PartitionType::None, _) => {
                alt.part_type = old.part_type;
                return Ok(());
            }
            (PartitionType::Range, _) => (ER_PARTITION_WRONG_VALUES_ERROR, range),
            _ => (ER_PARTITION_WRONG_VALUES_ERROR, list),
        };
        return Err(thd.my_error(code, &args));
    }
    let wanted = if old.column_list { old.num_columns } else { 1 };
    if alt.num_columns != wanted {
        return Err(thd.my_error(ER_PARTITION_COLUMN_LIST_ERROR, &[]));
    }
    alt.column_list = old.column_list;
    fix_parser_data(thd, alt)
}

/// `ER_REORG_OUTSIDE_RANGE`: the new partitions end where the old ones did, or later if they were the last.
fn check_range_kept(
    thd: &mut Thd,
    share: &TableShare,
    old: &PartitionInfo,
    info: &mut PartitionInfo,
    old_last: usize,
    new_last: usize,
) -> Result<(), Reported> {
    check_constants(thd, share, info)?;
    let order = match old.column_list {
        true => {
            let mode = thd.variables.sql_mode;
            info.compare_column_values(share, mode, &info.col_array[new_last], &old.col_array[old_last])
        }
        false => info.range_int_array[new_last].cmp(&old.range_int_array[old_last]),
    };
    let is_last = old_last + 1 == old.partitions.len();
    if order.is_lt() || !is_last && order.is_ne() {
        return Err(thd.my_error(ER_REORG_OUTSIDE_RANGE, &[]));
    }
    Ok(())
}

/// The partitions that stay keep what the engine knows of them. Gives the numbers of those that are gone and of those that are new.
pub fn keep_partitions(old: &DdTable, new: &mut DdTable) -> (Vec<u32>, Vec<u32>) {
    fn leaves(t: &DdTable) -> Vec<&dd::Partition> {
        let all = t.partitions.iter();
        all.flat_map(|p| {
            if p.subpartitions.is_empty() {
                vec![p]
            } else {
                p.subpartitions.iter().collect()
            }
        })
        .collect()
    }
    let of_old = leaves(old);
    let mut stays = vec![false; of_old.len()];
    let (mut create, mut number) = (Vec::new(), 0);
    for part in &mut new.partitions {
        let all = match part.subpartitions.is_empty() {
            true => vec![part],
            false => part.subpartitions.iter_mut().collect(),
        };
        for leaf in all {
            match of_old.iter().position(|p| same_ident(&p.name, &leaf.name)) {
                Some(i) => {
                    stays[i] = true;
                    leaf.se_private_id = of_old[i].se_private_id;
                    leaf.se_private_data = of_old[i].se_private_data.clone();
                    leaf.indexes = of_old[i].indexes.clone();
                    leaf.tablespace_id = of_old[i].tablespace_id;
                }
                None => create.push(number),
            }
            number += 1;
        }
    }
    let drop = (0..).zip(stays).filter(|s| !s.1).map(|s| s.0).collect();
    (drop, create)
}

fn partitioned_table(thd: &mut Thd, name: &TableName) -> Result<Arc<DdTable>, Reported> {
    match DictionaryClient::acquire_abstract_table(thd, &name.db, &name.table_name)? {
        Some(AbstractTable::Table(def)) => Ok(def),
        Some(AbstractTable::View(_)) => {
            let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
            Err(thd.my_error(ER_WRONG_OBJECT, &args))
        }
        None => Err(thd.my_error(ER_NO_SUCH_TABLE, &[(&name.db).into(), (&name.table_name).into()])),
    }
}

fn share_of(thd: &mut Thd, name: &TableName, def: &Arc<DdTable>) -> Result<(Arc<TableShare>, String), Reported> {
    let hton = table_storage_engine(thd, def)?;
    let path = build_table_filename(&name.db, &name.table_name, "", 0);
    let how = open_as(&name.db, &def.name, &path);
    let share = dd::dd_table_share::open_table_def(thd, def, &how, hton)?;
    Ok((Arc::new(set_base_columns(thd, share)?), path))
}

/// `Sql_cmd_alter_table_truncate_partition::execute`; the caller commits.
pub fn truncate_partition(
    thd: &mut Thd,
    name: &TableName,
    list: Option<Vec<parser::LexString>>,
) -> Result<(), Reported> {
    lock_table_names(thd, std::slice::from_ref(name), true, false)?;
    let def = partitioned_table(thd, name)?;
    let (share, path) = share_of(thd, name, &def)?;
    let Some(info) = &share.part_info else {
        return Err(thd.my_error(ER_PARTITION_MGMT_ON_NONPARTITIONED, &[]));
    };
    let mut numbers = Vec::new();
    match list.map(names) {
        None => numbers.extend(0..info.get_tot_partitions()),
        Some(list) => {
            for part in &list {
                let Some(found) = info.find_name(part) else {
                    return Err(thd.my_error(ER_UNKNOWN_PARTITION, &[part.into(), (&name.table_name).into()]));
                };
                numbers.extend(found);
            }
        }
    }
    numbers.sort_unstable();
    numbers.dedup();
    let mut new = DdTable::clone(&def);
    let hton = share.db_type.clone();
    // A partition with a file of its own gets one again.
    let info = HaCreateInfo {
        tablespace: Some("innodb_file_per_table".into()),
        ..HaCreateInfo::default()
    };
    let changed = hton.change_partitions(thd, &path, &share, &info, &*def, &mut new, &numbers, &numbers);
    if let Err(e) = changed {
        return Err(Table::new(share).print_error(thd, e));
    }
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// `check_exchange_partition`, `compare_table_with_partition`
fn check_exchange(
    thd: &mut Thd,
    (part, part_share): (&DdTable, &TableShare),
    (swap, swap_share): (&DdTable, &TableShare),
) -> Result<(), Reported> {
    if part_share.part_info.is_none() {
        return Err(thd.my_error(ER_PARTITION_MGMT_ON_NONPARTITIONED, &[]));
    }
    if swap_share.part_info.is_some() {
        return Err(thd.my_error(ER_PARTITION_EXCHANGE_PART_TABLE, &[(&swap.name).into()]));
    }
    if part_share.db_type.name() != swap_share.db_type.name() {
        return Err(thd.my_error(ER_MIX_HANDLER_ERROR, &[]));
    }
    if !swap.foreign_keys.is_empty() {
        return Err(thd.my_error(ER_PARTITION_EXCHANGE_FOREIGN_KEY, &[(&swap.name).into()]));
    }
    let same_field = |(a, b): (&Field, &Field)| {
        a.field_name == b.field_name
            && a.real_type() == b.real_type()
            && a.pack_length() == b.pack_length()
            && a.is_nullable() == b.is_nullable()
            && a.is_unsigned() == b.is_unsigned()
            && a.charset == b.charset
            && a.is_virtual_gcol() == b.is_virtual_gcol()
    };
    let same_key = |(a, b): (&Key, &Key)| {
        let parts = |k: &Key| {
            k.user_parts()
                .iter()
                .map(|p| (p.field_index, p.length))
                .collect::<Vec<_>>()
        };
        a.flags == b.flags && a.algorithm == b.algorithm && parts(a) == parts(b) && a.name == b.name
    };
    let same = part_share.fields.len() == swap_share.fields.len()
        && part_share.keys.len() == swap_share.keys.len()
        && part_share.fields.iter().zip(&swap_share.fields).all(same_field)
        && part_share.keys.iter().zip(&swap_share.keys).all(same_key);
    if !same {
        return Err(thd.my_error(ER_TABLES_DIFFERENT_METADATA, &[]));
    }
    if part.row_format != swap.row_format {
        return Err(thd.my_error(ER_PARTITION_EXCHANGE_DIFFERENT_OPTION, &["ROW_FORMAT".into()]));
    }
    Ok(())
}

/// `Sql_cmd_alter_table_exchange_partition::exchange_partition`; the caller commits.
pub fn exchange_partition(
    thd: &mut Thd,
    name: &TableName,
    swap_name: &TableName,
    partition: &str,
    validates: bool,
) -> Result<(), Reported> {
    lock_table_names(thd, &[name.clone(), swap_name.clone()], true, false)?;
    let (part, swap) = (partitioned_table(thd, name)?, partitioned_table(thd, swap_name)?);
    let (part_share, path) = share_of(thd, name, &part)?;
    let (swap_share, swap_path) = share_of(thd, swap_name, &swap)?;
    check_exchange(thd, (&part, &part_share), (&swap, &swap_share))?;
    let info = part_share.part_info.clone().expect("checked above");
    let Some(found) = info.find_name(partition) else {
        return Err(thd.my_error(ER_UNKNOWN_PARTITION, &[partition.into(), (&name.table_name).into()]));
    };
    if found.len() != 1 {
        return Err(thd.my_error(ER_PARTITION_INSTEAD_OF_SUBPARTITION, &[]));
    }
    let part_id = found.start;
    let options = info
        .leaves()
        .nth(part_id as usize)
        .map(|(p, sub)| sub.unwrap_or(p).clone());
    if let Some(options) = options {
        let mut differs = false;
        for (is_other, option) in [
            (options.part_max_rows != swap_share.max_rows, "MAX_ROWS"),
            (options.part_min_rows != swap_share.min_rows, "MIN_ROWS"),
        ] {
            if is_other {
                differs = true;
                let _ = thd.my_error(ER_PARTITION_EXCHANGE_DIFFERENT_OPTION, &[option.into()]);
            }
        }
        if differs {
            return Err(thd.check_error().expect_err("it was just reported"));
        }
    }
    // Each table keeps its constraints, WITHOUT VALIDATION or not.
    verify_data_with_check_constraints(thd, (&swap_share, None), &part_share)?;
    verify_data_with_check_constraints(thd, (&part_share, Some(partition)), &swap_share)?;
    if validates {
        verify_data_with_partition(thd, &part_share, &swap_share, part_id)?;
    }
    let (mut new_part, mut new_swap) = (DdTable::clone(&part), DdTable::clone(&swap));
    let hton = part_share.db_type.clone();
    let done = hton.exchange_partition(thd, &path, &swap_path, part_id, &mut new_part, &mut new_swap);
    if let Err(e) = done {
        return Err(Table::new(part_share).print_error(thd, e));
    }
    DictionaryClient::update(thd, Arc::new(new_part));
    DictionaryClient::update(thd, Arc::new(new_swap));
    Ok(())
}

/// `verify_data_with_partition`: every row of the table belongs to the partition.
fn verify_data_with_partition(
    thd: &mut Thd,
    part_share: &Arc<TableShare>,
    swap_share: &Arc<TableShare>,
    part_id: u32,
) -> Result<(), Reported> {
    let mut part = Table::open(thd, part_share.clone(), 0)?;
    open_generators(thd, &mut part)?;
    let mut part_info = part.part_info.take().expect("it has partitions");
    let result = for_each_row(thd, (swap_share, None), |thd, row| {
        match part_info.get_partition_id(thd, part_share, row) {
            Ok(found) if found == part_id => Ok(()),
            Ok(_) => Err(thd.my_error(ER_ROW_DOES_NOT_MATCH_PARTITION, &[])),
            Err(_) => Err(part_info.print_no_partition_found(thd)),
        }
    });
    let _ = part.close();
    result
}

/// Every row of the one table, or of its partition, keeps the constraints of the other.
fn verify_data_with_check_constraints(
    thd: &mut Thd,
    from: (&Arc<TableShare>, Option<&str>),
    to: &Arc<TableShare>,
) -> Result<(), Reported> {
    if !has_enforced_checks(to) {
        return Ok(());
    }
    let mut to = Table::open(thd, to.clone(), 0)?;
    open_generators(thd, &mut to)?;
    let mut checks = to.generators.take().expect("it has constraints");
    let result = for_each_row(thd, from, |thd, row| checks.check_constraints(thd, row, None));
    let _ = to.close();
    result
}

/// Reads a table, or one partition of it, until a row is refused.
fn for_each_row(
    thd: &mut Thd,
    (share, partition): (&Arc<TableShare>, Option<&str>),
    mut check: impl FnMut(&mut Thd, &mut Record) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let mut table = Table::open(thd, share.clone(), 0)?;
    open_generators(thd, &mut table)?;
    if let (Some(name), Some(part_info)) = (partition, &mut table.part_info) {
        let _ = part_info.set_read_partitions(&[name.to_owned()]);
    }
    table.use_all_columns();
    table.file.store_lock(thd, ThrLockType::Read);
    let locked = table.ha_external_lock(thd, ExternalLock::Read);
    let mut result = locked.map_err(|e| table.print_lock_error(thd, e)).and_then(|()| {
        let begun = table.ha_rnd_init(thd, true);
        begun.map_err(|e| table.print_error(thd, e))
    });
    while result.is_ok() {
        match table.ha_rnd_next(thd) {
            Ok(()) => result = check(thd, &mut table.record[0]),
            Err(HaError::RECORD_DELETED) => {}
            Err(HaError::END_OF_FILE) => break,
            Err(e) => result = Err(table.print_error(thd, e)),
        }
    }
    let _ = table.ha_rnd_end();
    let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
    let _ = table.close();
    result
}
