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
const UNKNOWN_KEY: &str = "<unknown key name>";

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
    fn is_compatible(&self, parent: &FkColumnType, check_charsets: bool) -> bool {
        match (self.main_type(), parent.main_type()) {
            (MainType::Text(_), MainType::Text(_)) if !check_charsets => true,
            (child, parent) => child == parent,
        }
    }
}

/// What ALTER TABLE begins with: the table whose foreign keys are there already, and the name that it gets.
pub struct AlteredTable<'a> {
    pub name: &'a TableName,
    pub new_name: &'a TableName,
    pub def: &'a Table,
}

/// Charsets of child and parent may differ while nobody checks: there is no way to change both at once.
fn checks_charsets(thd: &Thd) -> bool {
    thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS == 0
}

/// A key that a foreign key can use, in the child or in the parent
fn is_usable(key: &Key) -> bool {
    key.flags & (HA_FULLTEXT | HA_SPATIAL) == 0
}

/// `find_fk_supporting_key`: the place of the key of the child that begins with the columns
fn find_supporting_key(create_list: &[CreateField], keys: &[Key], own: &[&str]) -> Option<usize> {
    keys.iter().position(|k| {
        // `HTON_FKS_WITH_SUPPORTING_HASH_KEYS` is not InnoDB's.
        is_usable(k)
            && k.algorithm != KeyAlgorithm::Hash
            && is_prefix_match(own, &whole_columns(create_list, k).0, false)
    })
}

/// The same in a stored table
fn stored_supporting_key(table: &Table, fk: &dd::ForeignKey) -> Option<String> {
    let own: Vec<&str> = fk
        .elements
        .iter()
        .map(|e| table.columns[e.column_opx as usize].name.as_str())
        .collect();
    let serves = |(i, columns, _): &(&Index, Vec<&str>, bool)| {
        i.algorithm != dd::EnumIndexAlgorithm::Hash && is_prefix_match(&own, columns, false)
    };
    stored_keys(table)
        .into_iter()
        .find(serves)
        .map(|(i, ..)| i.name.clone())
}

/// `find_fk_parent_key`, for the message about a key that is not there any more
fn old_parent_key(thd: &Thd, parent: &Table, fk: &dd::ForeignKey, without: Option<&str>) -> Option<String> {
    let wanted: Vec<&str> = fk.elements.iter().map(|e| e.referenced_column_name.as_str()).collect();
    let (keys, hidden) = stored_parent_keys(parent);
    let keys = keys.iter().filter(|(i, ..)| Some(i.name.as_str()) != without);
    let parents: Vec<ParentKey> = keys.map(|k| as_parent_key(k, &hidden)).collect();
    let key = parent_key_of(thd, &parents, &wanted)?;
    Some(key.name.into())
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

impl ParentKey<'_> {
    /// In any order, as `fk_is_key_exact_match_order` of a table that is made asks for the same place only.
    fn is_standard(&self, columns: &[&str]) -> bool {
        self.is_unique && !self.ended && is_prefix_match(columns, &self.columns, true)
    }
}

/// `find_fk_parent_key`
fn parent_key_of<'k, 'a>(thd: &Thd, keys: &'k [ParentKey<'a>], columns: &[&str]) -> Option<&'k ParentKey<'a>> {
    let only_standard = thd.variables.restrict_fk_on_non_standard_key;
    keys.iter().find(|key| {
        if only_standard {
            return key.is_standard(columns);
        }
        let mut all = key.columns.clone();
        if !key.ended {
            let is_new = |h: &&&str| !key.columns.iter().any(|c| same_ident(c, h));
            all.extend(key.hidden.iter().filter(is_new));
        }
        is_prefix_match(columns, &all, false)
    })
}

