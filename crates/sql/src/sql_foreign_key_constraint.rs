// Copyright (c) 2025, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_foreign_key_constraint.cc, sql/key.cc (key_copy_fk).

//! Foreign keys as rows change: a new value has to be in the parent table, and a value that goes may not leave children
//! behind, or they go or change with it.
//!
//! The tables on the other ends were opened with those of the statement (`prelocking`). Where one is needed twice at a time, another is opened
//! for the row that asks and stays with the statement (`FkTables`).

use crate::mdl::MdlType;
use crate::prelocking;
use crate::sql_base::{OpenedTable, close_table, open_base_table};
use crate::sql_data_change::{check_constraints, update_generated_write_fields};
use crate::sql_trigger::{
    TRG_DELETE, TRG_INSERT, TRG_UPDATE, check_field_nulls, enable_fields_temporary_nullability, process_triggers,
};
use crate::table::{TableName, same_ident, same_name};
use crate::thread_tables::{is_used_outside, note_used_table};
use auth::check_some_access;
use binlog::write_set::ForeignKeyUse;
use dd::{DictionaryClient, EnumActionTiming, EnumEventType, EnumRule, ForeignKeyParent};
use errors::*;
use handler::*;
use session::auth_acls::TABLE_OP_ACLS;
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{MODE_ANSI_QUOTES, MODE_PAD_CHAR_TO_FULL_LENGTH, Reported, Slot, Thd};
use std::cmp::Ordering;
use std::sync::Arc;
use strings::Pad;

const FK_MAX_CASCADE_DEPTH: usize = 15;
const FK_MAX_TABLES_IN_CASCADE_CHAIN: u32 = 30;

/// `enum_fk_dml_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FkDmlType {
    Insert,
    Update,
    Delete,
    /// The row that REPLACE deletes is `record[1]`.
    DeleteReplace,
}

/// `TABLE_SHARE_FOREIGN_KEY_INFO`
#[derive(Clone, Debug)]
struct FkInfo {
    name: String,
    unique_constraint_name: String,
    referenced_table: TableName,
    update_rule: EnumRule,
    delete_rule: EnumRule,
    /// The columns of the child, by their numbers
    referencing_columns: Vec<u16>,
    referenced_column_names: Vec<String>,
    /// The key of the child that begins with them
    child_key: usize,
}

/// The foreign keys of a table and those that refer to it: `TABLE_SHARE::foreign_key`, `foreign_key_parent`
#[derive(Debug, Default)]
struct ShareForeignKeys {
    keys: Vec<FkInfo>,
    parents: Vec<ForeignKeyParent>,
}

/// `prepare_share`: what the description of a table knows of foreign keys; nothing for most. Of a table that ALTER TABLE copies its
/// rows to only the new keys count, which are not those of `old`.
pub fn fill_foreign_keys(thd: &mut Thd, share: &mut TableShare, old: Option<&dd::Table>) -> Result<(), Reported> {
    let def = share.dd_table.clone();
    let Some(def) = def.as_ref().and_then(|d| d.downcast_ref::<dd::Table>()) else {
        return Ok(());
    };
    if share.db_type.flags() & HTON_SUPPORTS_FOREIGN_KEYS == 0 || dd::bootstrapper::is_dd_schema_name(&share.db) {
        return Ok(());
    }
    let mut all = ShareForeignKeys {
        keys: Vec::new(),
        parents: DictionaryClient::fetch_foreign_key_parents(thd, &share.db, &share.table_name)?,
    };
    let is_new =
        |fk: &&dd::ForeignKey| !old.is_some_and(|t| t.foreign_keys.iter().any(|o| same_ident(&o.name, &fk.name)));
    for fk in def.foreign_keys.iter().filter(is_new) {
        let column = |c: u32| {
            let name = &def.columns[c as usize].name;
            share
                .fields
                .iter()
                .find(|f| same_ident(&f.field_name, name))
                .map(|f| f.field_index)
        };
        let referencing_columns: Option<Vec<u16>> = fk.elements.iter().map(|e| column(e.column_opx)).collect();
        let Some(referencing_columns) = referencing_columns else {
            continue;
        };
        let names: Vec<&str> = referencing_columns
            .iter()
            .map(|&c| &*share.fields[c as usize].field_name)
            .collect();
        let Some(child_key) = get_key_index(share, &names) else {
            continue;
        };
        all.keys.push(FkInfo {
            name: fk.name.clone(),
            unique_constraint_name: fk.unique_constraint_name.clone(),
            referenced_table: TableName {
                db: fk.referenced_table_schema_name.clone(),
                table_name: fk.referenced_table_name.clone(),
            },
            update_rule: fk.update_rule,
            delete_rule: fk.delete_rule,
            referencing_columns,
            referenced_column_names: fk.elements.iter().map(|e| e.referenced_column_name.clone()).collect(),
            child_key,
        });
    }
    if !all.keys.is_empty() || !all.parents.is_empty() {
        share.foreign_keys = Some(Arc::new(all));
    }
    Ok(())
}

fn foreign_keys(share: &TableShare) -> Option<&ShareForeignKeys> {
    share.foreign_keys.as_ref()?.downcast_ref()
}

