// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (is_inplace_alter_impossible, fill_alter_inplace_info, has_index_def_changed,
// mysql_inplace_alter_table, and how mysql_alter_table chooses the algorithm).

//! ALTER TABLE without a copy, if the engine can: what has changed, and what the engine says to that.

use super::build_table_filename;
use crate::handler::open_as;
use crate::sql_alter::*;
use crate::table::same_ident;
use crate::table_generators::set_base_columns;
use dd::dd_table_share::open_table_def;
use dd::{EnumIndexType, Index, Table};
use errors::*;
use handler::alter_flags::*;
use handler::*;
use parser::{AlterFlags, AlterTableAlgorithm, AlterTableLock, WithValidation};
use session::{Reported, Thd};
use std::sync::Arc;

/// What is to be done for the change
pub enum Algorithm {
    Copy,
    /// A copy, which the engine would have made by itself: nobody is told of the rows.
    Rebuild,
    /// The engine has done it.
    Inplace,
}

/// `has_index_def_changed`; the columns of `new` are numbers in `create_list`.
fn has_index_def_changed(
    flags: &mut u64,
    alter_info: &AlterInfo,
    share: &TableShare,
    (old, old_index): (&Table, &Index),
    (new, new_index): (&Table, &Index),
) -> bool {
    let parts = |i: &Index| i.elements.iter().filter(|e| !e.hidden).cloned().collect::<Vec<_>>();
    let (a, b) = (parts(old_index), parts(new_index));
    if (old_index.type_, old_index.algorithm) != (new_index.type_, new_index.algorithm) || a.len() != b.len() {
        return true;
    }
    a.iter().zip(&b).any(|(a, b)| {
        let field = &alter_info.create_list[b.column_opx as usize];
        if field.field.map(u32::from) != Some(a.column_opx) || a.order != b.order {
            return true;
        }
        let old_field = &share.fields[a.column_opx as usize];
        if a.length != b.length {
            if alter_info.flags != ALTER_CHANGE_COLUMN || old_field.is_equal(field) != IsEqual::PackLength {
                return true;
            }
            *flags |= ALTER_COLUMN_INDEX_LENGTH;
        }
        // A prefix is another thing than a whole column.
        let is_prefix =
            |t: &Table, e: &dd::IndexElement| (e.length as u64) < t.columns[e.column_opx as usize].char_length;
        !old_field.field_type().is_blob() && is_prefix(old, a) != is_prefix(new, b)
    })
}

/// A new key that the server takes for the primary one if there is no other: unique over whole columns that are never NULL.
fn is_new_candidate(t: &Table, i: &Index) -> bool {
    let suits = |e: &dd::IndexElement| {
        let c = &t.columns[e.column_opx as usize];
        !c.is_nullable && !c.is_prefix(e.length)
    };
    i.type_ == EnumIndexType::Primary
        || i.type_ == EnumIndexType::Unique && i.elements.iter().all(|e| e.hidden || suits(e))
}

/// The flags that say by themselves what changes
fn flags_of_statement(alter_info: &AlterInfo, flags: &AlterFlags) -> u64 {
    let mut out = 0;
    let given = [
        (ALTER_CHANGE_COLUMN | ALTER_CHANGE_COLUMN_DEFAULT, ALTER_COLUMN_DEFAULT),
        (ALTER_OPTIONS, CHANGE_CREATE_OPTION),
        (crate::sql_alter::ALTER_RENAME, handler::alter_flags::ALTER_RENAME),
        (ALTER_RECREATE, RECREATE_TABLE),
        (
            crate::sql_alter::ADD_CHECK_CONSTRAINT,
            handler::alter_flags::ADD_CHECK_CONSTRAINT,
        ),
        (
            crate::sql_alter::DROP_CHECK_CONSTRAINT,
            handler::alter_flags::DROP_CHECK_CONSTRAINT,
        ),
        (
            crate::sql_alter::SUSPEND_CHECK_CONSTRAINT,
            handler::alter_flags::SUSPEND_CHECK_CONSTRAINT,
        ),
        (
            crate::sql_alter::ALTER_COLUMN_VISIBILITY,
            handler::alter_flags::ALTER_COLUMN_VISIBILITY,
        ),
    ];
    for (asked, flag) in given {
        if alter_info.flags & asked != 0 {
            out |= flag;
        }
    }
    if alter_info.key_list.iter().any(|k| k.foreign.is_some()) {
        out |= handler::alter_flags::ADD_FOREIGN_KEY;
    }
    if alter_info
        .drop_list
        .iter()
        .any(|(kind, _)| *kind == DropType::ForeignKey)
    {
        out |= handler::alter_flags::DROP_FOREIGN_KEY;
    }
    if matches!(flags.validation, Some(WithValidation::With)) {
        out |= VALIDATE_VIRTUAL_COLUMN;
    }
    out
}