/// The name of the unique key that a foreign key refers to; empty if the key found is not unique. `label` is what a warning names.
fn find_parent_key(
    thd: &mut Thd,
    keys: &[ParentKey],
    columns: &[&str],
    label: impl Fn(&ParentKey) -> String,
) -> Option<String> {
    let key = parent_key_of(thd, keys, columns)?;
    if !key.is_standard(columns) {
        warn_fk_on_non_standard_key(thd, &label(key));
    }
    Some(if key.is_unique { key.name.into() } else { String::new() })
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
    /// `prepare_foreign_key`: one `KEYTYPE_FOREIGN` after another.
    pub fn prepare_foreign_keys(
        &mut self,
        thd: &mut Thd,
        keys: &[Key],
        existing: Vec<ForeignKeySpec>,
        altered: Option<&AlteredTable>,
        mut max_generated_number: u32,
    ) -> Result<Vec<ForeignKeySpec>, Reported> {
        let supported = self.create_info.hton().flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0;
        let mut all = existing;
        if let Some(altered) = altered {
            for fk in &mut all {
                self.prepare_preexisting_foreign_key(thd, fk, keys, altered)?;
            }
        }
        for i in 0..self.alter_info.key_list.len() {
            let spec = self.alter_info.key_list[i].clone();
            let Some(fk) = &spec.foreign else {
                continue;
            };
            let made = self.prepare_foreign_key(thd, &spec, fk, keys, &all, supported, &mut max_generated_number)?;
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
        let referencing = self.referencing_fields(thd, &made)?;
        self.find_keys(thd, &mut made, &referencing, keys, is_self)?;
        Ok(Some(made))
    }

    /// The columns of the foreign key in the new table, which have to bear what it does to them.
    fn referencing_fields(&self, thd: &mut Thd, fk: &ForeignKeySpec) -> Result<Vec<CreateField>, Reported> {
        let changes = |rule| matches!(rule, EnumRule::SetNull | EnumRule::SetDefault);
        let writes = changes(fk.delete_opt) || changes(fk.update_opt) || fk.update_opt == EnumRule::Cascade;
        let sets_null = fk.delete_opt == EnumRule::SetNull || fk.update_opt == EnumRule::SetNull;
        let mut referencing = Vec::with_capacity(fk.columns.len());
        for (column, _) in &fk.columns {
            let mut columns = self.alter_info.create_list.iter();
            let field = columns.find(|f| same_ident(&f.field_name, column));
            let field = field.expect("it was looked for before");
            if field.is_virtual_gcol() {
                let args = [(&fk.name).into(), column.into()];
                return Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args));
            }
            if sets_null && field.flags & NOT_NULL_FLAG != 0 {
                return Err(thd.my_error(ER_FK_COLUMN_NOT_NULL, &[column.into(), (&fk.name).into()]));
            }
            if writes {
                let reads = |check: &&CheckConstraintSpec| {
                    let columns = self.items.columns(check.check_expr);
                    columns.iter().any(|c| same_ident(c, &field.field_name))
                };
                if let Some(check) = self.alter_info.check_constraint_spec_list.iter().find(reads) {
                    let args = [(&field.field_name).into(), (&check.name).into(), (&fk.name).into()];
                    return Err(thd.my_error(ER_CHECK_CONSTRAINT_CLAUSE_USING_FK_REFER_ACTION_COLUMN, &args));
                }
            }
            referencing.push(field.clone());
        }
        Ok(referencing)
    }

    /// `prepare_preexisting_foreign_key`: one that is there stays valid, with its keys and with types that fit together.
    fn prepare_preexisting_foreign_key(
        &self,
        thd: &mut Thd,
        fk: &mut ForeignKeySpec,
        keys: &[Key],
        altered: &AlteredTable,
    ) -> Result<(), Reported> {
        let referencing = self.referencing_fields(thd, fk)?;
        let columns = &self.alter_info.create_list;
        let mut old_fks = altered.def.foreign_keys.iter();
        let old_fk = old_fks
            .find(|o| same_ident(&o.name, &fk.name))
            .expect("it comes from there");
        let own: Vec<&str> = fk.columns.iter().map(|c| c.0.as_str()).collect();
        let Some(supporting) = find_supporting_key(columns, keys, &own) else {
            let old = stored_supporting_key(altered.def, old_fk);
            let old = old.as_deref().unwrap_or(UNKNOWN_KEY);
            return Err(thd.my_error(ER_DROP_INDEX_FK, &[old.into()]));
        };
        let check_charsets = checks_charsets(thd);
        let is_self = altered.name.is(&fk.ref_db, &fk.ref_table);
        if is_self || altered.new_name.is(&fk.ref_db, &fk.ref_table) {
            for (child, (name, ref_name)) in referencing.iter().zip(&fk.columns) {
                let parent = columns.iter().find(|f| same_ident(&f.field_name, ref_name));
                let parent = FkColumnType::of_create_field(parent.expect("ALTER has looked for it"));
                if !FkColumnType::of_create_field(child).is_compatible(&parent, check_charsets) {
                    let args = [name.into(), ref_name.into(), (&fk.name).into()];
                    return Err(thd.my_error(ER_FK_INCOMPATIBLE_COLUMNS, &args));
                }
            }
            let parent = self.find_own_parent_key(thd, fk, keys, supporting);
            match parent {
                Some(name) => fk.unique_index_name = name,
                None if !is_self => return Err(report_fk_index_error(thd, &fk.name, &fk.ref_table)),
                None => {
                    let old = self.dropped_key(thd, altered.def, old_fk, &keys[supporting].name);
                    let old = old.as_deref().unwrap_or(UNKNOWN_KEY);
                    return Err(thd.my_error(ER_DROP_INDEX_FK, &[old.into()]));
                }
            }
            return Ok(());
        }
        let Some(parent) = DictionaryClient::acquire_table(thd, &fk.ref_db, &fk.ref_table)? else {
            return Ok(());
        };
        if table_storage_engine(thd, &parent)?.name() != self.create_info.hton().name() {
            return Ok(());
        }
        for (child, (name, ref_name)) in referencing.iter().zip(&fk.columns) {
            let Some(column) = parent.get_column(ref_name) else {
                continue;
            };
            let parent = FkColumnType::of_column(thd, &parent, column)?;
            if !FkColumnType::of_create_field(child).is_compatible(&parent, check_charsets) {
                let args = [name.into(), ref_name.into(), (&fk.name).into()];
                return Err(thd.my_error(ER_FK_INCOMPATIBLE_COLUMNS, &args));
            }
        }
        Ok(())
    }

    /// The key that ALTER TABLE has dropped of a foreign key whose parent is the table itself: the name of the key that serves now
    /// tells whether it was that of the child or that of the parent.
    fn dropped_key(&self, thd: &Thd, old: &Table, fk: &dd::ForeignKey, supporting: &str) -> Option<String> {
        let old_sk = stored_supporting_key(old, fk)?;
        let old_pk = old_parent_key(thd, old, fk, Some(&old_sk))?;
        let mut renamed = self.alter_info.alter_rename_key_list.iter();
        Some(if same_ident(supporting, &old_sk) {
            let is_renamed = renamed.any(|(_, new)| same_ident(new, supporting));
            if is_renamed { old_sk } else { old_pk }
        } else {
            let is_renamed = renamed.any(|(from, _)| same_ident(from, &old_sk));
            if is_renamed { old_pk } else { old_sk }
        })
    }

    /// `prepare_self_ref_fk_parent_key`
    fn find_own_parent_key(
        &self,
        thd: &mut Thd,
        fk: &ForeignKeySpec,
        keys: &[Key],
        supporting: usize,
    ) -> Option<String> {
        let columns = &self.alter_info.create_list;
        let is_clustered = |k: &&Key| {
            k.flags & HA_NOSAME != 0 && k.flags & (HA_NULL_PART_KEY | HA_KEY_HAS_PART_KEY_SEG | HA_VIRTUAL_GEN_KEY) == 0
        };
        let hidden = keys.first().filter(is_clustered).map(|k| whole_columns(columns, k).0);
        let hidden = hidden.unwrap_or_default();
        let others = keys
            .iter()
            .enumerate()
            .filter(|(i, k)| *i != supporting && is_usable(k));
        let parents: Vec<ParentKey> = others
            .map(|(_, k)| {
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
        find_parent_key(thd, &parents, &wanted, |k| k.name.into())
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
        let Some(supporting) = find_supporting_key(columns, keys, &own) else {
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
                if !child.is_compatible(&parent, true) {
                    return incompatible(thd, i, fk);
                }
                fk.columns[i].1.clone_from(&field.field_name);
            }
            match self.find_own_parent_key(thd, fk, keys, supporting) {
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
            if !child.is_compatible(&FkColumnType::of_column(thd, &parent, column)?, true) {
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

/// The keys of a stored parent, and the columns of its primary key, which InnoDB adds to the others
#[allow(clippy::type_complexity)]
fn stored_parent_keys(parent: &Table) -> (Vec<(&Index, Vec<&str>, bool)>, Vec<&str>) {
    let keys = stored_keys(parent);
    let first = parent.indexes.iter().find(|i| !i.hidden);
    let first = first.filter(|i| i.type_ == EnumIndexType::Primary);
    let hidden = first.and_then(|f| keys.iter().find(|k| k.0.name == f.name));
    let hidden = hidden.map(|k| k.1.clone()).unwrap_or_default();
    (keys, hidden)
}

fn as_parent_key<'a>(
    (index, columns, ended): &(&'a Index, Vec<&'a str>, bool),
    hidden: &'a [&'a str],
) -> ParentKey<'a> {
    ParentKey {
        name: &index.name,
        is_unique: matches!(index.type_, EnumIndexType::Primary | EnumIndexType::Unique),
        columns: columns.clone(),
        ended: *ended,
        hidden,
    }
}

fn find_stored_parent_key(thd: &mut Thd, parent: &Table, wanted: &[&str], fk_name: &str) -> Option<String> {
    let (keys, hidden) = stored_parent_keys(parent);
    let parents: Vec<ParentKey> = keys.iter().map(|k| as_parent_key(k, &hidden)).collect();
    find_parent_key(thd, &parents, wanted, |_| fk_name.into())
}

/// The columns of a parent that ALTER TABLE changes, by the names that they had
pub struct AlteredColumns<'a> {
    pub share: &'a handler::TableShare,
    pub create_list: &'a [CreateField],
    pub old: &'a Table,
}

impl AlteredColumns<'_> {
    /// `get_field_by_old_name`
    fn get(&self, old_name: &str) -> Option<&CreateField> {
        let fields = &self.share.fields;
        self.create_list.iter().find(|c| {
            c.field
                .is_some_and(|i| same_ident(&fields[usize::from(i)].field_name, old_name))
        })
    }
}