/// Once, at the start: the binary log asks which rows of a parent a row refers to.
pub fn init() {
    let _ = binlog::write_set::FOREIGN_KEYS.set(|share, tell| {
        let Some(all) = foreign_keys(share) else { return false };
        for fk in &all.keys {
            tell(ForeignKeyUse {
                unique_constraint_name: &fk.unique_constraint_name,
                referenced_db: &fk.referenced_table.db,
                referenced_table: &fk.referenced_table.table_name,
                columns: &fk.referencing_columns,
            });
        }
        !all.parents.is_empty()
    });
}

/// `is_referenced_by_foreign_key`
pub fn is_referenced_by_foreign_key(share: &TableShare) -> bool {
    foreign_keys(share).is_some_and(|f| !f.parents.is_empty())
}

/// A table that `process_table_fks` adds to the statement.
#[derive(Debug, PartialEq, Eq)]
pub struct FkTableRef {
    pub name: TableName,
    pub fk_name: String,
    /// What the foreign key does to it: nothing if it is only looked at.
    pub trg_event_map: u8,
    pub is_self: bool,
}

/// The tables that these events look at or change as well.
pub fn tables_of_foreign_keys(share: &TableShare, trg_event_map: u8) -> impl Iterator<Item = FkTableRef> {
    let all = foreign_keys(share);
    let has = move |event: u8| trg_event_map & event != 0;
    let table = move |name: TableName, fk_name: &str, trg_event_map| FkTableRef {
        is_self: name.is(&share.db, &share.table_name),
        name,
        fk_name: fk_name.into(),
        trg_event_map,
    };
    let keys = all.filter(|_| has(TRG_INSERT | TRG_UPDATE)).into_iter();
    let parents = keys.flat_map(|f| &f.keys);
    let parents = parents.map(move |k| table(k.referenced_table.clone(), &k.name, 0));
    let children = all.filter(|_| has(TRG_UPDATE | TRG_DELETE)).into_iter();
    let children = children.flat_map(|f| &f.parents).flat_map(move |p| {
        let (update, delete) = (p.update_rule, p.delete_rule);
        let looks = has(TRG_UPDATE) && !cascades(update) || has(TRG_DELETE) && !cascades(delete);
        let updates = has(TRG_UPDATE) && cascades(update) || has(TRG_DELETE) && delete == EnumRule::SetNull;
        let deletes = has(TRG_DELETE) && delete == EnumRule::Cascade;
        let events = [
            looks.then_some(0),
            updates.then_some(TRG_UPDATE),
            deletes.then_some(TRG_DELETE),
        ];
        events.into_iter().flatten().map(move |events| {
            let name = TableName {
                db: p.child_schema_name.clone(),
                table_name: p.child_table_name.clone(),
            };
            table(name, &p.fk_name, events)
        })
    });
    parents.chain(children)
}

/// A table that is open for a foreign key
struct FkTable {
    /// `in_sub_stmt` of the statement that opened it
    level: u32,
    fk_name: String,
    db: String,
    table_name: String,
    is_write: bool,
    /// `None` while its rows are looked at
    table: Option<Box<Table>>,
}

/// The tables that the statement has open for its foreign keys
#[derive(Default)]
struct FkTables {
    tables: Vec<FkTable>,
    /// `m_fk_cascade_chain_tables`
    cascade_chain_tables: u32,
}

impl Slot for FkTables {}

/// The tables that the statement has opened are closed with its others.
pub fn close_fk_tables(thd: &mut Thd) {
    let level = thd.in_sub_stmt;
    let all = &mut thd.slot::<FkTables>().tables;
    if all.is_empty() {
        return;
    }
    let own: Vec<FkTable> = all.extract_if(.., |t| t.level >= level).collect();
    for mut table in own.into_iter().filter_map(|t| t.table) {
        let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
        close_table(thd, table);
    }
}

/// Where a table of a foreign key goes back to
enum Place {
    Prelocked(usize),
    Own(usize),
}

/// `get_foreign_key_table`: the table on the other end. `None`: there is none.
fn get_foreign_key_table(
    thd: &mut Thd,
    name: &TableName,
    fk_name: &str,
    is_write: bool,
) -> Result<Option<(Place, Box<Table>)>, Reported> {
    if is_write
        && thd.variables.enable_cascade_triggers
        && is_used_outside(thd, name.db.as_bytes(), name.table_name.as_bytes())
    {
        return Err(thd.my_error(ER_CANT_UPDATE_USED_TABLE_IN_FK_CASCADE, &[(&name.table_name).into()]));
    }
    if thd.prelocked || thd.in_sub_stmt != 0 {
        note_used_table(thd, name.db.as_bytes(), name.table_name.as_bytes());
    }
    if let Some((place, table)) = prelocking::take_fk(thd, name, fk_name, is_write) {
        return Ok(Some((Place::Prelocked(place), table)));
    }
    let tables = &mut thd.slot::<FkTables>().tables;
    let fits = |t: &FkTable| {
        t.table.is_some()
            && t.is_write >= is_write
            && same_name(&t.db, &name.db)
            && same_name(&t.table_name, &name.table_name)
            && same_ident(&t.fk_name, fk_name)
    };
    if let Some(i) = tables.iter().position(fits) {
        let table = tables[i].table.take();
        return Ok(table.map(|table| (Place::Own(i), table)));
    }
    let mdl_type = if is_write {
        MdlType::SharedWrite
    } else {
        MdlType::SharedRead
    };
    let request = crate::lock::table_lock(
        &name.db,
        &name.table_name,
        mdl_type,
        crate::mdl::MdlDuration::Transaction,
    );
    crate::mdl::MdlContext::acquire_lock(thd, &request)?;
    if !crate::sql_table::table_exists(thd, name, false)? {
        return Ok(None);
    }
    let OpenedTable::Table(mut table) = open_base_table(thd, name, mdl_type)? else {
        return Ok(None);
    };
    let (how, lock_type) = if is_write {
        (ExternalLock::Write, ThrLockType::Write)
    } else {
        (ExternalLock::Read, ThrLockType::ReadWithSharedLocks)
    };
    table.lock_type = lock_type;
    table.file.store_lock(thd, lock_type);
    if let Err(error) = table.ha_external_lock(thd, how) {
        let reported = table.print_lock_error(thd, error);
        close_table(thd, table);
        return Err(reported);
    }
    let level = thd.in_sub_stmt;
    let tables = &mut thd.slot::<FkTables>().tables;
    tables.push(FkTable {
        level,
        fk_name: fk_name.into(),
        db: name.db.clone(),
        table_name: name.table_name.clone(),
        is_write,
        table: None,
    });
    Ok(Some((Place::Own(tables.len() - 1), table)))
}

