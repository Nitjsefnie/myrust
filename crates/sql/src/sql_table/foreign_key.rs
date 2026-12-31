// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (prepare_foreign_key and what it calls, adjust_fk_children_after_parent_def_change),
// sql/key_spec.cc (Foreign_key_spec), storage/innobase/handler/ha_innodb.cc (innodb_check_fk_column_compat).

//! The foreign keys of a new table. InnoDB alone has them, so its rules stand here as they are: `foreign_keys_flags` is
//! `HTON_FKS_WITH_PREFIX_PARENT_KEYS | HTON_FKS_NEED_DIFFERENT_PARENT_AND_SUPPORTING_KEYS | HTON_FKS_WITH_EXTENDED_PARENT_KEYS`.

use super::prepare::{Prepare, check_column_name};
use crate::handler::table_storage_engine;
use crate::sql_alter::*;
use crate::table::{TableName, same_ident};
use dd::bootstrapper::MYSQL_SCHEMA_NAME;
use dd::dd_table::{ForeignKeySpec, get_new_field_type};
use dd::{Column, DictionaryClient, EnumColumnTypes, EnumIndexType, EnumMatchOption, EnumRule, Index, Table};
use errors::*;
use handler::*;
use parser::{FkMatchOpt, FkOption, KeyType};
use session::charset::CollationId;
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{GLOBAL, Reported, Severity, Thd};
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_bin};

/// `hton->fk_name_suffix` of InnoDB.
const FK_NAME_SUFFIX: &str = "_ibfk_";

/// `Ha_fk_column_type`
struct FkColumnType {
    kind: EnumColumnTypes,
    charset: &'static CharsetInfo,
    length: u32,
    is_unsigned: bool,
}

/// The main type of a column in InnoDB, as far as two of them are compared.
#[derive(PartialEq, Eq)]
enum MainType {
    /// `DATA_INT`, by its bytes and its sign.
    Int(u32, bool),
    BinaryString,
    Text(&'static str),
    Other(EnumColumnTypes),
}

impl FkColumnType {
    fn of_create_field(field: &CreateField) -> FkColumnType {
        FkColumnType {
            kind: get_new_field_type(field.sql_type),
            charset: field.charset,
            length: field.pack_length(false) as u32,
            is_unsigned: field.is_unsigned,
        }
    }

    fn of_column(thd: &mut Thd, table: &Table, column: &Column) -> Result<FkColumnType, Reported> {
        let id = u16::try_from(column.collation_id).ok();
        let Some(charset) = id.and_then(|id| CollationId(id).get()) else {
            let text = format!(
                "invalid collation id {} for table {}, column {}",
                column.collation_id, table.name, column.name
            );
            return Err(thd.my_message(ER_UNKNOWN_COLLATION, text.into_bytes()));
        };
        let length = calc_pack_length_dd(
            dd::dd_table_share::dd_get_old_field_type(column.type_),
            column.char_length as u32,
            column.elements.len(),
            column.options.get_bool("treat_bit_as_char").unwrap_or(false),
            column.numeric_scale,
            column.is_unsigned,
        );
        Ok(FkColumnType {
            kind: column.type_,
            charset,
            length,
            is_unsigned: column.is_unsigned,
        })
    }

    /// `get_innobase_type_from_mysql_dd_type`
    fn main_type(&self) -> MainType {
        use EnumColumnTypes as T;
        match self.kind {
            T::Enum | T::Set | T::Year => MainType::Int(self.length, true),
            T::Tiny | T::Short | T::Int24 | T::Long | T::Longlong => MainType::Int(self.length, self.is_unsigned),
            T::Newdate => MainType::Int(3, true),
            T::Bit | T::Newdecimal | T::Time2 | T::Datetime2 | T::Timestamp2 => MainType::BinaryString,
            T::Geometry | T::Json | T::Vector => MainType::Other(self.kind),
            T::Varchar | T::String | T::VarString | T::Blob | T::TinyBlob | T::MediumBlob | T::LongBlob => {
                if self.charset == my_charset_bin {
                    MainType::BinaryString
                } else {
                    MainType::Text(self.charset.m_coll_name)
                }
            }
            kind => MainType::Other(kind),
        }
    }

