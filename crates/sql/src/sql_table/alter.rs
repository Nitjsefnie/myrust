// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_alter_table, mysql_prepare_alter_table, prepare_fields_and_keys,
// copy_data_between_tables), sql/parse_tree_nodes.cc (PT_alter_table_…, PT_create_index_stmt, PT_drop_index_stmt).

//! ALTER TABLE, CREATE INDEX and DROP INDEX: a new table that takes over the rows, or a new description of the same one.

use super::create::{
    check_constraint_names, check_engine, create_temporary_table, end_statement, named_tablespaces,
    prepare_check_constraints, prepare_encryption, promote_first_timestamp_column, table_definition, temporary_path,
    validate_tablespace_name,
};
use super::drop::delete_temporary_table;
use super::foreign_key::{
    AlteredColumns, AlteredTable, adjust_fk_children_after_parent_def_change, adjust_fk_children_after_parent_rename,
    check_fk_children_after_parent_def_change, fk_check_copy_alter_table, rename_parent,
};
use super::inplace::{Algorithm, alter_inplace, report_unsupported_error};
use super::prepare::Prepare;
use super::rename::{mysql_rename_table, rename_in_engine};
use super::{FN_IS_TMP, TMP_FILE_PREFIX, build_table_filename};
use crate::dd_sql_view::{Change, update_referencing_views_metadata};
use crate::handler::*;
use crate::lock::{lock_fk_tables, lock_table_names, lock_tablespaces_of};
use crate::lock_tables::check_is_locked;
use crate::sql_alter::*;
use crate::sql_base::{
    OpenedTable, TemporaryTable, TemporaryTables, close_table, find_temporary_table, log_table, open_table,
};
use crate::sql_data_change::{check_constraints, store_default, update_generated_write_fields};
use crate::sql_foreign_key_constraint::{FkDmlType, check_all_parent_fk_ref, close_fk_tables, fill_foreign_keys};
use crate::sql_partition_alter::*;
use crate::table::{TableName, same_ident, table_name};
use crate::table_generators::{open_generators, print_resolved, set_base_columns};
use crate::value_generator::{DefaultLiteral, Source, StatementItems};
use dd::dd_table::{CheckConstraintSpec as StoredCheck, ForeignKeySpec, get_implicit_tablespace_options};
use dd::dd_table_share::open_table_def;
use dd::{
    AbstractTable, DictionaryClient, EnumColumnTypes, EnumConstraintState, EnumPartitionType, Table, TableHidden,
};
use errors::*;
use handler::*;
use parser::{
    AlterFlags, AlterTableActions, AlterTableAlgorithm, AlterTableLock, KeyType, PtAlterTableStandaloneAction,
    PtAlterTableStmt, PtCreateIndexStmt, PtDdlTableOption, PtDropIndexStmt, PtExprKind,
};
use query::same_table_name;
use session::sql_mode::{MODE_NO_AUTO_VALUE_ON_ZERO, MODE_NO_ENGINE_SUBSTITUTION};
use session::stages::stage_copy_to_tmp_table;
use session::{CheckFields, Reported, Severity, Thd};
use std::sync::Arc;
use strings::CharsetInfo;

/// CREATE INDEX: `Sql_cmd_create_index`
pub fn create_index(thd: &mut Thd, text: &[u8], stmt: PtCreateIndexStmt) -> Result<(), Reported> {
    let name = table_name(thd, &stmt.table_ident)?;
    let (mut items, mut info) = (StatementItems::new(text), AlterInfo::default());
    let key_name = Some(&stmt.name);
    info.setup_index(
        thd,
        &mut items,
        stmt.keytype,
        key_name,
        stmt.type_,
        stmt.columns,
        stmt.options,
    )?;
    let altered = mysql_alter_table(thd, &name, None, CreateInfo::default(), info, items, stmt.flags);
    end_alter(thd, altered)
}

/// DROP INDEX: `Sql_cmd_drop_index`
pub fn drop_index(thd: &mut Thd, text: &[u8], stmt: PtDropIndexStmt) -> Result<(), Reported> {
    let name = table_name(thd, &stmt.table_ident)?;
    let mut info = AlterInfo::default();
    info.drop_list.push((DropType::Key, utf8(&stmt.index_name)));
    info.flags = ALTER_DROP_INDEX;
    let items = StatementItems::new(text);
    let altered = mysql_alter_table(thd, &name, None, CreateInfo::default(), info, items, stmt.flags);
    end_alter(thd, altered)
}

fn utf8(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// What the actions of ALTER TABLE say, each put where it belongs
struct Changes {
    items: StatementItems,
    info: AlterInfo,
    create_info: CreateInfo,
    partition_change: Option<PartitionChange>,
    new_name: Option<TableName>,
}

/// `PT_alter_table_action::contextualize` of each
fn contextualize(
    thd: &mut Thd,
    text: &[u8],
    name: &TableName,
    actions: Vec<PtDdlTableOption>,
) -> Result<Changes, Reported> {
    let not_supported = |thd: &mut Thd, what: &str| Err(thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
    let (mut items, mut info) = (StatementItems::new(text), AlterInfo::default());
    let mut create_info = CreateInfo::default();
    let (mut partition_change, mut new_name) = (None, None);
    for action in actions {
        use PtDdlTableOption as A;
        let mut drop = |kind, name: &[u8], flag| {
            info.drop_list.push((kind, utf8(name)));
            info.flags |= flag;
        };
        match action {
            A::DropColumn(name) => drop(DropType::Column, &name, ALTER_DROP_COLUMN),
            A::DropForeignKey(name) => drop(DropType::ForeignKey, &name, DROP_FOREIGN_KEY),
            A::DropKey(name) => drop(DropType::Key, &name, ALTER_DROP_INDEX),
            A::DropCheckConstraint(name) => drop(DropType::CheckConstraint, &name, DROP_CHECK_CONSTRAINT),
            A::DropConstraint(name) => drop(DropType::AnyConstraint, &name, DROP_ANY_CONSTRAINT),
            A::AddColumn(column) => {
                info.flags |= ALTER_ADD_COLUMN;
                info.add_column(thd, &mut items, name, *column)?;
            }
            A::AddColumns(elements) => {
                info.flags |= ALTER_ADD_COLUMN;
                for element in elements {
                    info.add_element(thd, &mut items, name, element)?;
                }
            }
            A::AddConstraint(constraint) => info.add_constraint(thd, &mut items, name, *constraint)?,
            A::ChangeColumn(change) => {
                info.flags |= ALTER_CHANGE_COLUMN;
                let after = match change.opt_place {
                    parser::OptPlace::None => None,
                    parser::OptPlace::First => Some(String::new()),
                    parser::OptPlace::After(name) => Some(utf8(&name)),
                };
                let (old, new) = (utf8(&change.old_name), utf8(&change.new_name));
                let def = info.read_field_def(thd, &mut items, &new, change.field_def)?;
                info.add_field(thd, &mut items, &new, def, Some(&old), after)?;
            }
            A::EnableKeys(enable) => {
                info.flags |= ALTER_KEYS_ONOFF;
                info.keys_onoff = Some(enable);
            }
            A::SetDefault { name, expr, .. } => {
                let is_temporal = |e: &parser::Expr| matches!(e.kind, parser::PtExprKind::TemporalLiteral { .. });
                if expr.as_ref().is_some_and(is_temporal) {
                    return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&utf8(&name)).into()]));
                }
                let change = expr.map_or(AlterColumn::DropDefault, AlterColumn::SetDefault);
                info.alter_list.push((utf8(&name), change));
                info.flags |= ALTER_CHANGE_COLUMN_DEFAULT;
            }
            A::SetMaskingPolicyName { name, policy_name } => {
                let policy = policy_name.map(|p| utf8(&p));
                info.alter_list.push((utf8(&name), AlterColumn::MaskingPolicy(policy)));
            }
            A::ColumnVisibility { name, is_visible } => {
                info.alter_list.push((utf8(&name), AlterColumn::Visible(is_visible)));
                info.flags |= ALTER_COLUMN_VISIBILITY;
            }
            A::IndexVisible { name, is_visible } => {
                info.alter_index_visibility_list.push((utf8(&name), is_visible));
                info.flags |= ALTER_INDEX_VISIBILITY;
            }
            A::EnforceCheckConstraint { name, is_enforced } => {
                let change = (DropType::CheckConstraint, utf8(&name), is_enforced);
                info.alter_constraint_enforcement_list.push(change);
                info.flags |= enforcement_flag(is_enforced);
            }
            A::EnforceConstraint { name, is_enforced } => {
                let change = (DropType::AnyConstraint, utf8(&name), is_enforced);
                info.alter_constraint_enforcement_list.push(change);
                info.flags |= match is_enforced {
                    true => ENFORCE_ANY_CONSTRAINT,
                    false => SUSPEND_ANY_CONSTRAINT,
                };
            }
            A::Rename(ident) => {
                new_name = Some(table_name(thd, &ident)?);
                info.flags |= ALTER_RENAME;
            }
            A::RenameKey { from, to } => {
                info.alter_rename_key_list.push((utf8(&from), utf8(&to)));
                info.flags |= ALTER_RENAME_INDEX;
            }
            A::RenameColumn { from, to } => {
                info.alter_rename_column_list.push((utf8(&from), utf8(&to)));
                info.flags |= ALTER_CHANGE_COLUMN;
            }
            A::ConvertToCharset { charset, collation } => {
                let default = || thd.variables.collation_database.get();
                let Some(cs) = collation.or(charset).or_else(default) else {
                    return not_supported(thd, "this character set");
                };
                (create_info.info.table_charset, create_info.info.default_table_charset) = (Some(cs), Some(cs));
                create_info.info.used_fields |= HA_CREATE_USED_CHARSET | HA_CREATE_USED_DEFAULT_CHARSET;
                if collation.is_some() {
                    create_info.info.used_fields |= HA_CREATE_USED_DEFAULT_COLLATE;
                }
                info.flags |= ALTER_OPTIONS;
            }
            A::Force => info.flags |= ALTER_RECREATE,
            A::Option(option) => create_info.add_option(thd, &mut info, option)?,
            A::Order(list) => {
                info.flags |= ALTER_ORDER;
                info.order = Some(list);
            }
            A::PartitionBy(tree) => partition_change = Some(partition_by(thd, text, *tree)?),
            A::RemovePartitioning => partition_change = Some(PartitionChange::Remove),
        }
    }
    Ok(Changes {
        items,
        info,
        create_info,
        partition_change,
        new_name,
    })
}

/// What PREPARE refuses already, which MySQL sees while it parses ALTER TABLE
pub fn check_alter_table(thd: &mut Thd, text: &[u8], stmt: PtAlterTableStmt) -> Result<(), Reported> {
    let AlterTableActions::List(actions) = stmt.actions else {
        return Ok(());
    };
    let name = table_name(thd, &stmt.table_name)?;
    contextualize(thd, text, &name, actions).map(|_| ())
}