fn give_back(thd: &mut Thd, (place, mut table): (Place, Box<Table>)) {
    let _ = table.ha_index_or_rnd_end();
    match place {
        Place::Prelocked(place) => prelocking::give_back_fk(thd, place, table),
        Place::Own(place) => thd.slot::<FkTables>().tables[place].table = Some(table),
    }
}

/// `Foreign_key_chain`: the foreign keys that a change has gone along, to see where they lead back.
#[derive(Default)]
struct ForeignKeyChain {
    foreign_keys: Vec<(String, String)>,
    parent_tables: Vec<(String, String)>,
    visited_child_keys: Vec<(String, String, usize)>,
    visited_parent_keys: Vec<(String, String, usize)>,
}

fn names(share: &TableShare) -> (String, String) {
    (share.db.clone(), share.table_name.clone())
}

fn with_key(share: &TableShare, key: usize) -> (String, String, usize) {
    (share.db.clone(), share.table_name.clone(), key)
}

/// `build_fk_error_message`. Who may do nothing with the table `seen` is not told of it.
fn build_fk_error_message(thd: &Thd, child: &TableShare, fk: &FkInfo, seen: (&str, &str)) -> String {
    if !check_some_access(thd, TABLE_OP_ACLS, seen.0.as_bytes(), seen.1.as_bytes()) {
        return String::new();
    }
    let quote_char = if thd.variables.sql_mode & MODE_ANSI_QUOTES != 0 {
        '"'
    } else {
        '`'
    };
    let quoted = |name: &str| format!("{quote_char}{name}{quote_char}");
    let columns = fk
        .referencing_columns
        .iter()
        .map(|&c| quoted(&child.fields[c as usize].field_name));
    let referenced = fk.referenced_column_names.iter().map(|c| quoted(c));
    let mut text = format!(
        " ({}.{}, CONSTRAINT {} FOREIGN KEY ({}) REFERENCES ",
        quoted(&child.db),
        quoted(&child.table_name),
        quoted(&fk.name),
        columns.collect::<Vec<_>>().join(", ")
    );
    if !same_name(&child.db, &fk.referenced_table.db) {
        text += &format!("{}.", quoted(&fk.referenced_table.db));
    }
    text += &format!(
        "{} ({})",
        quoted(&fk.referenced_table.table_name),
        referenced.collect::<Vec<_>>().join(", ")
    );
    let rule = |rule: EnumRule| match rule {
        EnumRule::Cascade => Some("CASCADE"),
        EnumRule::SetNull => Some("SET NULL"),
        EnumRule::Restrict => Some("RESTRICT"),
        _ => None,
    };
    if let Some(rule) = rule(fk.delete_rule) {
        text += &format!(" ON DELETE {rule}");
    }
    if let Some(rule) = rule(fk.update_rule) {
        text += &format!(" ON UPDATE {rule}");
    }
    text.push(')');
    text
}

fn report_row_referenced_error(thd: &mut Thd, child: &TableShare, fk: &FkInfo) -> Reported {
    let text = build_fk_error_message(thd, child, fk, (&child.db, &child.table_name));
    thd.my_error(ER_ROW_IS_REFERENCED_2, &[(&text).into()])
}

fn report_no_referenced_row_error(thd: &mut Thd, child: &TableShare, fk: &FkInfo) -> Reported {
    let parent = &fk.referenced_table;
    let text = build_fk_error_message(thd, child, fk, (&parent.db, &parent.table_name));
    thd.my_error(ER_NO_REFERENCED_ROW_2, &[(&text).into()])
}

/// `get_key_index`: the key that begins with these columns
fn get_key_index<S: AsRef<str>>(share: &TableShare, columns: &[S]) -> Option<usize> {
    share.keys.iter().position(|key| {
        let parts = key.user_parts();
        parts.len() >= columns.len()
            && columns
                .iter()
                .zip(parts)
                .all(|(c, p)| same_ident(&p.field(&share.fields).field_name, c.as_ref()))
    })
}

fn parent_key(parent: &TableShare, fk: &FkInfo) -> usize {
    get_key_index(parent, &fk.referenced_column_names).expect("a key that a foreign key needs is not dropped")
}