/// `adjust_fk_child_after_parent_def_change`: the foreign keys of a child fit the new parent. `altered` is there while ALTER TABLE
/// has yet to begin with its work, and `renamed` when that is done.
#[allow(clippy::too_many_arguments)]
fn adjust_fk_child(
    thd: &mut Thd,
    child: &mut Table,
    parent: &Table,
    name: &TableName,
    altered: Option<&AlteredColumns>,
    renamed: Option<&AlteredColumns>,
) -> Result<(), Reported> {
    let of_parent = |fk: &dd::ForeignKey| name.is(&fk.referenced_table_schema_name, &fk.referenced_table_name);
    if parent.partition_type != dd::EnumPartitionType::None && child.foreign_keys.iter().any(of_parent) {
        return Err(thd.my_error(ER_FOREIGN_KEY_ON_PARTITIONED, &[]));
    }
    let check_charsets = altered.is_none() && renamed.is_none() || checks_charsets(thd);
    for i in 0..child.foreign_keys.len() {
        if !of_parent(&child.foreign_keys[i]) {
            continue;
        }
        let fk = child.foreign_keys[i].clone();
        let mut names = Vec::with_capacity(fk.elements.len());
        for element in &fk.elements {
            let own = child.columns[element.column_opx as usize].clone();
            let ref_name = &element.referenced_column_name;
            let now = match (altered.or(renamed).map(|a| a.get(ref_name)), altered) {
                (Some(Some(field)), _) => &field.field_name,
                (Some(None), Some(_)) => {
                    let args = [ref_name.into(), (&fk.name).into(), (&child.name).into()];
                    return Err(thd.my_error(ER_FK_COLUMN_CANNOT_DROP_CHILD, &args));
                }
                _ => ref_name,
            };
            let Some(column) = parent.get_column(now) else {
                let args = [ref_name.into(), (&fk.name).into(), (&name.table_name).into()];
                return Err(thd.my_error(ER_FK_NO_COLUMN_PARENT, &args));
            };
            if column.is_virtual {
                let args = [(&fk.name).into(), (&column.name).into()];
                return Err(thd.my_error(ER_FK_CANNOT_USE_VIRTUAL_COLUMN, &args));
            }
            let child_type = FkColumnType::of_column(thd, child, &own)?;
            if !child_type.is_compatible(&FkColumnType::of_column(thd, parent, column)?, check_charsets) {
                let args = [(&own.name).into(), (&column.name).into(), (&fk.name).into()];
                return Err(thd.my_error(ER_FK_INCOMPATIBLE_COLUMNS, &args));
            }
            names.push(column.name.clone());
        }
        let wanted: Vec<&str> = names.iter().map(String::as_str).collect();
        let Some(unique) = find_stored_parent_key(thd, parent, &wanted, &fk.name) else {
            let Some(altered) = altered else {
                return Err(report_fk_index_error(thd, &fk.name, &name.table_name));
            };
            let old = old_parent_key(thd, altered.old, &fk, None);
            let old = old.as_deref().unwrap_or(UNKNOWN_KEY);
            return Err(thd.my_error(ER_DROP_INDEX_FK, &[old.into()]));
        };
        let fk = &mut child.foreign_keys[i];
        fk.unique_constraint_name = unique;
        for (element, name) in fk.elements.iter_mut().zip(names) {
            element.referenced_column_name = name;
        }
    }
    Ok(())
}