    /// `innodb_check_fk_column_compat`
    fn is_compatible(&self, parent: &FkColumnType) -> bool {
        self.main_type() == parent.main_type()
    }
}

/// `to_fk_option` and its like, the other way.
fn rule(option: FkOption) -> EnumRule {
    match option {
        FkOption::Undef | FkOption::NoAction => EnumRule::NoAction,
        FkOption::Restrict => EnumRule::Restrict,
        FkOption::Cascade => EnumRule::Cascade,
        FkOption::SetNull => EnumRule::SetNull,
        FkOption::Default => EnumRule::SetDefault,
    }
}

/// Whether the first columns of a key, then those of the primary key behind it, are these, and nothing but them (`exact`).
fn is_prefix_match(columns: &[&str], key: &[&str], exact: bool) -> bool {
    let same = columns.iter().zip(key).all(|(a, b)| same_ident(a, b));
    same && columns.len() <= key.len() && (!exact || columns.len() == key.len())
}

/// The columns of a key, up to the first of which it has only a prefix, and whether that ended it.
fn whole_columns<'a>(columns: &'a [CreateField], key: &Key) -> (Vec<&'a str>, bool) {
    let whole = key
        .key_part
        .iter()
        .take_while(|p| p.key_part_flag & HA_PART_KEY_SEG == 0);
    let names: Vec<&str> = whole
        .map(|p| columns[usize::from(p.field_index)].field_name.as_str())
        .collect();
    let ended = names.len() < key.key_part.len();
    (names, ended)
}

/// `report_fk_index_error`
fn report_fk_index_error(thd: &mut Thd, fk_name: &str, table_name: &str) -> Reported {
    let code = if thd.variables.restrict_fk_on_non_standard_key {
        ER_FK_NO_UNIQUE_INDEX_PARENT
    } else {
        ER_FK_NO_INDEX_PARENT
    };
    thd.my_error(code, &[fk_name.into(), table_name.into()])
}

/// `warn_fk_on_non_standard_key`
fn warn_fk_on_non_standard_key(thd: &mut Thd, name: &str) {
    thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_NON_STANDARD_KEY, &[name.into()]);
}

/// A key of the parent as a foreign key looks at it.
struct ParentKey<'a> {
    name: &'a str,
    is_unique: bool,
    columns: Vec<&'a str>,
    /// A column of which it has a prefix stands behind them.
    ended: bool,
    /// The columns of the primary key, which InnoDB adds.
    hidden: &'a [&'a str],
}

/// `find_fk_parent_key`: the name of a unique key; empty if the key found is not unique. `label` is what a warning names.
fn find_parent_key(
    thd: &mut Thd,
    keys: &[ParentKey],
    columns: &[&str],
    label: impl Fn(&ParentKey) -> String,
) -> Option<String> {
    for key in keys {
        let is_standard = key.is_unique && !key.ended && {
            // In any order, as `fk_is_key_exact_match_order` of a table that is made asks for the same place only.
            is_prefix_match(columns, &key.columns, true)
        };
        if thd.variables.restrict_fk_on_non_standard_key {
            if is_standard {
                return Some(key.name.into());
            }
            continue;
        }
        let mut all = key.columns.clone();
        if !key.ended {
            let more = key
                .hidden
                .iter()
                .filter(|h| !key.columns.iter().any(|c| same_ident(c, h)));
            all.extend(more);
        }
        if is_prefix_match(columns, &all, false) {
            if !is_standard {
                warn_fk_on_non_standard_key(thd, &label(key));
            }
            return Some(if key.is_unique { key.name.into() } else { String::new() });
        }
    }
    None
}