/// `is_column_updated`
fn is_column_updated(table: &Table, mut columns: impl Iterator<Item = u16>) -> bool {
    let [new, old] = &table.record;
    columns.any(|c| {
        let field = &table.share.fields[c as usize];
        table.write_set.is_set(c.into())
            && (field.is_null(new) != field.is_null(old) || field.cmp_binary(new, old, u32::MAX) != Ordering::Equal)
    })
}

/// `is_self_fk_value_same`: the row is its own parent.
fn is_self_fk_value_same(thd: &Thd, table: &Table, fk: &FkInfo) -> bool {
    let share = &table.share;
    let (from, to) = (&share.keys[fk.child_key], &share.keys[parent_key(share, fk)]);
    let Ok(key) = key_copy_fk(share, &table.record[0], from, share, to, true) else {
        return false;
    };
    // MySQL compares the first column only, its length being what it gives.
    let part = &to.key_part[..1];
    let sql_mode = thd.variables.sql_mode;
    key_cmp(
        sql_mode,
        &table.record[0],
        &share.fields,
        part,
        &key[..(part[0].store_length as usize).min(key.len())],
        false,
    ) == Ordering::Equal
}

/// `copy_status`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyStatus {
    ValidationError,
    CharsetMismatch,
}

/// `key_copy_fk`: the value of the key `from` in a row, as the key `to` of the other table is searched for it.
fn key_copy_fk(
    from_share: &TableShare,
    row: &Record,
    from: &Key,
    to_share: &TableShare,
    to: &Key,
    is_child: bool,
) -> Result<Vec<u8>, CopyStatus> {
    let mut out = Vec::new();
    for (f, t) in from.user_parts().iter().zip(to.user_parts()) {
        if t.null_bit != 0 {
            out.push(f.is_null_in(row).into());
        }
        let (from_field, to_field) = (f.field(&from_share.fields), t.field(&to_share.fields));
        let (from_cs, to_cs) = (from_field.charset, to_field.charset);
        let var = |p: &KeyPart| p.key_part_flag & (HA_BLOB_PART | HA_VAR_LENGTH_PART) != 0;
        let (from_length, to_length) = (usize::from(f.length), usize::from(t.length));
        let at = f.offset as usize;
        let fixed = || &row.buf[at..at + from_length];
        // The bytes of a VARCHAR, without their length
        let varied = || {
            let n = from_field.length_bytes();
            let length = match n {
                2 => u16::from_le_bytes([row.buf[at], row.buf[at + 1]]).into(),
                _ => usize::from(row.buf[at]),
            };
            &row.buf[at + n..at + n + length]
        };
        let is_text = |field: &Field| field.key_type() == KeyType::Text;
        let same_charset = std::ptr::eq(from_cs, to_cs);
        match (var(f), var(t)) {
            // `copy_fixed_to_var`
            (false, true) => {
                let value = fixed();
                let mut length = from_length;
                if !same_charset {
                    return Err(CopyStatus::ValidationError);
                }
                if is_text(from_field) && from_cs.pad_attribute == Pad::NoPad {
                    // InnoDB has found a child without its trailing spaces, and a parent with them.
                    length = if is_child {
                        from_cs.lengthsp(value)
                    } else {
                        from_cs.numchars(value) / from_cs.mbmaxlen as usize
                    };
                }
                if length > to_length {
                    return Err(CopyStatus::ValidationError);
                }
                out.extend_from_slice(&(length as u16).to_le_bytes());
                out.extend_from_slice(&value[..length]);
                out.resize(out.len() + to_length - length, 0);
            }
            // `copy_var_to_fixed`
            (true, false) => {
                let value = varied();
                let mut length = value.len();
                if is_text(to_field) && to_cs.pad_attribute == Pad::PadSpace {
                    length = to_cs.lengthsp(value);
                }
                if length > to_length {
                    return Err(CopyStatus::ValidationError);
                }
                if length < to_length {
                    let chars = to_field.char_length() as usize;
                    let differs = match to_field.key_type() {
                        KeyType::Binary => true,
                        KeyType::Text => {
                            to_cs.pad_attribute == Pad::NoPad && length != chars
                                || to_cs.numchars(&value[..length]) > chars
                        }
                        _ => false,
                    };
                    if differs {
                        return Err(CopyStatus::ValidationError);
                    }
                }
                out.extend_from_slice(&value[..length]);
                pad(&mut out, to_length - length, to_field);
            }
            // `copy_var_to_var`
            (true, true) => {
                let value = varied();
                if from_cs.numchars(value) > to_field.char_length() as usize {
                    return Err(CopyStatus::ValidationError);
                }
                if !same_charset && !is_child {
                    return Err(CopyStatus::CharsetMismatch);
                }
                let length = value.len().min(to_length);
                out.extend_from_slice(&(length as u16).to_le_bytes());
                out.extend_from_slice(&value[..length]);
                out.resize(out.len() + to_length - length, 0);
            }
            // `copy_fixed_to_fixed`
            (false, false) => {
                let value = fixed();
                if !same_charset {
                    // `well_formed_copy_nchars`, which fills up what is left
                    let begin = out.len();
                    out.resize(begin + to_length, 0);
                    let chars = to_field.field_length as usize / to_cs.mbmaxlen as usize;
                    let copied = well_formed_copy_nchars(to_cs, &mut out[begin..], from_cs, value, chars);
                    if copied.well_formed_error.is_some() || copied.cannot_convert_error.is_some() {
                        return Err(CopyStatus::ValidationError);
                    }
                    to_cs.fill(&mut out[begin + copied.length..], to_cs.pad_char.into());
                    continue;
                }
                let mut length = from_length;
                if from_length > to_length {
                    length = from_cs.lengthsp(value);
                    if from_cs.numchars(&value[..length]) > to_field.char_length() as usize {
                        return Err(CopyStatus::ValidationError);
                    }
                }
                out.extend_from_slice(&value[..length]);
                pad(&mut out, to_length - length, to_field);
            }
        }
    }
    Ok(out)
}