/// `fill_alter_inplace_info`. `new` is the new description, in which the engine has written nothing yet.
fn fill_alter_inplace_info(info: &mut AlterInplaceInfo, alter_info: &AlterInfo, old: &Table, new: &Table) {
    let share = info.old_share.clone();
    let list = &alter_info.create_list;
    let mut out = info.handler_flags;
    let is_virtual = |f: &CreateField| f.gcol_info.as_ref().is_some_and(|g| !g.stored);
    let mut renamed_or_dropped = Vec::new();
    for field in &share.fields {
        let at = list.iter().position(|f| f.field == Some(field.field_index));
        let Some(at) = at else {
            renamed_or_dropped.push(field.field_index);
            info.dropped_columns.push(field.field_index);
            out |= if field.is_virtual_gcol() {
                DROP_VIRTUAL_COLUMN
            } else {
                DROP_STORED_COLUMN
            };
            continue;
        };
        let new_field = &list[at];
        out |= match field.is_equal(new_field) {
            IsEqual::No if field.is_virtual_gcol() => ALTER_VIRTUAL_COLUMN_TYPE,
            IsEqual::No => ALTER_STORED_COLUMN_TYPE,
            IsEqual::Yes => 0,
            IsEqual::PackLength => {
                let is_in = |i: &Index| i.elements.iter().any(|e| !e.hidden && e.column_opx == at as u32);
                let other_charset = !std::ptr::eq(field.charset, new_field.charset);
                if other_charset && new.indexes.iter().any(is_in) {
                    ALTER_STORED_COLUMN_TYPE
                } else {
                    ALTER_COLUMN_EQUAL_PACK_LENGTH
                }
            }
        };
        if field.is_gcol() != new_field.gcol_info.is_some() {
            out |= ALTER_STORED_COLUMN_TYPE;
        } else if field.is_gcol()
            && old.columns[field.field_index as usize].generation_expression != new.columns[at].generation_expression
        {
            out |= if field.is_virtual_gcol() {
                ALTER_VIRTUAL_GCOL_EXPR
            } else {
                ALTER_STORED_GCOL_EXPR
            };
        }
        if field.field_name != new_field.field_name {
            renamed_or_dropped.push(field.field_index);
            out |= ALTER_COLUMN_NAME;
        }
        let (was, is) = (field.is_nullable(), new.columns[at].is_nullable);
        if was != is {
            out |= if is {
                ALTER_COLUMN_NULLABLE
            } else {
                ALTER_COLUMN_NOT_NULLABLE
            };
        }
        // Its place among the columns of its kind
        let kind = field.stored_in_db();
        let before = share.fields[..field.field_index as usize]
            .iter()
            .filter(|f| f.stored_in_db() == kind);
        let now_before = list[..at].iter().filter(|f| is_virtual(f) != kind);
        if before.count() != now_before.count() {
            out |= if kind {
                ALTER_STORED_COLUMN_ORDER
            } else {
                ALTER_VIRTUAL_COLUMN_ORDER
            };
        }
    }
    for f in list.iter().filter(|f| f.field.is_none()) {
        out |= if is_virtual(f) {
            ADD_VIRTUAL_COLUMN
        } else if f.gcol_info.is_some() || f.default_val_expr.is_some() {
            ADD_STORED_GENERATED_COLUMN
        } else {
            ADD_STORED_BASE_COLUMN
        };
    }
    // The expressions that read a column with another name or none
    for field in share
        .fields
        .iter()
        .filter(|f| f.is_gcol() && !info.dropped_columns.contains(&f.field_index))
    {
        let generator = field.gcol_info.as_ref().expect("a generated column");
        let base = &generator.base_columns;
        // `check_gcol_depend_default_processor`, in the text as it is printed
        let expr = String::from_utf8_lossy(&generator.expr).to_lowercase();
        let reads_default = |name: &String| expr.contains(&format!("default(`{}`)", name.to_lowercase()));
        if renamed_or_dropped.iter().any(|&c| base.is_set(c.into()))
            || alter_info.changed_defaults.iter().any(reads_default)
        {
            out |= if field.is_virtual_gcol() {
                VIRTUAL_GCOL_REEVAL
            } else {
                STORED_GCOL_REEVAL
            };
        }
    }
    info.handler_flags = out;
    fill_indexes(info, alter_info, old, new);
}