/// The keys of a stored table that a foreign key can refer to, by the rules of `find_fk_parent_key`; each with the columns.
fn stored_keys(table: &Table) -> Vec<(&Index, Vec<&str>, bool)> {
    let usable = |i: &&Index| !i.hidden && !matches!(i.type_, EnumIndexType::Fulltext | EnumIndexType::Spatial);
    let columns = |index: &'_ Index| {
        let mut names = Vec::new();
        for element in index.elements.iter().filter(|e| !e.hidden) {
            let column = &table.columns[element.column_opx as usize];
            if is_prefix_element(column, element.length) {
                return (names, true);
            }
            names.push(column.name.as_str());
        }
        (names, false)
    };
    table
        .indexes
        .iter()
        .filter(usable)
        .map(|index| {
            let (names, ended) = columns(index);
            (index, names, ended)
        })
        .collect()
}

/// `Index_element_impl::is_prefix`
pub(super) fn is_prefix_element(column: &Column, length: u32) -> bool {
    use EnumColumnTypes as T;
    let text = matches!(column.type_, T::Varchar | T::String | T::VarString);
    let blob = matches!(column.type_, T::TinyBlob | T::Blob | T::MediumBlob | T::LongBlob);
    blob || text && u64::from(length) != column.char_length
}

impl Prepare<'_> {
    /// `prepare_foreign_key`: one `KEYTYPE_FOREIGN` after another. `find_parent_keys` is `false` for a table that is not in
    /// its place yet.
    pub fn prepare_foreign_keys(
        &mut self,
        thd: &mut Thd,
        keys: &[Key],
        existing: Vec<ForeignKeySpec>,
        mut max_generated_number: u32,
        find_parent_keys: bool,
    ) -> Result<Vec<ForeignKeySpec>, Reported> {
        let supported = self.create_info.hton().flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0;
        let mut all = existing;
        for i in 0..self.alter_info.key_list.len() {
            let spec = self.alter_info.key_list[i].clone();
            let Some(fk) = &spec.foreign else {
                continue;
            };
            let made = self.prepare_foreign_key(
                thd,
                &spec,
                fk,
                keys,
                &all,
                supported,
                &mut max_generated_number,
                find_parent_keys,
            )?;
            all.extend(made);
        }
        Ok(all)
    }

    /// `Foreign_key_spec::validate`
    fn validate_foreign_key(
        &self,
        thd: &mut Thd,
        spec: &KeySpec,
        fk: &ForeignKeyInfo,
        ref_columns: &[String],
    ) -> Result<(), Reported> {
        if fk.ref_db == MYSQL_SCHEMA_NAME && !thd.is_bootstrap_system_thread() {
            // Its tables are the server's own; the dictionary's cannot be named at all.
            let table = DictionaryClient::acquire_table(thd, &fk.ref_db, &fk.ref_table)?;
            if table.is_some_and(|t| t.hidden == dd::TableHidden::HiddenSystem) {
                let args = ["system table".into(), (&fk.ref_db).into(), (&fk.ref_table).into()];
                return Err(thd.my_error(ER_NO_SYSTEM_TABLE_ACCESS, &args));
            }
        }
        if ref_columns.len() != spec.columns.len() {
            let name = spec.name.as_deref().unwrap_or("foreign key without name");
            let why = errors::text_in(ER_KEY_REF_DO_NOT_MATCH_TABLE_REF, thd.message_language);
            return Err(thd.my_error(ER_WRONG_FK_DEF, &[name.into(), why.into()]));
        }
        for column in &spec.columns {
            if column.prefix_length > 0 {
                return Err(thd.my_error(ER_CANNOT_ADD_FOREIGN, &[self.table_name.into()]));
            }
            let mut columns = self.alter_info.create_list.iter();
            let Some(field) = columns.find(|f| same_ident(&f.field_name, &column.field_name)) else {
                return Err(thd.my_error(ER_KEY_COLUMN_DOES_NOT_EXITS, &[(&column.field_name).into()]));
            };
            if field.gcol_info.is_none() {
                continue;
            }
            for (is, what) in [
                (fk.delete_opt == FkOption::SetNull, "ON DELETE SET NULL"),
                (fk.update_opt == FkOption::SetNull, "ON UPDATE SET NULL"),
                (fk.update_opt == FkOption::Cascade, "ON UPDATE CASCADE"),
            ] {
                if is {
                    return Err(thd.my_error(ER_WRONG_FK_OPTION_FOR_GENERATED_COLUMN, &[what.into()]));
                }
            }
        }
        if let Some(name) = ref_columns.iter().find(|name| check_column_name(name)) {
            return Err(thd.my_error(ER_WRONG_COLUMN_NAME, &[name.into()]));
        }
        Ok(())
    }

    /// `set_ref_columns_for_implicit_pk`: without a list the primary key of the parent.
    fn implicit_ref_columns(&self, thd: &mut Thd, fk: &ForeignKeyInfo, is_self: bool) -> Result<Vec<String>, Reported> {
        if is_self {
            let mut keys = self.alter_info.key_list.iter();
            let primary = keys.find(|k| !k.is_foreign() && k.key_type == KeyType::Primary);
            let names = primary.map(|k| k.columns.iter().map(|c| c.field_name.clone()).collect());
            return Ok(names.unwrap_or_default());
        }
        if thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS != 0 {
            return Ok(Vec::new());
        }
        let parent = DictionaryClient::acquire_table(thd, &fk.ref_db, &fk.ref_table)?;
        Ok(parent.map_or_else(Vec::new, |table| {
            let primary = table.indexes.iter().find(|i| i.type_ == EnumIndexType::Primary);
            let elements = primary.into_iter().flat_map(|i| &i.elements).filter(|e| !e.hidden);
            elements
                .map(|e| table.columns[e.column_opx as usize].name.clone())
                .collect()
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_foreign_key(
        &mut self,
        thd: &mut Thd,
        spec: &KeySpec,
        fk: &ForeignKeyInfo,
        keys: &[Key],
        others: &[ForeignKeySpec],
        supported: bool,
        max_generated_number: &mut u32,
        find_parent_keys: bool,
    ) -> Result<Option<ForeignKeySpec>, Reported> {
        if self.create_info.is_temporary() {
            return Err(thd.my_error(ER_CANNOT_ADD_FOREIGN, &[self.table_name.into()]));
        }
        let me = TableName {
            db: self.db.into(),
            table_name: self.table_name.into(),
        };
        let is_self = me.is(&fk.ref_db, &fk.ref_table);
        let mut ref_columns = fk.ref_columns.clone();
        if ref_columns.is_empty() {
            ref_columns = self.implicit_ref_columns(thd, fk, is_self)?;
        }
        self.validate_foreign_key(thd, spec, fk, &ref_columns)?;
        if !supported {
            return Ok(None);
        }
        let name = match &spec.name {
            Some(name) => name.clone(),
            None => {
                *max_generated_number += 1;
                let name = format!("{}{FK_NAME_SUFFIX}{max_generated_number}", self.table_name);
                check_ident_length(thd, &name)?;
                name
            }
        };
        if others.iter().any(|other| same_ident(&other.name, &name)) {
            return Err(thd.my_error(ER_FK_DUP_NAME, &[(&name).into()]));
        }
        let as_written = GLOBAL.lower_case_table_names.get() == 2;
        let (ref_db, ref_table) = if as_written {
            (fk.orig_ref_db.clone(), fk.orig_ref_table.clone())
        } else {
            (fk.ref_db.clone(), fk.ref_table.clone())
        };
        let changes = |o: FkOption| matches!(o, FkOption::SetNull | FkOption::Default);
        let writes = changes(fk.delete_opt) || changes(fk.update_opt) || fk.update_opt == FkOption::Cascade;
        let mut referencing = Vec::with_capacity(spec.columns.len());
        for column in &spec.columns {
            let mut columns = self.alter_info.create_list.iter();
            let field = columns.find(|f| same_ident(&f.field_name, &column.field_name));
            let field = field.expect("`validate` has seen it");
            if field.is_virtual_gcol() {
                let args = [(&name).into(), (&column.field_name).into()];
                return Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args));
            }
            let sets_null = fk.delete_opt == FkOption::SetNull || fk.update_opt == FkOption::SetNull;
            if sets_null && field.flags & NOT_NULL_FLAG != 0 {
                let args = [(&column.field_name).into(), (&name).into()];
                return Err(thd.my_error(ER_FK_COLUMN_NOT_NULL, &args));
            }
            if writes {
                let reads = |check: &&CheckConstraintSpec| {
                    let columns = self.items.columns(check.check_expr);
                    columns.iter().any(|c| same_ident(c, &field.field_name))
                };
                if let Some(check) = self.alter_info.check_constraint_spec_list.iter().find(reads) {
                    let args = [(&field.field_name).into(), (&check.name).into(), (&name).into()];
                    return Err(thd.my_error(ER_CHECK_CONSTRAINT_CLAUSE_USING_FK_REFER_ACTION_COLUMN, &args));
                }
            }
            referencing.push(field.clone());
        }
        let mut made = ForeignKeySpec {
            name,
            unique_index_name: String::new(),
            match_opt: match fk.match_opt {
                FkMatchOpt::Full => EnumMatchOption::Full,
                FkMatchOpt::Partial => EnumMatchOption::Partial,
                FkMatchOpt::Undef | FkMatchOpt::Simple => EnumMatchOption::None,
            },
            update_opt: rule(fk.update_opt),
            delete_opt: rule(fk.delete_opt),
            ref_db,
            ref_table,
            columns: spec
                .columns
                .iter()
                .map(|c| c.field_name.clone())
                .zip(ref_columns)
                .collect(),
        };
        if find_parent_keys {
            self.find_keys(thd, &mut made, &referencing, keys, is_self)?;
        }
        Ok(Some(made))
    }

    /// The key of the child that serves for the foreign key, and that of the parent which it refers to.
    fn find_keys(
        &self,
        thd: &mut Thd,
        fk: &mut ForeignKeySpec,
        referencing: &[CreateField],
        keys: &[Key],
        is_self: bool,
    ) -> Result<(), Reported> {
        let columns = &self.alter_info.create_list;
        let own: Vec<&str> = fk.columns.iter().map(|c| c.0.as_str()).collect();
        let usable = |k: &&Key| k.flags & (HA_FULLTEXT | HA_SPATIAL) == 0;
        let serves = |k: &&Key| {
            // `HTON_FKS_WITH_SUPPORTING_HASH_KEYS` is not InnoDB's.
            k.algorithm != KeyAlgorithm::Hash && is_prefix_match(&own, &whole_columns(columns, k).0, false)
        };
        let Some(supporting) = keys.iter().filter(usable).position(|k| serves(&k)) else {
            let args = [(&fk.name).into(), self.table_name.into()];
            return Err(thd.my_error(ER_FK_NO_INDEX_CHILD, &args));
        };
        let incompatible = |thd: &mut Thd, i: usize, fk: &ForeignKeySpec| {
            let args = [(&fk.columns[i].0).into(), (&fk.columns[i].1).into(), (&fk.name).into()];
            Err(thd.my_error(ER_FK_INCOMPATIBLE_COLUMNS, &args))
        };
        let no_column = |thd: &mut Thd, i: usize, fk: &ForeignKeySpec| {
            let args = [(&fk.columns[i].1).into(), (&fk.name).into(), (&fk.ref_table).into()];
            Err(thd.my_error(ER_FK_NO_COLUMN_PARENT, &args))
        };
        let is_virtual = |thd: &mut Thd, i: usize, fk: &ForeignKeySpec| {
            let args = [(&fk.name).into(), (&fk.columns[i].1).into()];
            Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args))
        };
        if is_self {
            for i in 0..fk.columns.len() {
                let Some(field) = columns.iter().find(|f| same_ident(&f.field_name, &fk.columns[i].1)) else {
                    return no_column(thd, i, fk);
                };
                if field.is_virtual_gcol() {
                    return is_virtual(thd, i, fk);
                }
                let (child, parent) = (
                    FkColumnType::of_create_field(&referencing[i]),
                    FkColumnType::of_create_field(field),
                );
                if !child.is_compatible(&parent) {
                    return incompatible(thd, i, fk);
                }
                fk.columns[i].1.clone_from(&field.field_name);
            }
            let first = keys.first();
            let is_clustered = |k: &&Key| {
                k.flags & HA_NOSAME != 0
                    && k.flags & (HA_NULL_PART_KEY | HA_KEY_HAS_PART_KEY_SEG | HA_VIRTUAL_GEN_KEY) == 0
            };
            let hidden = first
                .filter(is_clustered)
                .map(|k| whole_columns(columns, k).0)
                .unwrap_or_default();
            let supporting = keys.iter().filter(usable).nth(supporting).map(|k| k.name.as_str());
            let others = keys
                .iter()
                .filter(usable)
                .filter(|k| Some(k.name.as_str()) != supporting);
            let parents: Vec<ParentKey> = others
                .map(|k| {
                    let (names, ended) = whole_columns(columns, k);
                    ParentKey {
                        name: &k.name,
                        is_unique: k.flags & HA_NOSAME != 0,
                        columns: names,
                        ended,
                        hidden: &hidden,
                    }
                })
                .collect();
            let wanted: Vec<&str> = fk.columns.iter().map(|c| c.1.as_str()).collect();
            match find_parent_key(thd, &parents, &wanted, |k| k.name.into()) {
                Some(name) => fk.unique_index_name = name,
                None => return Err(report_fk_index_error(thd, &fk.name, &fk.ref_table)),
            }
            return Ok(());
        }
        let parent = DictionaryClient::acquire_table(thd, &fk.ref_db, &fk.ref_table)?;
        let parent = match parent {
            Some(parent) => {
                let hton = table_storage_engine(thd, &parent)?;
                (hton.name() == self.create_info.hton().name()).then_some(parent)
            }
            None => None,
        };
        let Some(parent) = parent else {
            if thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS == 0 {
                return Err(thd.my_error(ER_FK_CANNOT_OPEN_PARENT, &[(&fk.ref_table).into()]));
            }
            return Ok(());
        };
        if parent.partition_type != dd::EnumPartitionType::None {
            return Err(thd.my_error(ER_FOREIGN_KEY_ON_PARTITIONED, &[]));
        }
        for i in 0..fk.columns.len() {
            let Some(column) = parent.get_column(&fk.columns[i].1) else {
                return no_column(thd, i, fk);
            };
            if column.is_virtual {
                return is_virtual(thd, i, fk);
            }
            let child = FkColumnType::of_create_field(&referencing[i]);
            if !child.is_compatible(&FkColumnType::of_column(thd, &parent, column)?) {
                return incompatible(thd, i, fk);
            }
            fk.columns[i].1.clone_from(&column.name);
        }
        prepare_fk_parent_key(thd, &parent, fk)
    }
}