/// The tables with foreign keys that refer to this one, but itself: `fetch_fk_children_uncached_uncommitted_normalized`
fn fk_children(thd: &mut Thd, name: &TableName, engine: &str) -> Result<Vec<Table>, Reported> {
    let mut children: Vec<Table> = Vec::new();
    for of in DictionaryClient::fetch_foreign_key_parents(thd, &name.db, &name.table_name)? {
        let is_known = |c: &Table| c.schema_ref == of.child_schema_name && c.name == of.child_table_name;
        if name.is(&of.child_schema_name, &of.child_table_name) || children.iter().any(is_known) {
            continue;
        }
        let child = DictionaryClient::acquire_table(thd, &of.child_schema_name, &of.child_table_name)?;
        if let Some(child) = child.filter(|c| c.engine == engine) {
            let mut child = Table::clone(&child);
            child.sort_constraints();
            children.push(child);
        }
    }
    Ok(children)
}

/// `check_fk_children_after_parent_def_change`: before ALTER TABLE begins with its work. `new_name`: without those of the table itself.
pub(super) fn check_fk_children_after_parent_def_change(
    thd: &mut Thd,
    name: &TableName,
    new: &Table,
    altered: Option<&AlteredColumns>,
    itself: Option<&TableName>,
) -> Result<(), Reported> {
    for mut child in fk_children(thd, name, &new.engine)? {
        if !itself.is_some_and(|i| i.is(&child.schema_ref, &child.name)) {
            adjust_fk_child(thd, &mut child, new, name, altered, None)?;
        }
    }
    Ok(())
}