fn fill_indexes(info: &mut AlterInplaceInfo, alter_info: &AlterInfo, old: &Table, new: &Table) {
    let share = info.old_share.clone();
    let mut out = info.handler_flags;
    let old_seen: Vec<&Index> = old.indexes.iter().filter(|i| !i.hidden).collect();
    let mut kept = vec![false; old_seen.len()];
    for index in new.indexes.iter().filter(|i| !i.hidden) {
        let renamed = alter_info
            .alter_rename_key_list
            .iter()
            .find(|(_, to)| same_ident(to, &index.name));
        let from = match renamed {
            Some((from, _)) => old_seen.iter().position(|i| same_ident(&i.name, from)),
            None => old_seen.iter().position(|i| {
                let is_renamed = alter_info
                    .alter_rename_key_list
                    .iter()
                    .any(|(from, _)| same_ident(from, &i.name));
                i.name == index.name && !is_renamed
            }),
        };
        let same =
            from.filter(|&i| !has_index_def_changed(&mut out, alter_info, &share, (old, old_seen[i]), (new, index)));
        if let Some(i) = same {
            kept[i] = true;
            if renamed.is_some() || old_seen[i].is_visible != index.is_visible {
                out |= RENAME_INDEX;
            }
            if old_seen[i].is_algorithm_explicit != index.is_algorithm_explicit {
                out |= CHANGE_INDEX_OPTION;
            }
        }
        info.indexes.push(same);
    }
    let mut candidates = old_seen.iter().filter(|i| i.can_be_primary(&old.columns)).count();
    // `primary_key` of the share: without a PRIMARY KEY the first key that could be one is it.
    let primary = old_seen.iter().position(|i| i.can_be_primary(&old.columns));
    for (n, i) in old_seen.iter().enumerate().filter(|(n, _)| !kept[*n]) {
        out |= match i.type_ {
            _ if primary == Some(n) => DROP_PK_INDEX,
            EnumIndexType::Unique => DROP_UNIQUE_INDEX,
            _ => handler::alter_flags::DROP_INDEX,
        };
        candidates -= i.can_be_primary(&old.columns) as usize;
    }
    let all = new.indexes.iter().filter(|i| !i.hidden).zip(&info.indexes);
    for (i, _) in all.filter(|(_, from)| from.is_none()) {
        let is_candidate = is_new_candidate(new, i);
        out |= match i.type_ {
            EnumIndexType::Primary => ADD_PK_INDEX,
            EnumIndexType::Unique if is_candidate && candidates == 0 => ADD_PK_INDEX,
            EnumIndexType::Unique => ADD_UNIQUE_INDEX,
            EnumIndexType::Spatial => ADD_SPATIAL_INDEX,
            _ => handler::alter_flags::ADD_INDEX,
        };
        candidates += is_candidate as usize;
    }
    info.handler_flags = out;
}

/// `Alter_inplace_info::report_unsupported_error`
pub(super) fn report_unsupported_error(
    thd: &mut Thd,
    reason: Option<u32>,
    not_supported: &str,
    try_instead: &str,
) -> Reported {
    let Some(reason) = reason else {
        let args = [not_supported.into(), try_instead.into()];
        return thd.my_error(ER_ALTER_OPERATION_NOT_SUPPORTED, &args);
    };
    let reason = text_in(reason, thd.message_language).to_owned();
    let args = [not_supported.into(), (&reason).into(), try_instead.into()];
    thd.my_error(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON, &args)
}