/// ALTER TABLE
pub fn alter_table(thd: &mut Thd, text: &[u8], stmt: PtAlterTableStmt) -> Result<(), Reported> {
    let name = table_name(thd, &stmt.table_name)?;
    let (actions, partition_change) = match stmt.actions {
        AlterTableActions::List(actions) => (actions, None),
        AlterTableActions::Standalone(action) => match change_of(thd, text, *action)? {
            Ok(change) => (Vec::new(), Some(change)),
            Err(other) => return alter_partitions(thd, &name, *other),
        },
    };
    let Changes {
        items,
        info,
        mut create_info,
        partition_change: with_others,
        new_name,
    } = contextualize(thd, text, &name, actions)?;
    let partition_change = partition_change.or(with_others);
    // `is_view_metadata_update_needed`
    let changes_views = info.flags
        & (ALTER_ADD_COLUMN
            | ALTER_DROP_COLUMN
            | ALTER_CHANGE_COLUMN
            | ALTER_RENAME
            | ALTER_OPTIONS
            | ALTER_CHANGE_COLUMN_DEFAULT)
        != 0
        && find_temporary_table(thd, &name.db, &name.table_name).is_none();
    let to = new_name.clone();
    create_info.partition_change = partition_change;
    let altered = mysql_alter_table(thd, &name, new_name, create_info, info, items, stmt.flags).and_then(|copied| {
        if changes_views {
            update_referencing_views_metadata(thd, &name, to.as_ref(), Change::Update)?;
        }
        Ok(copied)
    });
    end_alter(thd, altered)
}

/// What ALTER TABLE does with partitions alone that leaves the table's description as it is.
fn alter_partitions(thd: &mut Thd, name: &TableName, action: PtAlterTableStandaloneAction) -> Result<(), Reported> {
    use PtAlterTableStandaloneAction as A;
    let done = match action {
        A::TruncatePartition { names } => truncate_partition(thd, name, names),
        A::ExchangePartition {
            partition_name,
            table_name: swap,
            validation,
        } => {
            let swap = table_name(thd, &swap)?;
            let validates = !matches!(validation, parser::WithValidation::Without);
            exchange_partition(thd, name, &swap, &utf8(&partition_name), validates)
        }
        _ => return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["this ALTER TABLE".into()])),
    };
    end_statement(thd, done)
}

/// The answer: how many rows were copied; nothing of it for a new name alone.
fn end_alter(thd: &mut Thd, altered: Result<Option<u64>, Reported>) -> Result<(), Reported> {
    let copied = *altered.as_ref().unwrap_or(&None);
    end_statement(thd, altered.map(|_| ()))?;
    let Some(copied) = copied else {
        return Ok(());
    };
    let warnings = thd.da().current_statement_cond_count;
    let args = [(copied as i64).into(), 0i64.into(), i64::from(warnings).into()];
    let info = errors::format(errors::text_in(ER_INSERT_INFO, thd.message_language), &args);
    thd.da().reset_status();
    thd.my_ok(copied, 0, &info);
    Ok(())
}

/// Whether the text of a stored expression names a column.
fn names_column(expression: &str, column: &str) -> bool {
    let quoted = format!("`{}`", column.replace('`', "``"));
    crate::table::lower_case(expression).contains(&crate::table::lower_case(&quoted))
}

/// `check_if_field_used_by_generated_column_or_default`
fn check_dependent(thd: &mut Thd, old: &Table, alter_info: &AlterInfo, column: &str) -> Result<(), Reported> {
    for other in &old.columns {
        let is_dropped = alter_info
            .drop_list
            .iter()
            .any(|d| d.0 == DropType::Column && same_ident(&d.1, &other.name));
        if is_dropped || same_ident(&other.name, column) {
            continue;
        }
        let code = if names_column(&utf8(&other.generation_expression), column) {
            if other.hidden == dd::ColumnHidden::HiddenSql {
                ER_DEPENDENT_BY_FUNCTIONAL_INDEX
            } else {
                ER_DEPENDENT_BY_GENERATED_COLUMN
            }
        } else if names_column(&utf8(&other.default_option), column) {
            ER_DEPENDENT_BY_DEFAULT_GENERATED_VALUE
        } else {
            continue;
        };
        return Err(thd.my_error(code, &[column.into()]));
    }
    Ok(())
}

/// `init_create_options_from_share`: what the statement does not say stays.
fn init_create_options(create_info: &mut CreateInfo, share: &TableShare, old: &Table) {
    let used = create_info.info.used_fields;
    let is = |flag: u64| used & flag != 0;
    let info = &mut create_info.info;
    let mut keep = |flag, f: &mut dyn FnMut(&mut HaCreateInfo)| {
        if !is(flag) {
            f(info);
        }
    };
    keep(HA_CREATE_USED_MIN_ROWS, &mut |i| i.min_rows = share.min_rows);
    keep(HA_CREATE_USED_MAX_ROWS, &mut |i| i.max_rows = share.max_rows);
    keep(HA_CREATE_USED_AVG_ROW_LENGTH, &mut |i| {
        i.avg_row_length = share.avg_row_length
    });
    keep(HA_CREATE_USED_DEFAULT_CHARSET, &mut |i| {
        i.default_table_charset = Some(share.table_charset)
    });
    keep(HA_CREATE_USED_KEY_BLOCK_SIZE, &mut |i| {
        i.key_block_size = share.key_block_size
    });
    keep(HA_CREATE_USED_STATS_SAMPLE_PAGES, &mut |i| {
        i.stats_sample_pages = share.stats_sample_pages
    });
    keep(HA_CREATE_USED_CONNECTION, &mut |i| {
        i.connect_string.clone_from(&share.connect_string)
    });
    keep(HA_CREATE_USED_COMMENT, &mut |i| i.comment.clone_from(&share.comment));
    keep(HA_CREATE_USED_COMPRESS, &mut |i| i.compress.clone_from(&share.compress));
    keep(HA_CREATE_USED_ENCRYPT, &mut |i| {
        i.encrypt_type.clone_from(&share.encrypt_type)
    });
    keep(HA_CREATE_USED_ROW_FORMAT, &mut |i| i.row_type = share.row_type);
    keep(HA_CREATE_USED_SECONDARY_ENGINE, &mut |i| {
        i.secondary_engine.clone_from(&share.secondary_engine)
    });
    keep(HA_CREATE_USED_TABLESPACE, &mut |i| {
        let is_explicit = old.options.get_bool("explicit_tablespace").unwrap_or(false);
        i.tablespace = share.tablespace.clone().filter(|_| is_explicit);
    });
    for (flag, bits) in [
        (HA_CREATE_USED_PACK_KEYS, HA_OPTION_PACK_KEYS | HA_OPTION_NO_PACK_KEYS),
        (HA_CREATE_USED_CHECKSUM, HA_OPTION_CHECKSUM | HA_OPTION_NO_CHECKSUM),
        (
            HA_CREATE_USED_DELAY_KEY_WRITE,
            HA_OPTION_DELAY_KEY_WRITE | HA_OPTION_NO_DELAY_KEY_WRITE,
        ),
        (
            HA_CREATE_USED_STATS_PERSISTENT,
            HA_OPTION_STATS_PERSISTENT | HA_OPTION_NO_STATS_PERSISTENT,
        ),
    ] {
        keep(flag, &mut |i| i.table_options |= share.db_create_options & bits);
    }
    if !is(HA_CREATE_USED_STATS_AUTO_RECALC) {
        create_info.stats_auto_recalc = old.options.get("stats_auto_recalc").unwrap_or(0);
    }
    if create_info.storage_media == 0 {
        create_info.storage_media = old.options.get("storage").unwrap_or(0);
    }
}

/// What `prepare_fields_and_keys` works with.
struct Alter<'a> {
    old: &'a Table,
    share: &'a TableShare,
    default_charset: &'static CharsetInfo,
    alter_info: &'a mut AlterInfo,
    items: &'a mut StatementItems,
}