/// `adjust_fk_children_after_parent_def_change`: the foreign keys of other tables that refer to this one, or wait for it, find it.
pub(super) fn adjust_fk_children_after_parent_def_change(
    thd: &mut Thd,
    table: &TableName,
    parent: &Table,
    renamed: Option<&AlteredColumns>,
) -> Result<(), Reported> {
    for mut child in fk_children(thd, table, &parent.engine)? {
        adjust_fk_child(thd, &mut child, parent, table, None, renamed)?;
        DictionaryClient::update(thd, Arc::new(child));
    }
    Ok(())
}

/// `adjust_fk_children_after_parent_rename`
pub(super) fn adjust_fk_children_after_parent_rename(
    thd: &mut Thd,
    from: &TableName,
    to: &TableName,
    engine: &str,
) -> Result<(), Reported> {
    for mut child in fk_children(thd, from, engine)? {
        rename_parent(&mut child.foreign_keys, from, to);
        DictionaryClient::update(thd, Arc::new(child));
    }
    Ok(())
}

/// The foreign keys follow their parent to its new name.
pub(super) fn rename_parent(foreign_keys: &mut [dd::ForeignKey], from: &TableName, to: &TableName) {
    for fk in foreign_keys {
        if from.is(&fk.referenced_table_schema_name, &fk.referenced_table_name) {
            fk.referenced_table_schema_name.clone_from(&to.db);
            fk.referenced_table_name.clone_from(&to.table_name);
        }
    }
}