/// Asks the engine, and lets it do what it can. `impossible`: `is_inplace_alter_impossible`.
#[allow(clippy::too_many_arguments)]
pub fn alter_inplace(
    thd: &mut Thd,
    create_info: &CreateInfo,
    alter_info: &AlterInfo,
    flags: &AlterFlags,
    share: &Arc<TableShare>,
    old: &Arc<Table>,
    new: &mut Table,
    impossible: bool,
) -> Result<Algorithm, Reported> {
    let requested = match flags.algo {
        Some(AlterTableAlgorithm::Instant) => RequestedAlgorithm::Instant,
        Some(AlterTableAlgorithm::Inplace) => RequestedAlgorithm::Inplace,
        Some(AlterTableAlgorithm::Copy) => RequestedAlgorithm::Copy,
        _ => RequestedAlgorithm::Default,
    };
    let old_style = thd.variables.old_alter_table && requested == RequestedAlgorithm::Default;
    if impossible || requested == RequestedAlgorithm::Copy || old_style {
        let named = match requested {
            RequestedAlgorithm::Instant => Some("ALGORITHM=INSTANT"),
            RequestedAlgorithm::Inplace => Some("ALGORITHM=INPLACE"),
            _ => None,
        };
        if let Some(named) = named {
            return Err(report_unsupported_error(thd, None, named, "ALGORITHM=COPY"));
        }
        if flags.lock == Some(AlterTableLock::None) {
            let reason = Some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_COPY);
            return Err(report_unsupported_error(thd, reason, "LOCK=NONE", "LOCK=SHARED"));
        }
        return Ok(Algorithm::Copy);
    }
    let hton = create_info.hton().clone();
    let path = build_table_filename(&new.schema_ref, &new.name, "", 0);
    let new_def = Arc::new(new.clone());
    let new_share = open_table_def(thd, &new_def, &open_as(&new.schema_ref, &new.name, &path), hton.clone())?;
    let new_share = if new_share.vfields > 0 {
        set_base_columns(thd, new_share)?
    } else {
        new_share
    };
    let old_share = if share.vfields > 0 {
        let path = build_table_filename(&old.schema_ref, &old.name, "", 0);
        let again = open_table_def(thd, old, &open_as(&old.schema_ref, &old.name, &path), hton.clone())?;
        Arc::new(set_base_columns(thd, again)?)
    } else {
        share.clone()
    };
    let named = HA_CREATE_USED_ROW_FORMAT | HA_CREATE_USED_KEY_BLOCK_SIZE | HA_CREATE_USED_TABLESPACE;
    let mut info = AlterInplaceInfo {
        handler_flags: flags_of_statement(alter_info, flags),
        create_info: &create_info.info,
        old_share,
        new_share: Arc::new(new_share),
        create_list: &alter_info.create_list,
        dropped_columns: Vec::new(),
        indexes: Vec::new(),
        names_storage: create_info.uses(named),
        auto_increment_value: create_info
            .uses(HA_CREATE_USED_AUTO)
            .then_some(create_info.info.auto_increment_value),
        requested_algorithm: requested,
        unsupported_reason: None,
        rebuilds: false,
    };
    fill_alter_inplace_info(&mut info, alter_info, old, new);
    let supported = hton.check_if_supported_inplace_alter(thd, &mut info, &**old, new);
    if supported == AlterInplaceResult::Error {
        return Err(thd.check_error().expect_err("the engine has told why"));
    }
    let reason = info.unsupported_reason;
    if requested == RequestedAlgorithm::Instant && supported != AlterInplaceResult::Instant {
        let (what, instead) = ("ALGORITHM=INSTANT", "ALGORITHM=COPY/INPLACE");
        return Err(report_unsupported_error(thd, reason, what, instead));
    }
    let wants_no_lock = flags.lock == Some(AlterTableLock::None);
    match supported {
        AlterInplaceResult::SharedLockAfterPrepare if wants_no_lock => {
            return Err(report_unsupported_error(thd, reason, "LOCK=NONE", "LOCK=SHARED"));
        }
        AlterInplaceResult::NotSupported => {
            if requested == RequestedAlgorithm::Inplace {
                return Err(report_unsupported_error(
                    thd,
                    reason,
                    "ALGORITHM=INPLACE",
                    "ALGORITHM=COPY",
                ));
            }
            if wants_no_lock {
                return Err(report_unsupported_error(thd, reason, "LOCK=NONE", "LOCK=SHARED"));
            }
            return Ok(Algorithm::Copy);
        }
        _ => {}
    }
    let prepared = hton.prepare_inplace_alter_table(thd, &info, new);
    if info.rebuilds && prepared.is_ok() {
        return Ok(Algorithm::Rebuild);
    }
    if let Err(error) = prepared.and_then(|()| hton.inplace_alter_table(thd, &info, &**old, new)) {
        thd.check_error()?;
        return Err(handler::Table::new(info.new_share.clone()).print_error(thd, error));
    }
    Ok(Algorithm::Inplace)
}