impl Alter<'_> {
    /// Takes the first entry of a kind and name from the list of what is dropped.
    fn take_drop(&mut self, kind: DropType, name: &str) -> bool {
        let list = &mut self.alter_info.drop_list;
        let place = list.iter().position(|d| d.0 == kind && same_ident(&d.1, name));
        place.map(|i| list.remove(i)).is_some()
    }

    /// `apply_alter_column_attributes`
    fn apply_changes(&mut self, thd: &mut Thd, field: &mut CreateField) -> Result<(), Reported> {
        let list = &mut self.alter_info.alter_list;
        let Some(place) = list.iter().position(|a| same_ident(&a.0, &field.field_name)) else {
            return Ok(());
        };
        let change = list.remove(place).1;
        if matches!(change, AlterColumn::SetDefault(_) | AlterColumn::DropDefault) {
            self.alter_info.changed_defaults.push(field.field_name.clone());
        }
        match change {
            AlterColumn::Visible(true) => field.hidden = HiddenType::Visible,
            AlterColumn::Visible(false) => field.hidden = HiddenType::HiddenUser,
            AlterColumn::MaskingPolicy(policy) => field.masking_policy = policy.map(Into::into),
            AlterColumn::DropDefault => {
                (field.constant_default, field.default_val_expr) = (None, None);
                field.auto_flags &= !(DEFAULT_NOW | GENERATED_FROM_EXPRESSION);
                field.flags |= NO_DEFAULT_VALUE_FLAG;
            }
            AlterColumn::SetDefault(expr) => {
                let name = field.field_name.clone();
                (field.constant_default, field.default_val_expr) = (None, None);
                field.auto_flags &= !(DEFAULT_NOW | GENERATED_FROM_EXPRESSION);
                field.flags &= !NO_DEFAULT_VALUE_FLAG;
                let literal = matches!(
                    expr.kind,
                    parser::PtExprKind::Null
                        | parser::PtExprKind::Int { .. }
                        | parser::PtExprKind::Uint { .. }
                        | parser::PtExprKind::Decimal { .. }
                        | parser::PtExprKind::Float { .. }
                        | parser::PtExprKind::NegLiteral { .. }
                        | parser::PtExprKind::HexString { .. }
                        | parser::PtExprKind::BinString { .. }
                        | parser::PtExprKind::TextLiteral(_)
                        | parser::PtExprKind::TemporalLiteral { .. }
                );
                if literal {
                    match self.items.default_literal(thd, expr, field.sql_type)? {
                        DefaultLiteral::Value(_) if field.flags & BLOB_FLAG != 0 => {
                            return Err(thd.my_error(ER_BLOB_CANT_HAVE_DEFAULT, &[(&name).into()]));
                        }
                        DefaultLiteral::Value(value) => field.constant_default = Some(value),
                        DefaultLiteral::EmptyHex => {
                            return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&name).into()]));
                        }
                        // NULL is said to a NOT NULL column when its default is made.
                        _ => field.constant_default = Some(ConstantValue::Null),
                    }
                } else {
                    let item = self.items.itemize(thd, expr)?;
                    self.items.pre_validate(thd, item, &name, Source::DefaultExpression)?;
                    field.default_val_expr = Some(Box::new(ValueGenerator {
                        expr: self.items.print(thd, item),
                        stored: true,
                        base_columns: Bitmap::new(0),
                        named_columns: Bitmap::new(0),
                    }));
                    field.auto_flags |= GENERATED_FROM_EXPRESSION;
                    self.alter_info
                        .generators
                        .push((name.clone(), item, Source::DefaultExpression));
                }
                if field.gcol_info.is_some() {
                    let args = ["DEFAULT".into(), "generated column".into()];
                    return Err(thd.my_error(ER_WRONG_USAGE, &args));
                }
                if field.auto_flags & NEXT_NUMBER != 0 && field.default_val_expr.is_some() {
                    return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&name).into()]));
                }
            }
        }
        Ok(())
    }

    /// The columns of the new table: those there are, changed or not, and the new ones in their places.
    fn columns(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let table = self.share.table_name.clone();
        let mut given = std::mem::take(&mut self.alter_info.create_list);
        let (mut columns, mut functional): (Vec<CreateField>, Vec<CreateField>) = Default::default();
        let mut renames = std::mem::take(&mut self.alter_info.alter_rename_column_list);
        for (i, field) in self.share.fields.iter().enumerate() {
            let name = field.field_name.as_str();
            if self.take_drop(DropType::Column, name) {
                check_dependent(thd, self.old, self.alter_info, name)?;
                continue;
            }
            let changed = given
                .iter()
                .position(|g| g.change.as_deref().is_some_and(|c| same_ident(c, name)));
            if let Some(place) = changed {
                let def = &mut given[place];
                def.field = Some(i as u16);
                def.old_char_length = field.char_length() / field.charset.mbmaxlen;
                if !same_ident(&def.field_name, name) {
                    check_dependent(thd, self.old, self.alter_info, name)?;
                }
                if field.gcol_info.as_ref().map(|g| g.stored) != def.gcol_info.as_ref().map(|g| g.stored)
                    && (field.is_virtual_gcol() || def.is_virtual_gcol())
                {
                    let args = ["Changing the STORED status".into()];
                    return Err(thd.my_error(ER_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN, &args));
                }
                if !def.is_explicit_collation {
                    // `prepare_create_field` takes the character set of a column that is there for one that is asked for.
                    def.charset = self.default_charset;
                }
                // One that is moved stands where it was until its turn comes.
                let is_moved = def.after.is_some();
                columns.push(if is_moved { def.clone() } else { given.remove(place) });
                continue;
            }
            let mut def = CreateField::from_field(thd, field, Some((field, &self.share.default_values)))?;
            if let Some(column) = self.old.get_column(name) {
                def.is_explicit_collation = column.is_explicit_collation;
                (def.is_unsigned, def.is_zerofill) = (column.is_unsigned, column.is_zerofill);
            }
            self.apply_changes(thd, &mut def)?;
            if let Some(place) = renames.iter().position(|r| same_ident(&r.0, name)) {
                check_dependent(thd, self.old, self.alter_info, name)?;
                let (from, to) = renames.remove(place);
                (def.change, def.field_name) = (Some(from), to);
            }
            if def.is_field_for_functional_index() {
                functional.push(def);
            } else {
                columns.push(def);
            }
        }
        let bad_field =
            |thd: &mut Thd, name: &str| Err(thd.my_error(ER_BAD_FIELD_ERROR, &[name.into(), (&table).into()]));
        for def in given {
            if let Some(change) = def.change.as_deref() {
                if def.field.is_none() {
                    return bad_field(thd, change);
                }
                columns.retain(|c| c.field != def.field);
            }
            let place = match def.after.as_deref() {
                None => columns.len(),
                Some("") => 0,
                Some(after) => match columns.iter().position(|c| same_ident(&c.field_name, after)) {
                    Some(place) => place + 1,
                    None => return bad_field(thd, after),
                },
            };
            columns.insert(place, def);
        }
        if let Some((name, _)) = renames.first() {
            return bad_field(thd, name);
        }
        if let Some((name, _)) = self.alter_info.alter_list.first() {
            return bad_field(thd, name);
        }
        columns.extend(functional);
        if columns.is_empty() {
            return Err(thd.my_error(ER_CANT_REMOVE_ALL_FIELDS, &[]));
        }
        self.alter_info.create_list = columns;
        Ok(())
    }

    /// The keys that stay, before the new ones. A key loses the columns that are gone.
    fn keys(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let table = self.share.table_name.clone();
        let mut specs = Vec::new();
        let mut unseen = self.alter_info.alter_index_visibility_list.clone();
        let mut renames = self.alter_info.alter_rename_key_list.clone();
        for (key_nr, key) in self.share.keys.iter().enumerate() {
            if self.take_drop(DropType::Key, &key.name) {
                continue;
            }
            let mut dropped = false;
            let mut parts = Vec::new();
            for part in key.user_parts() {
                let field = &self.share.fields[usize::from(part.field_index)];
                let mut columns = self.alter_info.create_list.iter();
                let Some(column) = columns.find(|c| c.field == Some(part.field_index)) else {
                    dropped = true;
                    continue;
                };
                let mbmaxlen = field.charset.mbmaxlen;
                let mut length = u32::from(part.length);
                let blob_limit = match column.sql_type {
                    FieldType::TinyBlob => 0xff,
                    FieldType::Blob => 0xffff,
                    FieldType::MediumBlob => 0xff_ffff,
                    FieldType::LongBlob => usize::MAX,
                    _ => column.max_display_width_in_codepoints(),
                };
                if !field.field_type().can_have_key_part()
                    || !column.sql_type.can_have_key_part()
                    || key.flags & HA_SPATIAL != 0
                    || field.field_length == length && field.field_type() != FieldType::Blob
                    || blob_limit != 0 && blob_limit < (length / mbmaxlen) as usize
                {
                    length = 0;
                }
                let mut spec = KeyPartSpec::column(&column.field_name, length / mbmaxlen);
                spec.is_ascending = !part.is_reverse();
                spec.is_functional = column.is_field_for_functional_index();
                parts.push(spec);
            }
            if parts.is_empty() {
                continue;
            }
            let mut name = key.name.clone();
            let mut generated = key.flags & HA_GENERATED_KEY != 0;
            if let Some(place) = renames.iter().position(|r| same_ident(&r.0, &name)) {
                let (from, to) = renames.remove(place);
                if let Some(wrong) = [from, to.clone()].iter().find(|n| is_primary_name(n)) {
                    return Err(thd.my_error(ER_WRONG_NAME_FOR_INDEX, &[wrong.into()]));
                }
                (name, generated) = (to, false);
            }
            let mut is_visible = key.is_visible;
            for (_, visible) in unseen.extract_if(.., |u| same_ident(&u.0, &name)) {
                if key_nr as u32 == self.share.primary_key {
                    return Err(thd.my_error(ER_PK_INDEX_CANT_BE_INVISIBLE, &[]));
                }
                is_visible = visible;
            }
            let key_type = match () {
                () if key.flags & HA_SPATIAL != 0 => KeyType::Spatial,
                () if key.flags & HA_NOSAME != 0 && is_primary_name(&name) => KeyType::Primary,
                () if key.flags & HA_NOSAME != 0 => KeyType::Unique,
                () if key.flags & HA_FULLTEXT != 0 => KeyType::Fulltext,
                () => KeyType::Multiple,
            };
            let mut spec = KeySpec::new(key_type, Some(name), parts);
            spec.generated = generated;
            spec.check_for_duplicate_indexes = dropped;
            spec.key_create_info = KeyCreateInfo {
                algorithm: if key.is_algorithm_explicit {
                    key.algorithm
                } else {
                    KeyAlgorithm::SeSpecific
                },
                is_algorithm_explicit: key.is_algorithm_explicit,
                block_size: if key.flags & HA_USES_BLOCK_SIZE != 0 {
                    key.block_size
                } else {
                    0
                },
                parser_name: key.parser_name.clone(),
                comment: key.comment.clone(),
                is_visible,
                engine_attribute: key.engine_attribute.clone(),
                secondary_engine_attribute: key.secondary_engine_attribute.clone(),
            };
            specs.push(spec);
        }
        let missing = renames.first().map(|r| r.0.clone());
        if let Some(name) = missing.or(unseen.first().map(|u| u.0.clone())) {
            return Err(thd.my_error(ER_KEY_DOES_NOT_EXITS, &[(&name).into(), (&table).into()]));
        }
        specs.append(&mut self.alter_info.key_list);
        self.alter_info.key_list = specs;
        Ok(())
    }

    /// `transfer_preexisting_foreign_keys`: those that are not dropped, with the names that their columns have now.
    fn foreign_keys(
        &mut self,
        thd: &mut Thd,
        name: &TableName,
        target: &TableName,
    ) -> Result<Vec<ForeignKeySpec>, Reported> {
        let fields = &self.share.fields;
        let same_name = |list: &[CreateField], old: &str| {
            let is_it = |c: &&CreateField| {
                c.field
                    .is_some_and(|i| same_ident(&fields[usize::from(i)].field_name, old))
            };
            list.iter().find(is_it).map(|c| c.field_name.clone())
        };
        let mut kept = Vec::new();
        for fk in &self.old.foreign_keys {
            if self.take_drop(DropType::ForeignKey, &fk.name) {
                continue;
            }
            let list = &self.alter_info.create_list;
            let is_to = |n: &TableName| n.is(&fk.referenced_table_schema_name, &fk.referenced_table_name);
            let mut columns = Vec::new();
            for element in &fk.elements {
                let old = &self.old.columns[element.column_opx as usize].name;
                let Some(own) = same_name(list, old) else {
                    return Err(thd.my_error(ER_FK_COLUMN_CANNOT_DROP, &[old.into(), (&fk.name).into()]));
                };
                let ref_name = &element.referenced_column_name;
                let mut referenced = ref_name.clone();
                if is_to(name) {
                    let Some(now) = same_name(list, ref_name) else {
                        let args = [ref_name.into(), (&fk.name).into(), (&self.old.name).into()];
                        return Err(thd.my_error(ER_FK_COLUMN_CANNOT_DROP_CHILD, &args));
                    };
                    referenced = now;
                } else if is_to(target) {
                    // The table gets the name of the parent that was missing.
                    let Some(now) = list.iter().find(|c| same_ident(&c.field_name, ref_name)) else {
                        let args = [ref_name.into(), (&fk.name).into(), (&target.table_name).into()];
                        return Err(thd.my_error(ER_FK_NO_COLUMN_PARENT, &args));
                    };
                    if now.is_virtual_gcol() {
                        let args = [(&fk.name).into(), ref_name.into()];
                        return Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args));
                    }
                }
                columns.push((own, referenced));
            }
            kept.push(ForeignKeySpec {
                name: fk.name.clone(),
                unique_index_name: fk.unique_constraint_name.clone(),
                match_opt: fk.match_option,
                update_opt: fk.update_rule,
                delete_opt: fk.delete_rule,
                ref_db: fk.referenced_table_schema_name.clone(),
                ref_table: fk.referenced_table_name.clone(),
                columns,
            });
        }
        Ok(kept)
    }

    /// `prepare_check_constraints_for_alter`: the checks that stay. One about dropped columns alone goes with them.
    fn checks(&mut self, thd: &mut Thd) -> Result<Vec<StoredCheck>, Reported> {
        let (mut kept, mut newly_enforced) = (Vec::new(), false);
        for check in &self.old.check_constraints {
            if self.take_drop(DropType::CheckConstraint, &check.name) {
                continue;
            }
            let clause = utf8(&check.check_clause);
            let fields = self.share.fields.iter().enumerate();
            let named: Vec<_> = fields.filter(|(_, f)| names_column(&clause, &f.field_name)).collect();
            let still = |i: usize, name: &str| {
                let mut columns = self.alter_info.create_list.iter();
                columns.any(|c| c.field == Some(i as u16) && same_ident(&c.field_name, name))
            };
            let gone: Vec<_> = named.iter().filter(|(i, f)| !still(*i, &f.field_name)).collect();
            if let Some((i, field)) = gone.first() {
                let is_dropped = !self.alter_info.create_list.iter().any(|c| c.field == Some(*i as u16));
                if is_dropped && named.len() == 1 {
                    continue;
                }
                let args = [(&check.name).into(), (&field.field_name).into()];
                return Err(thd.my_error(ER_DEPENDENT_BY_CHECK_CONSTRAINT, &args));
            }
            let was_enforced = check.constraint_state == EnumConstraintState::Enforced;
            let mut is_enforced = was_enforced;
            self.alter_info
                .alter_constraint_enforcement_list
                .retain(|(_, name, enforced)| {
                    let is_it = same_ident(name, &check.name);
                    if is_it {
                        is_enforced = *enforced;
                    }
                    !is_it
                });
            newly_enforced |= is_enforced && !was_enforced;
            kept.push(StoredCheck {
                name: check.name.clone(),
                check_expr: check.check_clause.clone(),
                is_enforced,
            });
        }
        if let Some((_, name, _)) = self.alter_info.alter_constraint_enforcement_list.first() {
            return Err(thd.my_error(ER_CHECK_CONSTRAINT_NOT_FOUND, &[name.into()]));
        }
        let mut added = self.alter_info.check_constraint_spec_list.iter().map(|c| &c.name);
        if let Some(name) = added.find(|name| kept.iter().any(|old| same_ident(&old.name, name))) {
            return Err(thd.my_error(ER_CHECK_CONSTRAINT_DUP_NAME, &[name.into()]));
        }
        newly_enforced |= self.alter_info.check_constraint_spec_list.iter().any(|c| c.is_enforced);
        self.alter_info.flags &= !ENFORCE_CHECK_CONSTRAINT;
        if newly_enforced {
            self.alter_info.flags |= ENFORCE_CHECK_CONSTRAINT;
        }
        Ok(kept)
    }

    /// What was to be dropped and is not there.
    fn check_all_dropped(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let Some((kind, name)) = self.alter_info.drop_list.first() else {
            return Ok(());
        };
        let code = match kind {
            DropType::CheckConstraint => ER_CHECK_CONSTRAINT_NOT_FOUND,
            _ => ER_CANT_DROP_FIELD_OR_KEY,
        };
        Err(thd.my_error(code, &[name.into()]))
    }
}