/// `fk_check_copy_alter_table`: a copy may not change values that a foreign key stands on. `kept` are those of the table that stay.
pub(super) fn fk_check_copy_alter_table(
    thd: &mut Thd,
    name: &TableName,
    altered: &AlteredColumns,
    kept: &[ForeignKeySpec],
) -> Result<(), Reported> {
    let is_kept = |fk: &dd::ForeignKey| kept.iter().any(|k| same_ident(&k.name, &fk.name));
    let mut uses: Vec<(String, String, Vec<String>)> = Vec::new();
    let of_parent = |fk: &dd::ForeignKey| fk.elements.iter().map(|e| e.referenced_column_name.clone()).collect();
    for fk in altered.old.foreign_keys.iter().filter(|fk| is_kept(fk)) {
        if name.is(&fk.referenced_table_schema_name, &fk.referenced_table_name) {
            uses.push((fk.name.clone(), name.text(), of_parent(fk)));
        }
    }
    for child in fk_children(thd, name, &altered.old.engine)? {
        let all = child.foreign_keys.iter();
        for fk in all.filter(|fk| name.is(&fk.referenced_table_schema_name, &fk.referenced_table_name)) {
            let text = format!("{}.{}", child.schema_ref, child.name);
            uses.push((fk.name.clone(), text, of_parent(fk)));
        }
    }
    for fk in altered.old.foreign_keys.iter().filter(|fk| is_kept(fk)) {
        let own = fk.elements.iter();
        let own = own.map(|e| altered.old.columns[e.column_opx as usize].name.clone());
        uses.push((fk.name.clone(), String::new(), own.collect()));
    }
    for (fk_name, child, columns) in uses {
        // `fk_check_column_changes`
        for column in &columns {
            let Some(new) = altered.get(column) else {
                continue;
            };
            let old = &altered.share.fields[usize::from(new.field.expect("it was found by it"))];
            if !same_ident(&old.field_name, &new.field_name) {
                let reason = errors::text_in(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON_FK_RENAME, thd.message_language);
                let args = ["ALGORITHM=COPY".into(), reason.into(), "ALGORITHM=INPLACE".into()];
                return Err(thd.my_error(ER_ALTER_OPERATION_NOT_SUPPORTED_REASON, &args));
            }
            let differs = old.is_equal(new) == IsEqual::No || new.flags & NOT_NULL_FLAG != 0 && old.is_nullable();
            if differs && checks_charsets(thd) {
                let (column, fk_name) = (column.into(), (&fk_name).into());
                return Err(match child.is_empty() {
                    true => thd.my_error(ER_FK_COLUMN_CANNOT_CHANGE, &[column, fk_name]),
                    false => thd.my_error(ER_FK_COLUMN_CANNOT_CHANGE_CHILD, &[column, fk_name, (&child).into()]),
                });
            }
        }
    }
    Ok(())
}