fn pad(out: &mut Vec<u8>, n: usize, field: &Field) {
    let begin = out.len();
    out.resize(begin + n, 0);
    field.charset.fill(&mut out[begin..], field.charset.pad_char.into());
}

/// `extract_fk_from_record`
fn extract_fk_from_record(table: &Table, fk: &FkInfo) -> Option<Vec<u8>> {
    let share = &table.share;
    let key = &share.keys[fk.child_key];
    key_copy_fk(share, &table.record[0], key, share, key, true).ok()
}

/// `set_updated_key_value`: the new value of the parent into the columns of the child. `false`: it does not fit.
fn set_updated_key_value(thd: &mut Thd, child: &mut Table, parent: &Table, parent_key: usize, fk: &FkInfo) -> bool {
    let (child_share, parent_share) = (child.share.clone(), &parent.share);
    let from = parent_share.keys[parent_key].user_parts();
    let to = child_share.keys[fk.child_key].user_parts();
    for (f, t) in from.iter().zip(to).take(fk.referencing_columns.len()) {
        let (f, t) = (
            &parent_share.fields[f.field_index as usize],
            &child_share.fields[t.field_index as usize],
        );
        let (row, parent_row) = (&mut child.record[0], &parent.record[0]);
        if f.is_null(parent_row) {
            if !t.is_nullable() {
                return false;
            }
            t.set_null(thd, row);
            continue;
        }
        t.set_notnull(row);
        let (from_type, to_type) = (f.field_type(), t.field_type());
        if !fields_are_memcpyable(thd, t, f) {
            let is_char = |t: FieldType| t == FieldType::String;
            if is_char(from_type) && is_char(to_type) && f.char_length() > t.char_length() {
                return false;
            }
            let is_string = |t: FieldType| t.is_simple_string() || t.is_blob() || t == FieldType::Geometry;
            if is_string(from_type) && is_string(to_type) && !std::ptr::eq(f.charset, t.charset) {
                return false;
            }
        }
        let sql_mode = thd.variables.sql_mode;
        if to_type == FieldType::Varchar && from_type == FieldType::String {
            // InnoDB kept the spaces whatever the collation says of them.
            thd.variables.sql_mode |= MODE_PAD_CHAR_TO_FULL_LENGTH;
        }
        let _ = field_conv(thd, t, row, f, parent_row, Saving::default());
        thd.variables.sql_mode = sql_mode;
        if thd.check_error().is_err() {
            return false;
        }
    }
    true
}

/// `set_key_value_null`. `false`: a column cannot be NULL.
fn set_key_value_null(thd: &mut Thd, child: &mut Table, fk: &FkInfo) -> bool {
    let share = child.share.clone();
    fk.referencing_columns.iter().all(|&c| {
        let field = &share.fields[c as usize];
        if field.is_gcol() || !field.is_nullable() {
            return false;
        }
        field.set_null(thd, &mut child.record[0]);
        child.write_set.set(c.into());
        true
    })
}

/// `process_before_triggers`
fn process_before_triggers(
    thd: &mut Thd,
    child: &mut Table,
    fk: &FkInfo,
    event: EnumEventType,
    old_row_is_record1: bool,
) -> Result<(), Reported> {
    if !thd.variables.enable_cascade_triggers || !crate::sql_trigger::has_triggers(&child.share, event) {
        return Ok(());
    }
    let is_update = event == EnumEventType::Update;
    let before = is_update.then(|| (extract_fk_from_record(child, fk), child.record[0].clone()));
    if is_update {
        enable_fields_temporary_nullability(child);
    }
    let mut done = process_triggers(thd, child, event, EnumActionTiming::Before, old_row_is_record1);
    if is_update {
        done = done.and(check_field_nulls(thd, child, false));
    }
    done?;
    let Some((key, row)) = before else { return Ok(()) };
    if row.buf == child.record[0].buf && row.blobs == child.record[0].blobs {
        return Ok(());
    }
    if extract_fk_from_record(child, fk) != key {
        return Err(thd.my_error(ER_FK_CASCADE_TRIGGER_UPDATING_FK_COLUMNS_NOT_SUPPORTED, &[]));
    }
    update_generated_write_fields(thd, child, None)?;
    check_constraints(thd, child, true)?;
    Ok(())
}

fn process_after_triggers(thd: &mut Thd, child: &mut Table, event: EnumEventType, old: bool) -> Result<(), Reported> {
    if !thd.variables.enable_cascade_triggers {
        return Ok(());
    }
    process_triggers(thd, child, event, EnumActionTiming::After, old)
}