fn enforcement_flag(is_enforced: bool) -> u64 {
    match is_enforced {
        true => ENFORCE_CHECK_CONSTRAINT,
        false => SUSPEND_CHECK_CONSTRAINT,
    }
}

/// `Drop_constraint_type_resolver`, `Enforce_constraint_type_resolver`: what DROP CONSTRAINT and ALTER CONSTRAINT mean by a name.
fn resolve_constraint_types(
    thd: &mut Thd,
    share: &TableShare,
    old: &Table,
    alter_info: &mut AlterInfo,
) -> Result<(), Reported> {
    let is_key = |name: &str| share.keys.iter().any(|k| k.is_unique() && same_ident(&k.name, name));
    let is_foreign = |name: &str| old.foreign_keys.iter().any(|f| same_ident(&f.name, name));
    let is_check = |name: &str| old.check_constraints.iter().any(|c| same_ident(&c.name, name));
    for (kind, name) in &mut alter_info.drop_list {
        if *kind != DropType::AnyConstraint {
            continue;
        }
        let name = name.as_str();
        let kinds = [
            (is_key(name), DropType::Key, ALTER_DROP_INDEX),
            (is_foreign(name), DropType::ForeignKey, DROP_FOREIGN_KEY),
            (is_check(name), DropType::CheckConstraint, DROP_CHECK_CONSTRAINT),
        ];
        let mut found = kinds.into_iter().filter(|k| k.0);
        let Some((_, is, flag)) = found.next() else {
            return Err(thd.my_error(ER_CONSTRAINT_NOT_FOUND, &[name.into()]));
        };
        if found.next().is_some() {
            let args = [name.into(), "DROP".into()];
            return Err(thd.my_error(ER_MULTIPLE_CONSTRAINTS_WITH_SAME_NAME, &args));
        }
        *kind = is;
        alter_info.flags |= flag;
    }
    for (kind, name, is_enforced) in &mut alter_info.alter_constraint_enforcement_list {
        if *kind != DropType::AnyConstraint {
            continue;
        }
        let name = name.as_str();
        match (is_check(name), is_key(name) || is_foreign(name)) {
            (true, false) => {
                *kind = DropType::CheckConstraint;
                alter_info.flags |= enforcement_flag(*is_enforced);
            }
            (true, true) => {
                let args = [name.into(), "ALTER".into()];
                return Err(thd.my_error(ER_MULTIPLE_CONSTRAINTS_WITH_SAME_NAME, &args));
            }
            (false, true) => {
                return Err(thd.my_error(ER_ALTER_CONSTRAINT_ENFORCEMENT_NOT_SUPPORTED, &[name.into()]));
            }
            (false, false) => return Err(thd.my_error(ER_CONSTRAINT_NOT_FOUND, &[name.into()])),
        }
    }
    Ok(())
}

/// What a statement asks for that no table could do.
fn check_alter(
    thd: &mut Thd,
    table: &TableName,
    create_info: &CreateInfo,
    alter_info: &AlterInfo,
    flags: &AlterFlags,
) -> Result<(), Reported> {
    if let Some(log) = log_table(table) {
        if log.is_enabled() {
            return Err(thd.my_error(ER_BAD_LOG_STATEMENT, &["ALTER".into()]));
        }
        let keeps_logs = |hton: &Arc<dyn Handlerton>| hton.flags() & HTON_SUPPORT_LOG_TABLES != 0;
        if create_info.uses(HA_CREATE_USED_ENGINE) && !create_info.info.db_type.as_ref().is_some_and(keeps_logs) {
            return Err(thd.my_error(ER_UNSUPORTED_LOG_ENGINE, &[]));
        }
        if create_info.partition_change.is_some() {
            return Err(thd.my_error(ER_WRONG_USAGE, &["PARTITION".into(), "log table".into()]));
        }
    }
    if create_info.transactional_ddl {
        let args = ["with ALTER TABLE command.".into()];
        return Err(thd.my_error(ER_NOT_ALLOWED_WITH_START_TRANSACTION, &args));
    }
    if flags.validation.is_some() && alter_info.flags & (ALTER_ADD_COLUMN | ALTER_CHANGE_COLUMN) == 0 {
        return Err(thd.my_error(ER_WRONG_USAGE, &["ALTER".into(), "WITH VALIDATION".into()]));
    }
    if flags.algo == Some(AlterTableAlgorithm::Instant) && flags.lock.is_some_and(|l| l != AlterTableLock::Default) {
        let args = ["ALGORITHM=INSTANT".into(), "LOCK=NONE/SHARED/EXCLUSIVE".into()];
        return Err(thd.my_error(ER_WRONG_USAGE, &args));
    }
    Ok(())
}

fn is_text(t: FieldType) -> bool {
    t.is_blob()
        || matches!(
            t,
            FieldType::Varchar | FieldType::String | FieldType::Enum | FieldType::Set
        )
}

/// Whether the rows of the old table are rows of the new one, and its keys the same but for their names: then only the
/// description changes (what `handler::check_if_supported_inplace_alter` allows every engine).
fn is_description_only(old: &Table, new: &Table) -> bool {
    let columns = |t: &Table| -> Vec<_> {
        let seen = t.columns.iter().filter(|c| !c.is_se_hidden());
        let layout = |c: &dd::Column| {
            // More names at the end of an ENUM or SET change nothing that is stored, as long as the numbers have room.
            let of_names = matches!(c.type_, EnumColumnTypes::Enum | EnumColumnTypes::Set);
            let length = if of_names { 0 } else { c.char_length };
            let type_ = (c.type_, length, c.is_nullable, c.is_unsigned, c.numeric_scale);
            let elements = match c.type_ {
                EnumColumnTypes::Enum => handler::get_enum_pack_length(c.elements.len()),
                EnumColumnTypes::Set => handler::get_set_pack_length(c.elements.len()),
                _ => 0,
            };
            let text = if of_names {
                String::new()
            } else {
                c.column_type_utf8.clone()
            };
            let generated = (c.generation_expression.clone(), c.is_virtual, c.is_auto_increment);
            (type_, elements, generated, text)
        };
        seen.map(layout).collect()
    };
    let text_collations = |t: &Table| -> Vec<_> {
        let of_text = |c: &&dd::Column| is_text(dd::dd_table_share::dd_get_old_field_type(c.type_));
        t.columns.iter().filter(of_text).map(|c| c.collation_id).collect()
    };
    let keys = |t: &Table| -> Vec<_> {
        let seen = t.indexes.iter().filter(|i| !i.hidden);
        let parts = |i: &dd::Index| -> Vec<_> {
            let seen = i.elements.iter().filter(|e| !e.hidden);
            seen.map(|e| (e.column_opx, e.length, e.order)).collect()
        };
        seen.map(|i| (i.type_, i.algorithm, parts(i))).collect()
    };
    let options = |t: &Table| {
        let names = ["row_type", "key_block_size", "pack_record", "compress", "encrypt_type"];
        names.map(|n| t.options.get_str(n).map(str::to_owned))
    };
    let old_names = |(a, b): (&dd::Column, &dd::Column)| {
        let same = |(a, b): (&dd::ColumnTypeElement, &dd::ColumnTypeElement)| a.name == b.name;
        a.elements.len() <= b.elements.len() && a.elements.iter().zip(&b.elements).all(same)
    };
    let seen = |c: &&dd::Column| !c.is_se_hidden();
    old.engine == new.engine
        && old
            .columns
            .iter()
            .filter(seen)
            .zip(new.columns.iter().filter(seen))
            .all(old_names)
        && options(old) == options(new)
        && columns(old) == columns(new)
        && text_collations(old) == text_collations(new)
        && keys(old) == keys(new)
}