/// `prepare_fk_parent_key`: the key of a stored parent.
pub(super) fn prepare_fk_parent_key(thd: &mut Thd, parent: &Table, fk: &mut ForeignKeySpec) -> Result<(), Reported> {
    let wanted: Vec<&str> = fk.columns.iter().map(|c| c.1.as_str()).collect();
    match find_stored_parent_key(thd, parent, &wanted, &fk.name) {
        Some(name) => fk.unique_index_name = name,
        None => return Err(report_fk_index_error(thd, &fk.name, &fk.ref_table)),
    }
    Ok(())
}

fn find_stored_parent_key(thd: &mut Thd, parent: &Table, wanted: &[&str], fk_name: &str) -> Option<String> {
    let keys = stored_keys(parent);
    let is_unique = |i: &Index| matches!(i.type_, EnumIndexType::Primary | EnumIndexType::Unique);
    let first = parent
        .indexes
        .iter()
        .find(|i| !i.hidden)
        .filter(|i| i.type_ == EnumIndexType::Primary);
    let hidden = first.and_then(|f| keys.iter().find(|k| k.0.name == f.name));
    let hidden = hidden.map(|k| k.1.clone()).unwrap_or_default();
    let parents: Vec<ParentKey> = keys
        .iter()
        .map(|(index, columns, ended)| ParentKey {
            name: &index.name,
            is_unique: is_unique(index),
            columns: columns.clone(),
            ended: *ended,
            hidden: &hidden,
        })
        .collect();
    find_parent_key(thd, &parents, wanted, |_| fk_name.into())
}