/// The rule that a change of the parent follows
fn rule_of(fk: &FkInfo, dml: FkDmlType) -> EnumRule {
    if dml == FkDmlType::Update {
        fk.update_rule
    } else {
        fk.delete_rule
    }
}

fn cascades(rule: EnumRule) -> bool {
    matches!(rule, EnumRule::Cascade | EnumRule::SetNull)
}

/// What a row of the child that has the old value becomes
enum Change {
    Delete,
    SetNull,
    /// The new value of the parent's key
    Update(usize),
}

/// `No_fk_checks_guard`: the log has the change of the child before that of the parent, so a replica must not check it.
fn without_fk_checks<T>(thd: &mut Thd, change: impl FnOnce(&mut Thd) -> T) -> T {
    let saved = thd.variables.option_bits;
    thd.variables.option_bits |= OPTION_NO_FOREIGN_KEY_CHECKS;
    let changed = change(thd);
    thd.variables.option_bits = saved;
    changed
}

/// `on_delete_cascade`, `on_update_cascade`, `on_delete_on_update_set_null`: from the first row of the child that was found on
fn change_children(
    thd: &mut Thd,
    parent: &Table,
    child: &mut Table,
    fk: &FkInfo,
    dml: FkDmlType,
    key: &[u8],
    change: &Change,
    chain: &mut ForeignKeyChain,
) -> Result<(), Reported> {
    let share = child.share.clone();
    let is_self = Arc::ptr_eq(&parent.share, &share);
    let deletes = matches!(change, Change::Delete);
    child.use_all_columns();
    child.file.column_bitmaps_signal();
    let error = loop {
        let changed = if deletes {
            // A row that is its own parent goes with the statement itself.
            if is_self && is_self_fk_value_same(thd, child, fk) {
                Ok(())
            } else {
                process_before_triggers(thd, child, fk, EnumEventType::Delete, false)?;
                without_fk_checks(thd, |thd| child.ha_delete_row(thd, 0))
            }
        } else {
            child.store_record();
            let fits = match change {
                Change::Update(parent_key) => set_updated_key_value(thd, child, parent, *parent_key, fk),
                _ => set_key_value_null(thd, child, fk),
            };
            if !fits || update_generated_write_fields(thd, child, None).is_err() {
                return Err(report_row_referenced_error(thd, &share, fk));
            }
            process_before_triggers(thd, child, fk, EnumEventType::Update, true)?;
            without_fk_checks(thd, |thd| child.ha_update_row(thd))
        };
        let skipped = deletes && is_self && changed.is_ok() && is_self_fk_value_same(thd, child, fk);
        if let Err(error) = changed {
            break error;
        }
        if deletes && !skipped {
            check_all_child(thd, child, dml, chain)?;
            process_after_triggers(thd, child, EnumEventType::Delete, false)?;
        } else if !deletes {
            check_all_parent(thd, child, FkDmlType::Update, Some(&fk.name))?;
            check_all_child(thd, child, FkDmlType::Update, chain)?;
            process_after_triggers(thd, child, EnumEventType::Update, true)?;
        }
        if let Err(error) = child.ha_index_next_same(thd, key) {
            break error;
        }
    };
    match error {
        HaError::END_OF_FILE => Ok(()),
        HaError::FOUND_DUPP_KEY if matches!(change, Change::Update(_)) => {
            let Change::Update(parent_key) = change else {
                unreachable!()
            };
            let (p, c) = (&parent.share, &share);
            let value = key_unpack(thd, &parent.record[0], &p.fields, &p.keys[*parent_key]);
            let key_nr = child.get_dup_key(thd, error);
            let key_name = key_nr.and_then(|n| c.keys.get(n as usize)).map_or("", |k| &k.name);
            let args = [
                (&p.table_name).into(),
                (&value).into(),
                (&c.table_name).into(),
                key_name.into(),
            ];
            Err(thd.my_error(ER_FOREIGN_DUPLICATE_KEY_WITH_CHILD_INFO, &args))
        }
        HaError::FTS_INVALID_DOCID if matches!(change, Change::Update(_)) => {
            thd.da().reset_status();
            Err(report_row_referenced_error(thd, &share, fk))
        }
        // MySQL leaves the statement without a message of its own here.
        error => Err(child.print_error(thd, error)),
    }
}