/// `mysql_alter_table`: the number of rows that were copied; `None` if the table only got another name.
fn mysql_alter_table(
    thd: &mut Thd,
    table: &TableName,
    new_name: Option<TableName>,
    create_info: CreateInfo,
    alter_info: AlterInfo,
    items: StatementItems,
    flags: AlterFlags,
) -> Result<Option<u64>, Reported> {
    let Some(place) = find_temporary_table(thd, &table.db, &table.table_name) else {
        return alter_open_table(thd, table, new_name, create_info, alter_info, items, flags, None);
    };
    let listed = &mut thd.slot::<TemporaryTables>().tables[place];
    let Some(open) = listed.table.take() else {
        return Err(thd.my_error(ER_CANT_REOPEN_TABLE, &[(&table.table_name).into()]));
    };
    let mut own = TemporaryTable {
        share: listed.share.clone(),
        tmp_table_def: listed.tmp_table_def.clone(),
        table: Some(open),
        binlog_drop: listed.binlog_drop,
    };
    let own_ = Some(&mut own);
    let altered = alter_open_table(thd, table, new_name, create_info, alter_info, items, flags, own_);
    if let Some(open) = &mut own.table {
        let _ = open.ha_reset();
        open.reset();
    }
    let tables = &mut thd.slot::<TemporaryTables>().tables;
    match altered {
        Ok(_) => {
            tables.remove(place);
            tables.insert(0, own);
        }
        Err(_) => tables[place].table = own.table,
    }
    altered
}

/// The same, of a temporary table if one is given, in whose place its new version is afterwards.
/// Engines without transactions are not asked what they can do in place: their tables are copied where more than the description
/// changes.
#[allow(clippy::too_many_arguments)]
fn alter_open_table(
    thd: &mut Thd,
    table: &TableName,
    new_name: Option<TableName>,
    mut create_info: CreateInfo,
    mut alter_info: AlterInfo,
    mut items: StatementItems,
    flags: AlterFlags,
    mut temporary: Option<&mut TemporaryTable>,
) -> Result<Option<u64>, Reported> {
    let is_temporary = temporary.is_some();
    check_alter(thd, table, &create_info, &alter_info, &flags)?;
    // The files of a table stay where they are.
    let moved = [
        (create_info.info.data_file_name.take(), "DATA DIRECTORY"),
        (create_info.info.index_file_name.take(), "INDEX DIRECTORY"),
    ];
    for (_, option) in moved.iter().filter(|m| m.0.is_some()) {
        thd.push_warning(session::Severity::Warning, WARN_OPTION_IGNORED, &[(*option).into()]);
    }
    let target = new_name.unwrap_or_else(|| table.clone());
    let is_renamed = !table.is(&target.db, &target.table_name);
    let mut names = vec![table.clone()];
    if is_renamed {
        names.push(target.clone());
    }
    if is_temporary {
        create_info.info.options |= HA_LEX_CREATE_TMP_TABLE;
    } else {
        lock_table_names(thd, &names, true, false)?;
        lock_tablespaces_of(thd, &[], named_tablespaces(&create_info))?;
    }
    let parents = alter_info.key_list.iter().filter_map(|key| key.foreign.as_ref());
    let parents = parents.map(|fk| TableName {
        db: fk.ref_db.clone(),
        table_name: fk.ref_table.clone(),
    });
    let parents: Vec<TableName> = parents.collect();
    if !is_temporary {
        for parent in parents
            .iter()
            .filter(|p| !names.iter().any(|n| n.is(&p.db, &p.table_name)))
        {
            check_is_locked(thd, parent)?;
        }
        lock_fk_tables(thd, &names, parents.clone())?;
    }
    let db_and_name = [(&table.db).into(), (&table.table_name).into()];
    let sorted = |mut def: Table| {
        def.sort_constraints();
        Arc::new(def)
    };
    let found = match &temporary {
        Some(own) => Some(AbstractTable::Table(Arc::new(own.tmp_table_def.clone()))),
        None => DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)?,
    };
    let old = match found {
        Some(AbstractTable::Table(def)) => sorted(Table::clone(&def)),
        Some(AbstractTable::View(_)) => {
            let args = [(&table.db).into(), (&table.table_name).into(), "BASE TABLE".into()];
            return Err(thd.my_error(ER_WRONG_OBJECT, &args));
        }
        None => return Err(thd.my_error(ER_NO_SUCH_TABLE, &db_and_name)),
    };
    // As in C++, where a table that only gets a new name is opened, too.
    let old_hton = table_storage_engine(thd, &old)?;
    let old_path = build_table_filename(&table.db, &table.table_name, "", 0);
    let share = match &temporary {
        Some(own) => own.share.clone(),
        None => {
            let how = open_as(&table.db, &table.table_name, &old_path);
            let share = open_table_def(thd, &old, &how, old_hton.clone())?;
            Arc::new(set_base_columns(thd, share)?)
        }
    };
    if is_renamed && super::create::table_exists(thd, &target, is_temporary)? {
        return Err(thd.my_error(ER_TABLE_EXISTS_ERROR, &[(&target.table_name).into()]));
    }
    for parent in &parents {
        crate::auth::precheck::check_parent(thd, parent)?;
    }
    super::rename::check_trigger_schema(thd, &old, table, &target)?;
    // That of a temporary table can have been dropped since.
    let Some(schema) = DictionaryClient::acquire_schema(thd, &target.db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&target.db).into()]));
    };
    let partition_change = create_info.partition_change.take();
    // ADD, DROP and the like answer as what an engine does in place.
    let of_partitions = partition_change
        .as_ref()
        .is_some_and(|c| !matches!(c, PartitionChange::By(_) | PartitionChange::Remove));
    let no_lock = flags.lock == Some(AlterTableLock::None);
    // `is_simple_rename_or_index_change`; a temporary table is copied for that too.
    let is_simple = partition_change.is_none() && !is_temporary;
    if is_simple
        && alter_info.flags & !(ALTER_RENAME | ALTER_KEYS_ONOFF) == 0
        && create_info.info.used_fields == 0
        && alter_info.alter_list.is_empty()
        && flags.algo != Some(AlterTableAlgorithm::Copy)
        && (no_lock || flags.lock == Some(AlterTableLock::Shared))
    {
        let args = ["LOCK=NONE/SHARED".into(), "LOCK=EXCLUSIVE".into()];
        return Err(thd.my_error(ER_ALTER_OPERATION_NOT_SUPPORTED, &args));
    }
    if is_simple
        && alter_info.flags & !ALTER_RENAME == 0
        && create_info.info.used_fields == 0
        && alter_info.alter_list.is_empty()
    {
        if is_renamed {
            mysql_rename_table(thd, table, &target, &old, &schema, 0)?;
        }
        return Ok(None);
    }
    if let Some(enable) = alter_info.keys_onoff
        && !is_temporary
        && alter_info.flags & !ALTER_KEYS_ONOFF == 0
        && create_info.info.used_fields == 0
    {
        alter_table_manage_keys(thd, table, &old, enable)?;
        return Ok(None);
    }
    choose_engine_for_alter(thd, &mut create_info, &old_hton)?;
    let hton = create_info.hton().clone();
    let old = {
        let mut resolved = Table::clone(&old);
        print_resolved(thd, &share, &mut resolved)?;
        Arc::new(resolved)
    };
    if create_info.info.tablespace.is_some() || create_info.uses(HA_CREATE_USED_ENGINE) {
        let space = create_info.info.tablespace.clone().or_else(|| share.tablespace.clone());
        validate_tablespace_name(thd, space.as_deref(), &hton)?;
    }
    init_create_options(&mut create_info, &share, &old);
    if !create_info.uses(HA_CREATE_USED_AUTOEXTEND_SIZE) {
        create_info.info.autoextend_size = get_implicit_tablespace_options(thd, &old)?;
    }
    let open = temporary.as_mut().and_then(|own| own.table.as_mut());
    keep_auto_increment(thd, &mut create_info, &alter_info, &share, open)?;
    if create_info.uses(HA_CREATE_USED_DEFAULT_CHARSET)
        && !create_info.uses(HA_CREATE_USED_DEFAULT_COLLATE)
        && create_info.info.default_table_charset == Some(strings::my_charset_utf8mb4_0900_ai_ci)
    {
        let default = thd.variables.default_collation_for_utf8mb4.get();
        create_info.info.default_table_charset = default;
        if create_info.info.table_charset.is_some() {
            create_info.info.table_charset = default;
        }
    }
    check_engine(thd, &create_info)?;
    let of_old = (&table.db, &table.table_name);
    if hton.name() != old_hton.name()
        && !is_temporary
        && !(old.foreign_keys.is_empty()
            && DictionaryClient::fetch_foreign_key_parents(thd, of_old.0, of_old.1)?.is_empty())
    {
        return Err(thd.my_error(ER_FK_CANNOT_CHANGE_ENGINE, &[]));
    }
    let engine_is_set = create_info.uses(HA_CREATE_USED_ENGINE);
    // `alter_parts::need_copy`
    let moves_partitions = match &partition_change {
        Some(PartitionChange::Add(_)) => !matches!(
            old.partition_type,
            EnumPartitionType::Range
                | EnumPartitionType::RangeColumns
                | EnumPartitionType::List
                | EnumPartitionType::ListColumns
        ),
        Some(PartitionChange::Drop(_)) => false,
        _ => of_partitions,
    };
    let partitioning = prep_alter_part_table(thd, &share, &hton, engine_is_set, partition_change)?;
    create_info.part_info = partitioning.info;
    alter_info.drops_lost_rows = of_partitions;
    if is_temporary && create_info.part_info.is_some() {
        return Err(thd.my_error(ER_PARTITION_NO_TEMPORARY, &[]));
    }
    if create_info.part_info.is_some()
        && !DictionaryClient::fetch_foreign_key_parents(thd, &table.db, &table.table_name)?.is_empty()
    {
        return Err(thd.my_error(ER_FOREIGN_KEY_ON_PARTITIONED, &[]));
    }
    resolve_constraint_types(thd, &share, &old, &mut alter_info)?;
    let mut alter = Alter {
        old: &old,
        share: &share,
        default_charset: create_info.info.default_table_charset.unwrap_or(share.table_charset),
        alter_info: &mut alter_info,
        items: &mut items,
    };
    alter.columns(thd)?;
    if !thd.variables.explicit_defaults_for_timestamp {
        promote_first_timestamp_column(&mut alter.alter_info.create_list);
    }
    alter.keys(thd)?;
    let old_fks = alter.foreign_keys(thd, table, &target)?;
    let old_checks = alter.checks(thd)?;
    alter.check_all_dropped(thd)?;
    check_altered_geometry_columns(thd, &alter.alter_info.create_list, &share)?;
    // The numbers of the names that the server makes up go on from the highest there is.
    let highest = |names: &mut dyn Iterator<Item = &String>, middle: &str| {
        let prefix = format!("{}{middle}", table.table_name);
        names
            .filter_map(|n| n.strip_prefix(&prefix)?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
    };
    let fk_number = highest(&mut old.foreign_keys.iter().map(|f| &f.name), "_ibfk_");
    let check_number = highest(&mut old.check_constraints.iter().map(|c| &c.name), "_chk_");
    prepare_check_constraints(thd, &target, &mut alter_info, &items, check_number)?;
    if is_temporary {
        prepare_encryption(thd, &schema, &mut create_info)?;
    }
    let file = hton.create_handler(create_info.part_info.is_some());
    let mut prepare = Prepare {
        db: &target.db,
        table_name: &target.table_name,
        create_info: &mut create_info,
        alter_info: &mut alter_info,
        items: &mut items,
        file: &*file,
        select_field_count: 0,
        is_alter: true,
    };
    let keys = prepare.prepare(thd)?;
    let altered = AlteredTable {
        name: table,
        new_name: &target,
        def: &old,
    };
    let foreign_keys = prepare.prepare_foreign_keys(thd, &keys, old_fks, Some(&altered), fk_number)?;
    prepare.finish(thd)?;
    if !is_temporary {
        check_constraint_names(thd, &schema, &alter_info, &foreign_keys, old.id)?;
    }
    let mut new = table_definition(
        thd,
        &schema,
        &target,
        &create_info,
        &alter_info,
        &mut items,
        &keys,
        &foreign_keys,
        &*file,
        old_checks,
    )?;
    new.id = old.id;
    new.triggers.clone_from(&old.triggers);
    let altered = AlteredColumns {
        share: &share,
        create_list: &alter_info.create_list,
        old: &old,
    };
    // `Handlerton`: another engine has only keys that wait for a parent.
    let same_engine = hton.name() == old_hton.name();
    if hton.flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0 && !is_temporary {
        check_fk_children_after_parent_def_change(thd, table, &new, same_engine.then_some(&altered), None)?;
        if is_renamed {
            check_fk_children_after_parent_def_change(thd, &target, &new, None, Some(table))?;
        }
    }
    if flags.algo != Some(AlterTableAlgorithm::Copy) {
        // `fill_alter_inplace_info`
        let is_old = |name: &str| share.keys.iter().any(|k| same_ident(&k.name, name));
        let mut changed = alter_info.alter_index_visibility_list.iter();
        if let Some((name, _)) = changed.find(|(name, _)| !is_old(name)) {
            let args = [name.into(), (&table.table_name).into()];
            return Err(thd.my_error(ER_KEY_DOES_NOT_EXITS, &args));
        }
    }
    if let Some(own) = temporary {
        check_may_copy(thd, &flags)?;
        let path = temporary_path(thd);
        // An error names it so.
        new.name = temporary_name(thd);
        let mut made = create_temporary_table(thd, &target, &path, &create_info.info, &hton, new)?;
        let (Some(from), Some(to)) = (&mut own.table, &mut made.table) else {
            unreachable!("both are open")
        };
        let copied = copy_rows(thd, from, to, &alter_info, &target.table_name, false);
        let other = match copied {
            Ok(_) => std::mem::replace(own, made),
            Err(_) => made,
        };
        delete_temporary_table(thd, other);
        return copied.map(Some);
    }
    let asks_engine = hton.flags() & HTON_SUPPORTS_ATOMIC_DDL != 0 && hton.name() == old_hton.name()
        // shortcut: partitions of a table are not altered in place but for ADD, DROP and the like; the table is copied.
        && old.partitions.is_empty()
        && new.partitions.is_empty();
    if asks_engine {
        if create_info.uses(HA_CREATE_USED_ENGINE) {
            alter_info.flags |= ALTER_RECREATE;
        }
        // `is_inplace_alter_impossible`
        let impossible = alter_info.flags & (ALTER_ORDER | ALTER_KEYS_ONOFF) != 0
            || alter_info.flags & ENFORCE_CHECK_CONSTRAINT != 0
            || alter_info.create_list.iter().any(|c| gets_srid(c, &share));
        let how = alter_inplace(
            thd,
            &create_info,
            &alter_info,
            &flags,
            &share,
            &old,
            &mut new,
            impossible,
        )?;
        let mut copied = 0;
        if matches!(how, Algorithm::Copy) {
            fk_check_copy_alter_table(thd, table, &altered, &foreign_keys)?;
        }
        if !matches!(how, Algorithm::Inplace) {
            let in_place = matches!(how, Algorithm::Rebuild);
            copied = copy_table(
                thd,
                table,
                &target,
                &old,
                &share,
                &mut new,
                &create_info,
                &alter_info,
                in_place,
            )?;
            if in_place {
                copied = 0;
            }
        } else {
            alter_autoextend_size(thd, &create_info, &share, &new)?;
        }
        if matches!(how, Algorithm::Inplace) && is_renamed {
            return rename_altered(thd, table, &target, new, &schema, &altered);
        }
        store_altered(thd, table, &target, new, &altered)?;
        return Ok(Some(copied));
    }
    let copies = partitioning.moves_rows
        || flags.algo == Some(AlterTableAlgorithm::Copy)
        || alter_info.flags & (ALTER_RECREATE | ALTER_ORDER) != 0
        || create_info.uses(HA_CREATE_USED_ENGINE)
        || alter_info.flags & ENFORCE_CHECK_CONSTRAINT != 0
        || !is_description_only(&old, &new)
        || create_info.uses(HA_CREATE_USED_AUTO)
            && needs_copy_for_auto_increment(thd, &share, create_info.info.auto_increment_value)?;
    let copied = if copies {
        if !(of_partitions && flags.algo == Some(AlterTableAlgorithm::Inplace)) {
            check_may_copy(thd, &flags)?;
        }
        if no_lock {
            let is_copy = flags.algo == Some(AlterTableAlgorithm::Copy);
            // shortcut: InnoDB changes its partitioned tables in place where ours copies them; that is not refused.
            if is_copy || moves_partitions || hton.flags() & HTON_SUPPORTS_ATOMIC_DDL == 0 {
                let reason = is_copy.then_some(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_COPY);
                return Err(report_unsupported_error(thd, reason, "LOCK=NONE", "LOCK=SHARED"));
            }
        }
        fk_check_copy_alter_table(thd, table, &altered, &foreign_keys)?;
        let copied = copy_table(
            thd,
            table,
            &target,
            &old,
            &share,
            &mut new,
            &create_info,
            &alter_info,
            false,
        )?;
        if of_partitions { 0 } else { copied }
    } else {
        keep_engine_data(&old, &mut new);
        let (drop, create) = keep_partitions(&old, &mut new);
        let sets_number = create_info.uses(HA_CREATE_USED_AUTO) && !new.partitions.is_empty();
        if (sets_number || !(drop.is_empty() && create.is_empty()))
            && let Err(e) = hton.change_partitions(
                thd,
                &old_path,
                &share,
                &create_info.info,
                &*old,
                &mut new,
                &drop,
                &create,
            )
        {
            return Err(handler::Table::new(share).print_error(thd, e));
        }
        alter_autoextend_size(thd, &create_info, &share, &new)?;
        if is_renamed {
            return rename_altered(thd, table, &target, new, &schema, &altered);
        }
        0
    };
    store_altered(thd, table, &target, new, &altered)?;
    Ok(Some(copied))
}