/// `adjust_fk_children_after_parent_def_change`: the foreign keys of other tables that wait for this one find it.
pub(super) fn adjust_fk_children_after_parent_def_change(thd: &mut Thd, table: &TableName) -> Result<(), Reported> {
    let parent = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)?;
    let Some(parent) = parent else {
        return Ok(());
    };
    for waiting in DictionaryClient::fetch_foreign_key_parents(thd, &table.db, &table.table_name)? {
        if table.is(&waiting.child_schema_name, &waiting.child_table_name) {
            continue;
        }
        let child = DictionaryClient::acquire_table(thd, &waiting.child_schema_name, &waiting.child_table_name)?;
        let Some(child) = child else {
            continue;
        };
        let mut child = Table::clone(&child);
        child.sort_constraints();
        for i in 0..child.foreign_keys.len() {
            let fk = &child.foreign_keys[i];
            if !table.is(&fk.referenced_table_schema_name, &fk.referenced_table_name) {
                continue;
            }
            let fk_name = fk.name.clone();
            let mut names = Vec::with_capacity(fk.elements.len());
            for element in &fk.elements {
                let own = &child.columns[element.column_opx as usize];
                let Some(column) = parent.get_column(&element.referenced_column_name) else {
                    let name = &element.referenced_column_name;
                    let args = [name.into(), (&fk_name).into(), (&table.table_name).into()];
                    return Err(thd.my_error(ER_FK_NO_COLUMN_PARENT, &args));
                };
                if column.is_virtual {
                    let args = [(&fk_name).into(), (&column.name).into()];
                    return Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args));
                }
                let child_type = FkColumnType::of_column(thd, &child, own)?;
                if !child_type.is_compatible(&FkColumnType::of_column(thd, &parent, column)?) {
                    let args = [(&own.name).into(), (&column.name).into(), (&fk_name).into()];
                    return Err(thd.my_error(ER_FK_INCOMPATIBLE_COLUMNS, &args));
                }
                names.push(column.name.clone());
            }
            let wanted: Vec<&str> = names.iter().map(String::as_str).collect();
            let Some(unique) = find_stored_parent_key(thd, &parent, &wanted, &fk_name) else {
                return Err(report_fk_index_error(thd, &fk_name, &table.table_name));
            };
            let fk = &mut child.foreign_keys[i];
            fk.unique_constraint_name = unique;
            for (element, name) in fk.elements.iter_mut().zip(names) {
                element.referenced_column_name = name;
            }
        }
        DictionaryClient::update(thd, Arc::new(child));
    }
    Ok(())
}