/// `check_child_fk_ref`
fn check_child_fk_ref(
    thd: &mut Thd,
    parent: &Table,
    child: &mut Table,
    fk: &FkInfo,
    dml: FkDmlType,
    chain: &mut ForeignKeyChain,
) -> Result<(), Reported> {
    let (p, c) = (parent.share.clone(), child.share.clone());
    let parent_key = parent_key(&p, fk);
    let (key_p, key_c) = (&p.keys[parent_key], &c.keys[fk.child_key]);
    let row = if dml == FkDmlType::Delete { 0 } else { 1 };
    // Nobody refers to a value with a NULL.
    if is_any_key_fld_value_null(&parent.record[row], key_p) {
        return Ok(());
    }
    if dml != FkDmlType::Delete {
        let columns = key_p.user_parts()[..fk.referencing_columns.len()].iter();
        if !is_column_updated(parent, columns.map(|k| k.field_index)) {
            return Ok(());
        }
    }
    let rule = rule_of(fk, dml);
    let is_self = Arc::ptr_eq(&p, &c);
    let in_chain = (c.db.clone(), fk.name.clone());
    if !is_self {
        if chain.foreign_keys.contains(&in_chain) {
            return Ok(());
        }
        if dml == FkDmlType::Update && cascades(rule) {
            if chain.parent_tables.contains(&names(&c))
                && !chain.visited_parent_keys.contains(&with_key(&c, fk.child_key))
            {
                return Err(report_row_referenced_error(thd, &c, fk));
            }
            // Another way has brought the value here already.
            if chain.visited_child_keys.contains(&with_key(&c, fk.child_key)) {
                return Err(report_no_referenced_row_error(thd, &c, fk));
            }
            chain.visited_child_keys.push(with_key(&c, fk.child_key));
            chain.parent_tables.push(names(&p));
            chain.visited_parent_keys.push(with_key(&p, parent_key));
        } else if dml == FkDmlType::Delete && cascades(rule) {
            if chain.parent_tables.contains(&names(&c)) {
                return Ok(());
            }
            chain.parent_tables.push(names(&p));
            chain.visited_parent_keys.push(with_key(&p, parent_key));
        }
        chain.foreign_keys.push(in_chain.clone());
        thd.slot::<FkTables>().cascade_chain_tables += 1;
    }
    let depth = chain.foreign_keys.len();
    let checked = look_for_children(thd, parent, child, fk, dml, (row, parent_key), (key_p, key_c), chain);
    // MySQL takes back one for a table that refers to itself, too, which it has not counted: from then on the limit is passed.
    if chain.foreign_keys.len() > depth || !is_self {
        let tables = &mut thd.slot::<FkTables>().cascade_chain_tables;
        *tables = tables.wrapping_sub(1);
    }
    chain.foreign_keys.truncate(if is_self { depth } else { depth - 1 });
    checked
}

#[allow(clippy::too_many_arguments)]
fn look_for_children(
    thd: &mut Thd,
    parent: &Table,
    child: &mut Table,
    fk: &FkInfo,
    dml: FkDmlType,
    (row, parent_key): (usize, usize),
    (key_p, key_c): (&Key, &Key),
    chain: &mut ForeignKeyChain,
) -> Result<(), Reported> {
    let (p, c) = (parent.share.clone(), child.share.clone());
    let key = match key_copy_fk(&p, &parent.record[row], key_p, &c, key_c, false) {
        Ok(key) => key,
        Err(CopyStatus::CharsetMismatch) => return Err(report_row_referenced_error(thd, &c, fk)),
        // No child can have such a value.
        Err(CopyStatus::ValidationError) => return Ok(()),
    };
    let found = find_row(thd, child, fk.child_key, &key, fk.referencing_columns.len())?;
    if !found {
        return Ok(());
    }
    if Arc::ptr_eq(&p, &c) {
        chain.foreign_keys.push((c.db.clone(), fk.name.clone()));
    }
    if chain.foreign_keys.len() >= FK_MAX_CASCADE_DEPTH {
        return Err(thd.my_error(ER_FK_DEPTH_EXCEEDED, &[(FK_MAX_CASCADE_DEPTH as u64).into()]));
    }
    if thd.slot::<FkTables>().cascade_chain_tables >= FK_MAX_TABLES_IN_CASCADE_CHAIN {
        let args = [u64::from(FK_MAX_TABLES_IN_CASCADE_CHAIN).into()];
        return Err(thd.my_error(ER_FK_MAX_TABLES_IN_CASCADE_CHAIN_EXCEEDED, &args));
    }
    let change = match rule_of(fk, dml) {
        EnumRule::Cascade if dml != FkDmlType::Update => Change::Delete,
        // InnoDB has never changed the row that the statement changes.
        rule if cascades(rule) && dml == FkDmlType::Update && Arc::ptr_eq(&p, &c) => {
            return Err(report_row_referenced_error(thd, &c, fk));
        }
        EnumRule::Cascade => {
            // `is_cascade_from_parent_legal`
            if key_copy_fk(&p, &parent.record[0], key_p, &c, key_c, false).is_err() {
                return Err(report_row_referenced_error(thd, &c, fk));
            }
            Change::Update(parent_key)
        }
        EnumRule::SetNull => Change::SetNull,
        _ => return Err(report_row_referenced_error(thd, &c, fk)),
    };
    change_children(thd, parent, child, fk, dml, &key, &change, chain)
}

/// Whether there is a row with these first columns of the key. It is the current one then, and the scan goes on.
fn find_row(thd: &mut Thd, table: &mut Table, key_nr: usize, key: &[u8], columns: usize) -> Result<bool, Reported> {
    let share = table.share.clone();
    table.use_all_columns();
    table.file.column_bitmaps_signal();
    if let Err(error) = table.ha_index_init(thd, key_nr as u32, true) {
        return Err(table.print_error(thd, error));
    }
    let map = if columns == share.keys[key_nr].actual_key_parts() {
        KeyPartMap::MAX
    } else {
        make_prev_keypart_map(columns as u32)
    };
    let index = &share.keys[key_nr];
    let length = index.calculate_key_len(map).min(key.len());
    let range = KeyRange {
        key: &key[..length],
        keypart_map: map,
        flag: RkeyFunction::ReadKeyExact,
    };
    match table.ha_index_read(thd, range) {
        Ok(()) => Ok(true),
        Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => Ok(false),
        Err(error) => Err(table.print_error(thd, error)),
    }
}