/// `AUTOEXTEND_SIZE=` of the statement, for a table that stays where it is
fn alter_autoextend_size(
    thd: &mut Thd,
    create_info: &CreateInfo,
    share: &Arc<TableShare>,
    new: &Table,
) -> Result<(), Reported> {
    if !create_info.uses(HA_CREATE_USED_AUTOEXTEND_SIZE) {
        return Ok(());
    }
    let size = create_info.info.autoextend_size;
    create_info.hton().alter_autoextend_size(thd, new, size).or_else(|e| {
        thd.check_error()?;
        Err(handler::Table::new(share.clone()).print_error(thd, e))
    })
}

/// `adjust_fks_for_complex_alter_table`: the dictionary gets the new table, and the foreign keys of others follow it.
fn store_altered(
    thd: &mut Thd,
    table: &TableName,
    target: &TableName,
    mut new: Table,
    altered: &AlteredColumns,
) -> Result<(), Reported> {
    rename_parent(&mut new.foreign_keys, table, target);
    let new = Arc::new(new);
    DictionaryClient::update(thd, new.clone());
    let hton = table_storage_engine(thd, &new)?;
    if hton.flags() & HTON_SUPPORTS_FOREIGN_KEYS == 0 {
        return Ok(());
    }
    adjust_fk_children_after_parent_def_change(thd, table, &new, Some(altered))?;
    if !table.is(&target.db, &target.table_name) {
        adjust_fk_children_after_parent_rename(thd, table, target, &new.engine)?;
        adjust_fk_children_after_parent_def_change(thd, target, &new, None)?;
    }
    Ok(())
}

/// The table that has been changed where it is gets its new name.
fn rename_altered(
    thd: &mut Thd,
    table: &TableName,
    target: &TableName,
    new: Table,
    schema: &dd::Schema,
    altered: &AlteredColumns,
) -> Result<Option<u64>, Reported> {
    let under_old_name = Table {
        name: altered.old.name.clone(),
        schema_id: altered.old.schema_id,
        schema_ref: altered.old.schema_ref.clone(),
        ..new.clone()
    };
    store_altered(thd, table, table, under_old_name, altered)?;
    mysql_rename_table(thd, table, target, &new, schema, 0)?;
    Ok(Some(0))
}

/// A statement that asks for an algorithm without a copy of the table gets none with one.
fn check_may_copy(thd: &mut Thd, flags: &AlterFlags) -> Result<(), Reported> {
    let name = match flags.algo {
        Some(AlterTableAlgorithm::Instant) => "ALGORITHM=INSTANT",
        Some(AlterTableAlgorithm::Inplace) => "ALGORITHM=INPLACE",
        _ => return Ok(()),
    };
    let args = [name.into(), "ALGORITHM=COPY".into()];
    Err(thd.my_error(ER_ALTER_OPERATION_NOT_SUPPORTED, &args))
}