/// `check_all_child_fk_ref` within a cascade
fn check_all_child(thd: &mut Thd, parent: &Table, dml: FkDmlType, chain: &mut ForeignKeyChain) -> Result<(), Reported> {
    let share = parent.share.clone();
    let Some(all) = foreign_keys(&share) else { return Ok(()) };
    for fk_p in &all.parents {
        let name = TableName {
            db: fk_p.child_schema_name.clone(),
            table_name: fk_p.child_table_name.clone(),
        };
        let rule = if dml == FkDmlType::Update {
            fk_p.update_rule
        } else {
            fk_p.delete_rule
        };
        let Some((place, mut child)) = get_foreign_key_table(thd, &name, &fk_p.fk_name, cascades(rule))? else {
            return Err(thd.my_error(ER_ROW_IS_REFERENCED_2, &["".into()]));
        };
        let c = child.share.clone();
        let fk = foreign_keys(&c).and_then(|f| f.keys.iter().find(|k| same_ident(&k.name, &fk_p.fk_name)));
        let checked = fk.map_or(Ok(()), |fk| check_child_fk_ref(thd, parent, &mut child, fk, dml, chain));
        give_back(thd, (place, child));
        checked?;
    }
    Ok(())
}

/// `skip_foreign_key_checks`
pub fn skip_foreign_key_checks(thd: &Thd) -> bool {
    thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS != 0
}

/// `check_all_parent_fk_ref`: each foreign key of the new row in `record[0]` finds its parent.
pub fn check_all_parent_fk_ref(thd: &mut Thd, child: &mut Table, dml: FkDmlType) -> Result<(), Reported> {
    if child.share.foreign_keys.is_none() || skip_foreign_key_checks(thd) {
        return Ok(());
    }
    check_all_parent(thd, child, dml, None)
}

fn check_all_parent(thd: &mut Thd, child: &mut Table, dml: FkDmlType, ignore: Option<&str>) -> Result<(), Reported> {
    let share = child.share.clone();
    let Some(all) = foreign_keys(&share) else { return Ok(()) };
    for fk in all.keys.iter().filter(|fk| ignore != Some(&fk.name)) {
        let parent = &fk.referenced_table;
        let is_self = same_name(&share.db, &parent.db) && same_name(&share.table_name, &parent.table_name);
        if is_self && dml != FkDmlType::Update && is_self_fk_value_same(thd, child, fk) {
            continue;
        }
        if dml == FkDmlType::Update && !is_column_updated(child, fk.referencing_columns.iter().copied()) {
            continue;
        }
        let key = &share.keys[fk.child_key];
        take_number(thd, child, fk, dml)?;
        // `MATCH SIMPLE`: a value with a NULL needs no parent.
        if is_any_key_fld_value_null(&child.record[0], key) {
            continue;
        }
        let Some((place, mut table)) = get_foreign_key_table(thd, parent, &fk.name, false)? else {
            return Err(report_no_referenced_row_error(thd, &share, fk));
        };
        let found = has_parent(thd, child, &mut table, fk);
        give_back(thd, (place, table));
        if !found? {
            return Err(report_no_referenced_row_error(thd, &share, fk));
        }
    }
    Ok(())
}

/// An AUTO_INCREMENT column that is a foreign key gets its number before the check.
fn take_number(thd: &mut Thd, child: &mut Table, fk: &FkInfo, dml: FkDmlType) -> Result<(), Reported> {
    let wanted = child.next_number_field.is_some()
        && child.share.next_number_index as usize == fk.child_key
        && !child.autoinc_field_has_explicit_non_null_value.get()
        && dml == FkDmlType::Insert;
    if !wanted {
        return Ok(());
    }
    let (file, mut cx, records) = child.parts(thd);
    if let Err(error) = cx.update_auto_increment(file, &mut records[0]) {
        return Err(child.print_error(thd, error));
    }
    if thd.first_successful_insert_id_in_cur_stmt == 0 {
        thd.first_successful_insert_id_in_cur_stmt = child.state.insert_id_for_cur_row;
    }
    Ok(())
}

/// `check_parent_fk_ref`
fn has_parent(thd: &mut Thd, child: &Table, parent: &mut Table, fk: &FkInfo) -> Result<bool, Reported> {
    let (c, p) = (&child.share, parent.share.clone());
    let parent_key = parent_key(&p, fk);
    let key = key_copy_fk(
        c,
        &child.record[0],
        &c.keys[fk.child_key],
        &p,
        &p.keys[parent_key],
        true,
    );
    match key {
        Ok(key) => find_row(thd, parent, parent_key, &key, fk.referencing_columns.len()),
        // No parent can have such a value.
        Err(_) => Ok(false),
    }
}

/// `check_all_child_fk_ref`: what becomes of the rows that refer to the one that goes or changes.
pub fn check_all_child_fk_ref(thd: &mut Thd, table: &Table, dml: FkDmlType) -> Result<(), Reported> {
    if !is_referenced_by_foreign_key(&table.share) || skip_foreign_key_checks(thd) {
        return Ok(());
    }
    if thd.in_sub_stmt == 0 {
        thd.slot::<FkTables>().cascade_chain_tables = 0;
    }
    check_all_child(thd, table, dml, &mut ForeignKeyChain::default())
}