/// `get_viable_handlerton_for_alter`
fn choose_engine_for_alter(
    thd: &mut Thd,
    create_info: &mut CreateInfo,
    old: &Arc<dyn Handlerton>,
) -> Result<(), Reported> {
    let requested = create_info.info.db_type.clone().filter(|h| h.name() != old.name());
    let hton = requested.unwrap_or_else(|| old.clone());
    let is_disabled = ha_is_storage_engine_disabled(&*hton);
    let is_viable = !is_disabled && !(create_info.is_temporary() && hton.flags() & HTON_TEMPORARY_NOT_SUPPORTED != 0);
    create_info.info.db_type = Some(hton.clone());
    if is_viable || hton.name() == old.name() {
        return Ok(());
    }
    if thd.variables.sql_mode & MODE_NO_ENGINE_SUBSTITUTION == 0 {
        thd.push_warning(Severity::Warning, ER_UNKNOWN_STORAGE_ENGINE, &[hton.name().into()]);
        create_info.info.db_type = Some(old.clone());
        return Ok(());
    }
    Err(match is_disabled {
        true => thd.my_error(ER_DISABLED_STORAGE_ENGINE, &[hton.name().into()]),
        false => thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &[hton.name().into(), "TEMPORARY".into()]),
    })
}

/// What the engine has written into the old object stays, as its table does.
fn keep_engine_data(old: &Table, new: &mut Table) {
    let hidden = old.columns.iter().filter(|c| c.is_se_hidden()).cloned();
    let seen = old.columns.iter().filter(|c| !c.is_se_hidden());
    for (from, to) in seen.zip(&mut new.columns) {
        to.se_private_data.clone_from(&from.se_private_data);
    }
    new.columns.extend(hidden);
    // InnoDB's own index for the rows stands before the others.
    let mut given = std::mem::take(&mut new.indexes).into_iter();
    for from in &old.indexes {
        if from.hidden {
            new.indexes.push(from.clone());
            continue;
        }
        let Some(mut index) = given.next() else { break };
        index.ordinal_position = from.ordinal_position;
        index.se_private_data.clone_from(&from.se_private_data);
        index.tablespace_id = from.tablespace_id;
        index
            .elements
            .extend(from.elements.iter().filter(|e| e.hidden).cloned());
        new.indexes.push(index);
    }
    new.indexes.extend(given);
    new.se_private_id = old.se_private_id;
    new.se_private_data.clone_from(&old.se_private_data);
    new.tablespace_id = old.tablespace_id;
}

/// The new table counts on where the old one is, if that has a counter and loses it not. `open`: the table, if the session has it open.
fn keep_auto_increment(
    thd: &mut Thd,
    create_info: &mut CreateInfo,
    alter_info: &AlterInfo,
    share: &Arc<TableShare>,
    open: Option<&mut handler::Table>,
) -> Result<(), Reported> {
    let Some(column) = share
        .found_next_number_field
        .filter(|_| !create_info.uses(HA_CREATE_USED_AUTO))
    else {
        return Ok(());
    };
    let name = &share.fields[usize::from(column)].field_name;
    let mut drops = alter_info.drop_list.iter();
    if drops.any(|d| d.0 == DropType::Column && same_ident(&d.1, name)) {
        create_info.info.used_fields |= HA_CREATE_USED_AUTO;
        return Ok(());
    }
    let mut ask = |thd: &mut Thd, table: &mut handler::Table| {
        let told = table.info(thd, HA_STATUS_AUTO);
        create_info.info.auto_increment_value = table.file.stats().auto_increment_value;
        told.map_err(|e| table.print_error(thd, e))
    };
    if let Some(table) = open {
        return ask(thd, table);
    }
    let mut table = handler::Table::open(thd, share.clone(), 0)?;
    let told = ask(thd, &mut table);
    let _ = table.close();
    told
}

fn needs_copy_for_auto_increment(thd: &mut Thd, share: &Arc<TableShare>, value: u64) -> Result<bool, Reported> {
    let mut table = handler::Table::open(thd, share.clone(), 0)?;
    let told = table.info(thd, HA_STATUS_AUTO);
    let needs = table.file.needs_copy_for_auto_increment(value);
    let needs = told.map(|()| needs).map_err(|e| table.print_error(thd, e));
    let _ = table.close();
    needs
}

/// `Alter_table_ctx::tmp_name`
fn temporary_name(thd: &Thd) -> String {
    format!("{TMP_FILE_PREFIX}-{:x}_{:x}", std::process::id(), thd.shared.thread_id)
}

/// The copy algorithm: a new table under a name of the server's, the rows, then the exchange of the two.
#[allow(clippy::too_many_arguments)]
fn copy_table(
    thd: &mut Thd,
    table: &TableName,
    target: &TableName,
    old: &Arc<Table>,
    share: &Arc<TableShare>,
    new: &mut Table,
    create_info: &CreateInfo,
    alter_info: &AlterInfo,
    in_place: bool,
) -> Result<u64, Reported> {
    let hton = create_info.hton().clone();
    let tmp_name = temporary_name(thd);
    let tmp_path = build_table_filename(&target.db, &tmp_name, "", FN_IS_TMP);
    let final_name = std::mem::replace(&mut new.name, tmp_name.clone());
    new.hidden = TableHidden::HiddenDdl;
    let mut info = HaCreateInfo {
        options_checked: in_place,
        ..create_info.info.clone()
    };
    // `altered_is_file_per_table`: a table with a file of its own gets one again.
    let part = old.partitions.first();
    let leaf = part.map(|p| p.subpartitions.first().unwrap_or(p));
    let space = leaf.map_or(old.tablespace_id, |p| p.tablespace_id);
    if in_place && info.tablespace.is_none() && space.0 == dd::INVALID_OBJECT_ID {
        info.tablespace = Some("innodb_file_per_table".into());
    }
    ha_create_table(thd, &tmp_path, &target.db, &info, &hton, new)?;
    let whole = Arc::new(new.clone());
    let opened = open_table_def(thd, &whole, &open_as(&target.db, &tmp_name, &tmp_path), hton.clone());
    let copied = opened.and_then(|new_share| {
        let mut from = handler::Table::open(thd, share.clone(), 0)?;
        let mut new_share = set_base_columns(thd, new_share)?;
        fill_foreign_keys(thd, &mut new_share, Some(old))?;
        let mut to = handler::Table::open(thd, Arc::new(new_share), 0)?;
        open_generators(thd, &mut from)?;
        open_generators(thd, &mut to)?;
        let copied = copy_rows(thd, &mut from, &mut to, alter_info, &final_name, in_place);
        for table in [&mut from, &mut to] {
            let _ = table.close();
        }
        copied
    });
    let old_hton = table_storage_engine(thd, old)?;
    let old_path = build_table_filename(&table.db, &table.table_name, "", 0);
    let path = build_table_filename(&target.db, &target.table_name, "", 0);
    let backup_name = format!("{TMP_FILE_PREFIX}2-{:x}-{:x}", std::process::id(), thd.shared.thread_id);
    let backup_path = build_table_filename(&table.db, &backup_name, "", FN_IS_TMP);
    let mut backup = Table::clone(old);
    (backup.name, backup.hidden) = (backup_name.clone(), TableHidden::HiddenDdl);
    // The old table stays under a name of the server's until the new one has its name.
    let exchanged = copied.and_then(|copied| {
        rename_in_engine(thd, &old_hton, &old_path, &backup_path, old, &mut backup)?;
        Ok(copied)
    });
    let copied = match exchanged {
        Ok(copied) => copied,
        Err(reported) => {
            let _ = ha_delete_table(thd, &hton, &tmp_path, &target.db, &tmp_name, &whole, false);
            return Err(reported);
        }
    };
    let before = new.clone();
    (new.name, new.hidden) = (final_name, TableHidden::Visible);
    if let Err(reported) = rename_in_engine(thd, &hton, &tmp_path, &path, &before, new) {
        let _ = ha_delete_table(thd, &hton, &tmp_path, &target.db, &tmp_name, &whole, false);
        let _ = old_hton.rename_table(thd, &backup_path, &old_path, &backup, &mut Table::clone(old));
        return Err(reported);
    }
    let deleted = ha_delete_table(thd, &old_hton, &backup_path, &table.db, &backup_name, &backup, true);
    deleted.map_err(|e| cannot_drop(thd, e, &format!("{}.{backup_name}", table.db)))?;
    Ok(copied)
}

/// Locks both tables and copies the rows from one to the other.
fn copy_rows(
    thd: &mut Thd,
    from: &mut handler::Table,
    to: &mut handler::Table,
    alter_info: &AlterInfo,
    name: &str,
    in_place: bool,
) -> Result<u64, Reported> {
    let locked = lock_for_copy(thd, from, ExternalLock::Read);
    let locked = locked.and_then(|()| lock_for_copy(thd, to, ExternalLock::Write));
    let copied = locked.and_then(|()| copy_data_between_tables(thd, from, to, alter_info, name, in_place));
    // `mysql_trans_commit_alter_copy_data`: the rows are a transaction of their own.
    let end = if copied.is_ok() { ha_commit_low } else { ha_rollback_low };
    let ended = end(thd, false).and_then(|()| end(thd, true));
    for table in [from, to] {
        let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
    }
    close_fk_tables(thd);
    copied.and_then(|copied| ended.map(|()| copied))
}

/// `alter_table_manage_keys`, and the dictionary learns of it. An engine that always keeps its keys says so in a note.
fn alter_table_manage_keys(thd: &mut Thd, name: &TableName, old: &Table, enable: bool) -> Result<(), Reported> {
    let OpenedTable::Table(mut table) = open_table(thd, name, MdlType::SharedRead)? else {
        unreachable!("the dictionary has a table of this name");
    };
    let locked = lock_for_copy(thd, &mut table, ExternalLock::Write);
    let switched = locked.and_then(
        |()| match table.ha_switch_indexes(thd, KeySwitch::NonuniqSave, enable) {
            Err(HaError::WRONG_COMMAND) => {
                thd.push_warning(session::Severity::Note, ER_ILLEGAL_HA, &[(&name.table_name).into()]);
                Ok(false)
            }
            Err(e) => Err(table.print_error(thd, e)),
            Ok(()) => Ok(true),
        },
    );
    let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
    close_table(thd, table);
    // The next one opens it anew, as after every ALTER TABLE.
    crate::sql_base::tdc_remove_table(&name.db, &name.table_name);
    if switched? {
        let mut new = old.clone();
        new.options.set_bool("keys_disabled", !enable);
        DictionaryClient::update(thd, Arc::new(new));
    }
    Ok(())
}

/// A statement begins with the table, which all may read and nobody may change.
fn lock_for_copy(thd: &mut Thd, table: &mut handler::Table, lock: ExternalLock) -> Result<(), Reported> {
    let is_write = lock == ExternalLock::Write;
    let lock_type = if is_write {
        ThrLockType::Write
    } else {
        ThrLockType::ReadNoInsert
    };
    if let Some(data) = table.file.store_lock(thd, lock_type) {
        // The lock on the name keeps everybody else off: this one is not taken.
        data.lock_type = ThrLockType::Unlock;
    }
    table
        .ha_external_lock(thd, lock)
        .map_err(|e| table.print_lock_error(thd, e))
}

/// The rows of the table in the order of ALTER TABLE ... ORDER BY, which names columns only: their positions.
/// shortcut: the keys and positions stand in memory, `filesort` with its temporary files once a table is too large for that.
fn sorted_positions(
    thd: &mut Thd,
    from: &mut handler::Table,
    order: &parser::PtOrderList,
) -> Result<Vec<Vec<u8>>, Reported> {
    let share = from.share.clone();
    let mut columns = Vec::new();
    for by in &order.value {
        let (db, table, name) = match &by.item.kind {
            PtExprKind::SimpleIdentQ { db, table, field } => (db.as_ref(), Some(table), field),
            PtExprKind::SimpleIdentIdent { ident } | PtExprKind::SimpleIdentNospvarIdent { ident } => {
                (None, None, ident)
            }
            _ => unreachable!("the grammar takes names of columns alone"),
        };
        let is_it = db.is_none_or(|db| same_table_name(db, share.db.as_bytes()))
            && table.is_none_or(|table| same_table_name(table, share.table_name.as_bytes()));
        let field = utf8(name);
        let Some(place) = (share.fields.iter())
            .position(|f| same_ident(&f.field_name, &field))
            .filter(|_| is_it)
        else {
            let parts: Vec<_> = [db, table, Some(name)].into_iter().flatten().map(|p| utf8(p)).collect();
            let name = parts.join(".");
            let args = [(&name).into(), "order clause".into()];
            return Err(thd.my_error(ER_BAD_FIELD_ERROR, &args));
        };
        columns.push((place, by.direction == parser::EnumOrder::Desc));
    }
    let max_sort_length = thd.variables.max_sort_length as usize;
    let lengths: Vec<usize> = (columns.iter())
        .map(|&(place, _)| {
            let field = &share.fields[place];
            let is_text = matches!(field.real_type(), FieldType::String | FieldType::Varchar) || field.is_blob();
            match is_text {
                true => max_sort_length.min(field.charset.strnxfrmlen(field.field_length as usize)),
                false if field.real_type() == FieldType::Json => max_sort_length,
                false => field.pack_length() as usize,
            }
        })
        .collect();
    if let Err(e) = from.ha_rnd_init(thd, true) {
        return Err(from.print_error(thd, e));
    }
    let mut rows: Vec<(Vec<Option<Box<[u8]>>>, Vec<u8>)> = Vec::new();
    let mut buffer = vec![0; lengths.iter().copied().max().unwrap_or(0)];
    let read = loop {
        if let Err(killed) = thd.check_killed() {
            break Err(killed);
        }
        match from.ha_rnd_next(thd) {
            Ok(()) => {}
            Err(HaError::RECORD_DELETED) => continue,
            Err(HaError::END_OF_FILE) => break Ok(()),
            Err(e) => break Err(from.print_error(thd, e)),
        }
        let row = &from.record[0];
        let keys = (columns.iter().zip(&lengths)).map(|(&(place, _), &length)| {
            let field = &share.fields[place];
            let to = &mut buffer[..length];
            let key = |to: &mut [u8]| {
                let n = field.make_sort_key(thd.variables.sql_mode, row, to, None);
                to[..n].into()
            };
            (!field.is_null(row)).then(|| key(to))
        });
        let keys = keys.collect();
        from.position();
        rows.push((keys, from.position.clone()));
    };
    let _ = from.ha_rnd_end();
    read?;
    rows.sort_by(|(a, _), (b, _)| {
        let by_column = (a.iter().zip(b).zip(&columns)).map(|((a, b), &(_, reverse))| match reverse {
            true => b.cmp(a),
            false => a.cmp(b),
        });
        by_column.fold(std::cmp::Ordering::Equal, std::cmp::Ordering::then)
    });
    Ok(rows.into_iter().map(|(_, position)| position).collect())
}

/// `copy_data_between_tables`. `in_place`: as the engine would do it, which takes no NULL for a column that is NOT NULL now.
fn copy_data_between_tables(
    thd: &mut Thd,
    from: &mut handler::Table,
    to: &mut handler::Table,
    alter_info: &AlterInfo,
    name: &str,
    in_place: bool,
) -> Result<u64, Reported> {
    let columns: Vec<(usize, Option<u16>)> = alter_info
        .create_list
        .iter()
        .enumerate()
        .filter(|(_, c)| c.gcol_info.is_none())
        .map(|(i, c)| (i, c.field))
        .collect();
    let new_columns = alter_info.create_list.iter().enumerate();
    let with_expression = new_columns.filter(|(_, c)| c.field.is_none() && c.default_val_expr.is_some());
    let new_defaults: Vec<u16> = with_expression.map(|(i, _)| i as u16).collect();
    let failed = |thd: &mut Thd, table: &mut handler::Table, e| Err(table.print_error(thd, e));
    thd.enter_stage(stage_copy_to_tmp_table);
    from.use_all_columns();
    let sorted = match &alter_info.order {
        Some(_) if to.share.has_primary_key() && to.file.primary_key_is_clustered() => {
            let text = format!(
                "ORDER BY ignored as there is a user-defined clustered index in the table '{}'",
                from.share.table_name
            );
            thd.push_warning_text(Severity::Warning, ER_UNKNOWN_ERROR, text.into_bytes());
            None
        }
        Some(order) => Some(sorted_positions(thd, from, order)?),
        None => None,
    };
    to.use_all_columns();
    let (mode, check) = (thd.variables.sql_mode, thd.check_for_truncated_fields);
    // A row keeps the 0 that it has in an AUTO_INCREMENT column.
    let numbered = to.share.found_next_number_field;
    let old_number = columns
        .iter()
        .find(|(i, _)| numbered == Some(*i as u16))
        .and_then(|c| c.1);
    if old_number.is_some() && old_number == from.share.found_next_number_field {
        thd.variables.sql_mode |= MODE_NO_AUTO_VALUE_ON_ZERO;
    }
    thd.check_for_truncated_fields = CheckFields::Warn;
    to.next_number_field = numbered;
    let copies: Vec<(usize, u16, CopyField)> = columns
        .iter()
        .filter_map(|&(i, old)| {
            let (field, old) = (&to.share.fields[i], old?);
            let from_field = &from.share.fields[usize::from(old)];
            let is_number = numbered == Some(i as u16);
            Some((
                i,
                old,
                CopyField::new(thd, field, from_field, from_field.is_nullable(), false, is_number),
            ))
        })
        .collect();
    from.info(thd, HA_STATUS_VARIABLE | HA_STATUS_NO_LOCK)
        .map_err(|e| from.print_error(thd, e))?;
    to.ha_start_bulk_insert(from.file.stats().records);
    let mut copied = 0;
    let mut run = |thd: &mut Thd| -> Result<(), Reported> {
        if let Err(e) = from.ha_rnd_init(thd, true) {
            return failed(thd, from, e);
        }
        let mut sorted = sorted.as_ref().map(|positions| positions.iter());
        loop {
            thd.check_killed()?;
            let read = match &mut sorted {
                None => from.ha_rnd_next(thd),
                Some(positions) => match positions.next() {
                    Some(position) => from.ha_rnd_pos(thd, 0, position),
                    None => break,
                },
            };
            match read {
                Ok(()) => {}
                Err(HaError::RECORD_DELETED) => continue,
                Err(HaError::END_OF_FILE) => break,
                Err(e) => return failed(thd, from, e),
            }
            let share = to.share.clone();
            to.record[0].copy_from(&share.default_values);
            to.autoinc_field_has_explicit_non_null_value.set(old_number.is_some());
            for (i, old, copy) in &copies {
                let from_field = &from.share.fields[usize::from(*old)];
                if in_place && !share.fields[*i].is_nullable() && from_field.is_null(&from.record[0]) {
                    return Err(thd.my_error(ER_INVALID_USE_OF_NULL, &[]));
                }
                let explicit = Some(&to.autoinc_field_has_explicit_non_null_value);
                let field = &share.fields[*i];
                copy.copy(
                    thd,
                    field,
                    &mut to.record[0],
                    from_field,
                    &from.record[0],
                    false,
                    explicit,
                );
            }
            thd.check_error()?;
            for &column in &new_defaults {
                store_default(thd, to, column)?;
            }
            update_generated_write_fields(thd, to, None)?;
            check_constraints(thd, to, false)?;
            check_all_parent_fk_ref(thd, to, FkDmlType::Insert)?;
            thd.check_error()?;
            if let Err(e) = to.ha_write_row(thd) {
                if e == HaError::NO_PARTITION_FOUND && alter_info.drops_lost_rows {
                    continue;
                }
                if e == HaError::FOUND_DUPP_KEY
                    && let Some(key) = to.get_dup_key(thd, e)
                    && let Some(key) = share.keys.get(key as usize)
                {
                    return Err(to.print_keydup_error(thd, Some(key), Some(name)));
                }
                return failed(thd, to, e);
            }
            copied += 1;
            thd.da().current_row_for_condition += 1;
        }
        Ok(())
    };
    let mut done = run(thd);
    let _ = from.ha_rnd_end();
    if let Err(e) = to.ha_end_bulk_insert(thd)
        && done.is_ok()
    {
        done = failed(thd, to, e);
    }
    (thd.variables.sql_mode, thd.check_for_truncated_fields) = (mode, check);
    done.map(|()| copied)
}

/// `is_alter_geometry_column_valid`: the geometries in a spatial index are all of one reference system.
fn check_altered_geometry_columns(thd: &mut Thd, columns: &[CreateField], share: &TableShare) -> Result<(), Reported> {
    for column in columns
        .iter()
        .filter(|c| c.change.is_some() && c.sql_type == FieldType::Geometry)
    {
        let Some(field) = column.field.map(|i| &share.fields[usize::from(i)]) else {
            continue;
        };
        let begins = |k: &Key| k.flags & HA_SPATIAL != 0 && k.key_part[0].field_index == field.field_index;
        if matches!(field.kind, FieldKind::Geometry { srid, .. } if srid != column.srid)
            && share.keys.iter().any(begins)
        {
            return Err(thd.my_error(ER_CANNOT_ALTER_SRID_DUE_TO_INDEX, &[(&field.field_name).into()]));
        }
    }
    Ok(())
}

/// Every geometry of the column has to be looked at.
fn gets_srid(column: &CreateField, share: &TableShare) -> bool {
    let old = column.field.map(|i| &share.fields[usize::from(i)].kind);
    matches!(old, Some(FieldKind::Geometry { srid, .. }) if column.srid.is_some() && *srid != column.srid)
}
