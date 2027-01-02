// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_prepare_create_table and what it calls, but for foreign keys).

//! The columns and keys of a new table, checked and completed.

use super::PRIMARY_KEY_NAME;
use crate::error_handler::FunctionalIndexErrorHandler;
use crate::sql_alter::*;
use crate::table::{NAME_CHAR_LEN, same_ident};
use crate::value_generator::{Source, StatementItems};
use errors::*;
use handler::*;
use item::ItemId;
use parser::KeyType;
use session::sql_mode::MODE_NO_ZERO_DATE;
use session::sql_time::ErrConvString;
use session::{Reported, Severity, Thd};
use std::cmp::Ordering;
use strings::{CharsetInfo, SqlString, my_charset_bin};

/// `parser::BINCMP_FLAG`: `BINARY` at a text type.
const BINCMP_FLAG: u32 = parser::BINCMP_FLAG;
const MAX_FIELD_VARCHARLENGTH: usize = 65535;
/// `MAX_FIELDS`
const MAX_FIELDS: usize = 4096;
const KEY_DEFAULT_PACK_LENGTH: usize = 8;
const MAX_ENUM_VALUES: usize = 65535;
const TABLE_COMMENT_MAXLEN: usize = 2048;
const COLUMN_COMMENT_MAXLEN: usize = 1024;
const INDEX_COMMENT_MAXLEN: usize = 1024;
const CONNECT_STRING_MAXLEN: usize = 1024;

/// What `mysql_prepare_create_table` works with beside the statement.
pub(super) struct Prepare<'a> {
    pub db: &'a str,
    pub table_name: &'a str,
    pub create_info: &'a mut CreateInfo,
    pub alter_info: &'a mut AlterInfo,
    pub items: &'a mut StatementItems,
    pub file: &'a dyn Handler,
    /// How many of the last columns come from a SELECT.
    pub select_field_count: usize,
    /// The keys are those of ALTER TABLE, which may have been too long before.
    pub is_alter: bool,
}

/// `is_blob`, as it counts for keys.
fn is_blob(t: FieldType) -> bool {
    t.is_blob() && t != FieldType::Vector
}

/// `is_phony_blob`: a slip of the time of .frm files that decides the flags of keys.
fn is_phony_blob(t: FieldType, decimals: u32) -> bool {
    matches!(t, FieldType::Newdecimal | FieldType::Double | FieldType::Decimal) && decimals << 8 & 1024 != 0
}

fn blob_length_by_type(t: FieldType) -> usize {
    match t {
        FieldType::TinyBlob => 0xff,
        FieldType::Blob => 0xffff,
        FieldType::MediumBlob => 0xff_ffff,
        FieldType::LongBlob => u32::MAX as usize,
        _ => 0,
    }
}

fn utf8(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// `validate_comment_length`: a comment that is too long is cut, or an error in strict mode.
pub(crate) fn validate_comment_length(
    thd: &mut Thd,
    comment: &mut Vec<u8>,
    max: usize,
    code: u32,
    name: &str,
) -> Result<(), Reported> {
    let text = utf8(comment);
    let Some((end, _)) = text.char_indices().nth(max) else {
        return Ok(());
    };
    let args = [name.into(), max.into()];
    if thd.is_strict_mode() {
        return Err(thd.my_error(code, &args));
    }
    thd.push_warning(Severity::Warning, code, &args);
    comment.truncate(end);
    Ok(())
}

/// A text of the engine that is longer than MySQL keeps.
fn check_string_length(thd: &mut Thd, value: &[u8], what: &str, max: usize) -> Result<(), Reported> {
    if utf8(value).chars().count() > max {
        return Err(thd.my_error(ER_WRONG_STRING_LENGTH, &[value.into(), what.into(), max.into()]));
    }
    Ok(())
}

/// `check_column_name`: a name that no column and no key may have.
pub(super) fn check_column_name(name: &str) -> bool {
    name.is_empty() || name.ends_with(' ') || name.contains('\0') || name.chars().count() > NAME_CHAR_LEN
}

/// The default as a text in the character set of the column; `None` for one that is NULL.
fn default_text(thd: &mut Thd, field: &CreateField) -> Option<Vec<u8>> {
    match field.constant_default.as_ref()? {
        ConstantValue::Null => None,
        ConstantValue::Str(s) => Some(s.as_bytes().to_vec()),
        ConstantValue::Int { value, unsigned: true } => Some((*value as u64).to_string().into()),
        ConstantValue::Int { value, .. } => Some(value.to_string().into()),
        ConstantValue::Real(value) => Some(value.to_string().into()),
        ConstantValue::Decimal(value) => {
            let mut s = SqlString::default();
            strings::my_decimal2string(thd, 0, value, 0, 0, &mut s);
            Some(s.as_bytes().to_vec())
        }
        _ => Some(b"0000-00-00".to_vec()),
    }
}

/// `prepare_set_field`, `prepare_enum_field`
fn prepare_enum_or_set(thd: &mut Thd, field: &mut CreateField) -> Result<(), Reported> {
    field.create_typelib();
    let (cs, is_set) = (field.charset, field.sql_type == FieldType::Set);
    let typelib = field.interval.clone().expect("just made");
    if is_set && let Some(name) = typelib.names.iter().find(|name| name.contains(&b',')) {
        let value = ErrConvString::from_bytes(name, cs);
        let args = ["set".into(), value.as_bytes().into()];
        return Err(thd.my_error(ER_ILLEGAL_VALUE_FOR_TYPE, &args));
    }
    if field.constant_default.is_none() {
        return Ok(());
    }
    let fits = match default_text(thd, field) {
        None => field.flags & NOT_NULL_FLAG == 0,
        Some(value) if is_set => !typelib.find_set(&value, cs).1,
        Some(value) => typelib.find_type2(&value[..cs.lengthsp(&value)], cs) != 0,
    };
    if !fits {
        return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&field.field_name).into()]));
    }
    Ok(())
}

/// `prepare_sp_create_field`: a variable of a stored program.
pub fn prepare_sp_create_field(thd: &mut Thd, field: &mut CreateField) -> Result<(), Reported> {
    match field.sql_type {
        FieldType::Set | FieldType::Enum => prepare_enum_or_set(thd, field)?,
        FieldType::Bit => field.treat_bit_as_char = true,
        t if t.is_numeric() => {
            field.is_unsigned = field.flags & UNSIGNED_FLAG != 0;
            field.is_zerofill = field.flags & ZEROFILL_FLAG != 0;
        }
        _ => {}
    }
    prepare_blob_field(thd, field, true)
}

/// `check_duplicates_in_interval`: how often a value stands twice.
fn check_duplicates_in_interval(thd: &mut Thd, field: &CreateField, what: &str) -> Result<usize, Reported> {
    let typelib = field.interval.clone().expect("the values are there");
    let mut found = 0;
    for (i, name) in typelib.names.iter().enumerate() {
        let later = &typelib.names[i + 1..];
        if !later
            .iter()
            .any(|other| field.charset.strnncoll(other, name, false) == 0)
        {
            continue;
        }
        let value = ErrConvString::from_bytes(name, field.charset);
        let args = [(&field.field_name).into(), value.as_bytes().into(), what.into()];
        if thd.is_strict_mode() {
            return Err(thd.my_error(ER_DUPLICATED_VALUE_IN_TYPE, &args));
        }
        thd.push_warning(Severity::Note, ER_DUPLICATED_VALUE_IN_TYPE, &args);
        found += 1;
    }
    Ok(found)
}

/// `prepare_blob_field`: a text that is too long for its type becomes a blob, outside of strict mode.
fn prepare_blob_field(thd: &mut Thd, field: &mut CreateField, convert_character_set: bool) -> Result<(), Reported> {
    if field.is_array {
        return Ok(());
    }
    let bytes = field.max_display_width_in_bytes();
    if bytes > MAX_FIELD_VARCHARLENGTH && field.flags & BLOB_FLAG == 0 {
        if field.constant_default.is_some() || thd.is_strict_mode() {
            let max = MAX_FIELD_VARCHARLENGTH / field.charset.mbmaxlen as usize;
            return Err(thd.my_error(ER_TOO_BIG_FIELDLENGTH, &[(&field.field_name).into(), max.into()]));
        }
        field.sql_type = get_blob_type_from_length(bytes);
        field.flags |= BLOB_FLAG;
        let (from, to) = if field.charset == my_charset_bin {
            ("VARBINARY", "BLOB")
        } else {
            ("VARCHAR", "TEXT")
        };
        let args = [(&field.field_name).into(), from.into(), to.into()];
        thd.push_warning(Severity::Note, ER_AUTO_CONVERT, &args);
    }
    let sized = matches!(
        field.sql_type,
        FieldType::Blob | FieldType::TinyBlob | FieldType::MediumBlob
    );
    if field.flags & BLOB_FLAG == 0 || !sized {
        return Ok(());
    }
    if field.explicit_display_width() {
        field.sql_type = get_blob_type_from_length(field.max_display_width_in_bytes());
    } else if convert_character_set && field.field.is_some() {
        // All the characters that it could hold still fit.
        let bytes = field.old_char_length as usize * field.charset.mbmaxlen as usize;
        field.sql_type = get_blob_type_from_length(bytes);
    }
    Ok(())
}

/// `get_sql_field_charset`; `field.is_explicit_collation` or a type that implies it tells whether `field.charset` counts.
fn get_sql_field_charset(field: &CreateField, info: &HaCreateInfo) -> &'static CharsetInfo {
    // `CreateField::init` leaves `binary` where MySQL has no character set.
    let given = field.is_explicit_collation
        || field.has_charset
        || field.field.is_some()
        || field.is_field_for_functional_index();
    let cs = if given {
        field.charset
    } else {
        info.default_table_charset.expect("it has been set")
    };
    if field.is_array || cs == my_charset_bin && given {
        return cs;
    }
    if field.sql_type.is_temporal() || field.sql_type == FieldType::Year {
        return my_charset_numeric;
    }
    info.table_charset.unwrap_or(cs)
}

impl Prepare<'_> {
    /// `prepare_pack_create_field`
    fn prepare_pack_create_field(&self, thd: &mut Thd, field: &mut CreateField) -> Result<(), Reported> {
        let table_flags = self.file.table_flags(thd);
        field.is_nullable = field.flags & NOT_NULL_FLAG == 0;
        (field.is_zerofill, field.is_unsigned) = (false, false);
        let name = field.field_name.clone();
        use FieldType as T;
        match field.sql_type {
            T::Geometry if table_flags & HA_CAN_GEOMETRY == 0 => {
                return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["GEOMETRY".into()]));
            }
            T::Enum => {
                check_duplicates_in_interval(thd, field, "ENUM")?;
                if field.interval.as_ref().is_some_and(|i| i.names.len() > MAX_ENUM_VALUES) {
                    return Err(thd.my_error(ER_TOO_BIG_ENUM, &[(&name).into()]));
                }
            }
            T::Set => {
                let twice = check_duplicates_in_interval(thd, field, "SET")?;
                if field.interval.as_ref().is_some_and(|i| i.names.len() - twice > 64) {
                    return Err(thd.my_error(ER_TOO_BIG_SET, &[(&name).into()]));
                }
            }
            T::Date | T::Newdate | T::Time | T::Datetime | T::Time2 | T::Datetime2 | T::Null | T::Bit => {}
            t if t.is_blob() || matches!(t, T::Geometry | T::Json | T::Vector | T::Varchar | T::String) => {}
            _ => {
                field.is_zerofill = field.flags & ZEROFILL_FLAG != 0;
                field.is_unsigned = field.flags & UNSIGNED_FLAG != 0;
            }
        }
        field.pack_length_override = if field.is_array { 4 + 8 } else { 0 };
        Ok(())
    }

    /// `prepare_create_field`: column number `place` of the list. Returns `false` if it took the place of an earlier one of
    /// the same name, which is gone then.
    fn prepare_create_field(
        &mut self,
        thd: &mut Thd,
        place: usize,
        select_field_pos: &mut usize,
    ) -> Result<bool, Reported> {
        let mut field = self.alter_info.create_list[place].clone();
        let name = field.field_name.clone();
        let cs = get_sql_field_charset(&field, &self.create_info.info);
        field.charset = cs;
        if field.flags & BINCMP_FLAG != 0 {
            let Some(binary) = strings::find_default_binary(cs.csname.as_bytes()) else {
                let collation = format!("{}_bin", cs.csname);
                return Err(thd.my_error(ER_UNKNOWN_COLLATION, &[(&collation).into()]));
            };
            field.charset = binary;
            field.flags &= !BINCMP_FLAG;
        }
        // The default is a text of the column's character set, if that has all of its characters.
        let is_text = matches!(
            field.sql_type,
            FieldType::VarString | FieldType::String | FieldType::Set | FieldType::Enum
        );
        if is_text && let Some(ConstantValue::Str(value)) = &field.constant_default {
            let mut converted = SqlString::new(cs);
            if value.charset() != my_charset_bin && value.charset() != cs {
                if converted.copy_converted(value.as_bytes(), value.charset(), cs) != 0 {
                    return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&name).into()]));
                }
                field.constant_default = Some(ConstantValue::Str(converted));
            }
        }
        let has_bit_fields = self.file.table_flags(thd) & HA_CAN_BIT_FIELD != 0;
        let odd_bits = |field: &CreateField| {
            let is_bit = field.sql_type == FieldType::Bit && has_bit_fields;
            if is_bit {
                field.max_display_width_in_codepoints() as u32 & 7
            } else {
                0
            }
        };
        match field.sql_type {
            FieldType::Set | FieldType::Enum => prepare_enum_or_set(thd, &mut field)?,
            FieldType::Bit => field.treat_bit_as_char = !has_bit_fields,
            _ => {}
        }
        prepare_blob_field(thd, &mut field, self.create_info.uses(HA_CREATE_USED_CHARSET))?;
        if check_column_name(&name) {
            return Err(thd.my_error(ER_WRONG_COLUMN_NAME, &[(&name).into()]));
        }
        validate_comment_length(
            thd,
            &mut field.comment,
            COLUMN_COMMENT_MAXLEN,
            ER_TOO_LONG_FIELD_COMMENT,
            &name,
        )?;
        if let Some(srid) = field.srid.filter(|srid| *srid != 0)
            && crate::sql_cmd_srs::acquire(thd, srid)?.is_none()
        {
            return Err(thd.my_error(ER_SRS_NOT_FOUND, &[srid.into()]));
        }
        let count = self.alter_info.create_list.len();
        let mut earlier = self.alter_info.create_list[..place].iter();
        let twice = earlier.position(|other| same_ident(&other.field_name, &name));
        if let Some(dup) = twice {
            let other = self.alter_info.create_list[dup].clone();
            if place < *select_field_pos || dup >= *select_field_pos {
                if other.is_field_for_functional_index() != field.is_field_for_functional_index() {
                    let text = format!("The column name '{name}' is already in use by a hidden column");
                    return Err(thd.my_error(ER_INTERNAL_ERROR, &[(&text).into()]));
                }
                if !other.is_field_for_functional_index() {
                    return Err(thd.my_error(ER_DUP_FIELDNAME, &[(&name).into()]));
                }
            } else {
                // The definition of the list for a column of the SELECT.
                let mut merged = other;
                merged.field_name = name;
                merged.is_explicit_collation = field.is_explicit_collation;
                field = merged;
                self.alter_info.create_list.remove(dup);
                *select_field_pos -= 1;
            }
        }
        let replaced = self.alter_info.create_list.len() < count;
        let varchar = field.sql_type == FieldType::Varchar && self.create_info.info.row_type != RowType::Fixed;
        if field.flags & BLOB_FLAG != 0 || varchar {
            self.create_info.info.table_options |= HA_OPTION_PACK_RECORD;
        }
        self.prepare_pack_create_field(thd, &mut field)?;
        self.create_info.null_bits += odd_bits(&field) + u32::from(field.flags & NOT_NULL_FLAG == 0);
        let place = if replaced { place - 1 } else { place };
        self.alter_info.create_list[place] = field;
        Ok(!replaced)
    }

    /// `add_functional_index_to_create_list`: the hidden generated column behind an expression in a key.
    fn add_functional_index(&mut self, thd: &mut Thd, key: usize, part: usize) -> Result<usize, Reported> {
        let spec = &self.alter_info.key_list[key];
        let expression = spec.columns[part].expression.expect("the caller has seen it");
        if spec.key_type == KeyType::Primary {
            return Err(thd.my_error(ER_FUNCTIONAL_INDEX_PRIMARY_KEY, &[]));
        }
        let key_name = match &spec.name {
            Some(name) => name.clone(),
            None => {
                let used = |name: &str| {
                    let mut names = self.alter_info.key_list.iter().filter_map(|k| k.name.as_deref());
                    names.any(|n| same_ident(n, name))
                };
                let mut name = "functional_index".to_owned();
                let mut count = 2;
                while used(&name) {
                    name = format!("functional_index_{count}");
                    count += 1;
                }
                self.alter_info.key_list[key].name = Some(name.clone());
                name
            }
        };
        if self.items.is_column(expression) {
            return Err(thd.my_error(ER_FUNCTIONAL_INDEX_ON_FIELD, &[]));
        }
        let names = FunctionalIndexErrorHandler::of(thd, &key_name);
        thd.push_internal_handler(names);
        let made = self.functional_index_field(thd, expression, &key_name);
        thd.pop_internal_handler();
        let (expr, mut field) = made?;
        let columns = &self.alter_info.create_list;
        if field.sql_type.is_blob() {
            return Err(thd.my_error(ER_FUNCTIONAL_INDEX_ON_LOB, &[]));
        }
        if columns.is_empty() {
            return Err(thd.my_error(ER_TABLE_MUST_HAVE_A_VISIBLE_COLUMN, &[]));
        }
        // make_functional_index_column_name
        let taken = |name: &str| columns.iter().any(|c| same_ident(&c.field_name, name));
        let name = (0..)
            .map(|count| {
                let suffix = format!("!{part}!{count}");
                let mut name = format!("!hidden!{key_name}");
                let mut end = name.len().min(NAME_CHAR_LEN - suffix.len());
                while !name.is_char_boundary(end) {
                    end -= 1;
                }
                name.truncate(end);
                name + &suffix
            })
            .find(|name| !taken(name))
            .expect("one of the names is free");
        field.field_name.clone_from(&name);
        field.hidden = HiddenType::HiddenSql;
        field.gcol_info = Some(Box::new(ValueGenerator {
            expr,
            stored: false,
            base_columns: Bitmap::new(0),
            named_columns: Bitmap::new(0),
        }));
        // Those columns stand last, in the order of their names.
        let before = |c: &CreateField| {
            let order = strings::my_charset_utf8mb3_general_ci.strcasecmp(name.as_bytes(), c.field_name.as_bytes());
            c.is_field_for_functional_index() && order < 0
        };
        let place = columns.iter().position(before).unwrap_or(columns.len());
        self.alter_info.create_list.insert(place, field);
        self.alter_info.flags |= ALTER_ADD_COLUMN;
        self.alter_info.key_list[key].columns[part].field_name = name;
        Ok(place)
    }

    /// The text of the expression, and the column for its values.
    fn functional_index_field(
        &mut self,
        thd: &mut Thd,
        expression: ItemId,
        key_name: &str,
    ) -> Result<(Vec<u8>, CreateField), Reported> {
        self.items
            .pre_validate(thd, expression, key_name, Source::GeneratedColumn)?;
        if self.items.has_default_function(expression) {
            return Err(thd.my_error(ER_FUNCTIONAL_INDEX_FUNCTION_IS_NOT_ALLOWED, &[key_name.into()]));
        }
        let expr = self.items.print(thd, expression);
        let columns = &self.alter_info.create_list;
        let field = self.items.generate_create_field(thd, expression, columns)?;
        if field.sql_type == FieldType::Json && !field.is_array {
            return Err(thd.my_error(ER_JSON_USED_AS_KEY, &[key_name.into()]));
        }
        Ok((expr, field))
    }

    /// `calculate_field_offsets`: virtual columns stand behind the others.
    fn calculate_field_offsets(&mut self) {
        let mut offset = 0;
        for is_virtual in [false, true] {
            for field in &mut self.alter_info.create_list {
                if field.is_virtual_gcol() == is_virtual {
                    field.offset = offset;
                    offset += field.pack_length(false) as u32;
                }
            }
        }
    }

    /// `count_keys`: which keys are made; those that the server added for a foreign key go when another serves for it.
    fn count_keys(&self, thd: &mut Thd) -> Result<Vec<bool>, Reported> {
        let keys = &self.alter_info.key_list;
        let mut redundant = vec![false; keys.len()];
        for (i, key) in keys.iter().enumerate() {
            for (j, key2) in keys[..i].iter().enumerate() {
                let special = matches!(key2.key_type, KeyType::Spatial | KeyType::Fulltext);
                if key2.is_foreign() || key.is_foreign() || special || redundant[j] || foreign_key_prefix(key, key2) {
                    continue;
                }
                if !key2.generated || key.generated && key.columns.len() < key2.columns.len() {
                    redundant[i] = true;
                } else {
                    redundant[j] = true;
                }
                break;
            }
            let descending = key.columns.iter().any(|c| !c.is_ascending);
            if !redundant[i] && !key.is_foreign() && descending && self.file.table_flags(thd) & HA_DESCENDING_INDEX == 0
            {
                return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["descending indexes".into()]));
            }
        }
        Ok(redundant)
    }

    /// `prepare_key`; `keys` are those before it.
    fn prepare_key(
        &mut self,
        thd: &mut Thd,
        spec: &KeySpec,
        keys: &[Key],
        auto_increment: &mut i32,
    ) -> Result<Key, Reported> {
        let table_flags = self.file.table_flags(thd);
        let max_parts = self.file.max_supported_key_parts().min(MAX_REF_PARTS);
        if spec.columns.len() > max_parts as usize && spec.key_type != KeyType::Spatial {
            return Err(thd.my_error(ER_TOO_MANY_KEY_PARTS, &[max_parts.into()]));
        }
        let exists = |name: &str| keys.iter().any(|k| same_ident(&k.name, name));
        let name = match &spec.name {
            _ if spec.key_type == KeyType::Primary => PRIMARY_KEY_NAME.to_owned(),
            Some(name) => {
                check_ident_length(thd, name)?;
                if is_primary_name(name) {
                    return Err(thd.my_error(ER_WRONG_NAME_FOR_INDEX, &[name.into()]));
                }
                name.clone()
            }
            None => {
                let first = &spec.columns[0].field_name;
                let mut columns = self.alter_info.create_list.iter();
                let Some(field) = columns.find(|c| same_ident(&c.field_name, first)) else {
                    return Err(thd.my_error(ER_KEY_COLUMN_DOES_NOT_EXITS, &[first.into()]));
                };
                make_unique_key_name(&field.field_name, exists)
            }
        };
        if spec.key_type != KeyType::Primary && exists(&name) {
            return Err(thd.my_error(ER_DUP_KEYNAME, &[(&name).into()]));
        }
        if check_column_name(&name) {
            return Err(thd.my_error(ER_WRONG_NAME_FOR_INDEX, &[(&name).into()]));
        }
        let info = &spec.key_create_info;
        let mut comment = info.comment.clone();
        validate_comment_length(
            thd,
            &mut comment,
            INDEX_COMMENT_MAXLEN,
            ER_TOO_LONG_INDEX_COMMENT,
            &name,
        )?;
        let mut key = Key {
            name,
            user_defined_key_parts: spec.columns.len() as u16,
            usable_key_parts: keys.len() as u16,
            is_visible: info.is_visible,
            comment,
            engine_attribute: info.engine_attribute.clone(),
            secondary_engine_attribute: info.secondary_engine_attribute.clone(),
            block_size: match info.block_size {
                0 => self.create_info.info.key_block_size,
                size => size,
            },
            ..Key::default()
        };
        for (is, flag) in [
            (!key.comment.is_empty(), HA_USES_COMMENT),
            (!key.engine_attribute.is_empty(), HA_INDEX_USES_ENGINE_ATTRIBUTE),
            (
                !key.secondary_engine_attribute.is_empty(),
                HA_INDEX_USES_SECONDARY_ENGINE_ATTRIBUTE,
            ),
            (spec.generated, HA_GENERATED_KEY),
            (key.block_size != 0, HA_USES_BLOCK_SIZE),
        ] {
            if is {
                key.flags |= flag;
            }
        }
        match spec.key_type {
            KeyType::Multiple => {}
            KeyType::Fulltext => {
                // shortcut: InnoDB has no FULLTEXT indexes yet; for a temporary table it tells its own reason, until it has them.
                let engine_tells = self.create_info.is_temporary() && self.create_info.hton().name() == "InnoDB";
                if table_flags & HA_CAN_FULLTEXT == 0 && !engine_tells {
                    return Err(thd.my_error(ER_TABLE_CANT_HANDLE_FT, &[]));
                }
                key.flags |= HA_FULLTEXT;
                if info.parser_name.is_some() {
                    key.parser_name.clone_from(&info.parser_name);
                    key.flags |= HA_USES_PARSER;
                }
            }
            KeyType::Spatial => {
                if table_flags & HA_CAN_RTREEKEYS == 0 {
                    return Err(thd.my_error(ER_TABLE_CANT_HANDLE_SPKEYS, &[]));
                }
                if spec.columns.len() != 1 {
                    return Err(thd.my_error(ER_TOO_MANY_KEY_PARTS, &[1.into()]));
                }
                key.flags |= HA_SPATIAL;
            }
            KeyType::Primary | KeyType::Unique => key.flags |= HA_NOSAME,
        }
        key.algorithm = if key.flags & HA_SPATIAL != 0 {
            KeyAlgorithm::Rtree
        } else if key.flags & HA_FULLTEXT != 0 {
            KeyAlgorithm::Fulltext
        } else if info.is_algorithm_explicit && info.algorithm != KeyAlgorithm::Rtree {
            if self.file.is_index_algorithm_supported(info.algorithm) {
                key.is_algorithm_explicit = true;
                info.algorithm
            } else {
                let name = if info.algorithm == KeyAlgorithm::Hash {
                    "HASH"
                } else {
                    "BTREE"
                };
                thd.push_warning(Severity::Note, ER_UNSUPPORTED_INDEX_ALGORITHM, &[name.into()]);
                self.file.get_default_index_algorithm()
            }
        } else if info.is_algorithm_explicit {
            KeyAlgorithm::SeSpecific
        } else {
            self.file.get_default_index_algorithm()
        };
        let mut ft_key_charset = None;
        for column_nr in 0..spec.columns.len() {
            let part = self.prepare_key_column(thd, spec, column_nr, &mut key, auto_increment, &mut ft_key_charset)?;
            key.key_part.push(part);
        }
        key.actual_flags = key.flags;
        let max = self.file.max_supported_key_length().min(MAX_KEY_LENGTH);
        if key.key_length > max && spec.key_type != KeyType::Fulltext {
            let _ = thd.my_error(ER_TOO_LONG_KEY, &[max.into()]);
            thd.check_error()?;
        }
        Ok(key)
    }

    /// `prepare_key_column`
    fn prepare_key_column(
        &mut self,
        thd: &mut Thd,
        spec: &KeySpec,
        column_nr: usize,
        key: &mut Key,
        auto_increment: &mut i32,
        ft_key_charset: &mut Option<&'static CharsetInfo>,
    ) -> Result<KeyPart, Reported> {
        let table_flags = self.file.table_flags(thd);
        let column = &spec.columns[column_nr];
        let name = column.field_name.as_str();
        let seen = |f: &CreateField| column.expression.is_some() || column.is_functional || !f.is_hidden_by_system();
        let mut fields = self.alter_info.create_list.iter();
        let Some(place) = fields.position(|f| seen(f) && same_ident(&f.field_name, name)) else {
            return Err(thd.my_error(ER_KEY_COLUMN_DOES_NOT_EXITS, &[name.into()]));
        };
        let field = &mut self.alter_info.create_list[place];
        let is_functional = field.is_field_for_functional_index();
        if field.masking_policy.is_some() {
            let args = [(&field.field_name).into(), "have an index".into()];
            return Err(thd.my_error(ER_MASKING_POLICY_INCOMPATIBLE_COLUMN_FEATURE, &args));
        }
        let t = field.sql_type;
        if field.is_virtual_gcol() {
            let refused = match spec.key_type {
                KeyType::Fulltext => Some((
                    "Fulltext index on virtual generated column",
                    ER_FULLTEXT_FUNCTIONAL_INDEX,
                )),
                _ if spec.key_type == KeyType::Spatial || t == FieldType::Geometry => {
                    Some(("Spatial index on virtual generated column", ER_SPATIAL_FUNCTIONAL_INDEX))
                }
                KeyType::Primary => Some((
                    "Defining a virtual generated column as primary key",
                    ER_FUNCTIONAL_INDEX_PRIMARY_KEY,
                )),
                _ => None,
            };
            if let Some((what, code)) = refused {
                return Err(if is_functional {
                    thd.my_error(code, &[])
                } else {
                    thd.my_error(ER_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN, &[what.into()])
                });
            }
            if table_flags & HA_CAN_INDEX_VIRTUAL_GENERATED_COLUMN == 0 {
                let args = [
                    self.create_info.hton().name().into(),
                    "Index on virtual generated column".into(),
                ];
                return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &args));
            }
            key.flags |= HA_VIRTUAL_GEN_KEY;
        }
        let refused = match t {
            FieldType::Json if !field.is_array => Some(ER_JSON_USED_AS_KEY),
            FieldType::Vector => Some(ER_NON_SCALAR_USED_AS_KEY),
            _ => None,
        };
        if let Some(code) = refused {
            return Err(thd.my_error(code, &[name.into()]));
        }
        if field.auto_flags & NEXT_NUMBER != 0 && (column_nr == 0 || table_flags & HA_AUTO_PART_KEY != 0) {
            *auto_increment -= 1;
        }
        if spec.columns[..column_nr]
            .iter()
            .any(|c| same_ident(&c.field_name, name))
        {
            return Err(thd.my_error(ER_DUP_FIELDNAME, &[name.into()]));
        }
        let mut column_length;
        if spec.key_type == KeyType::Fulltext {
            let is_text = matches!(t, FieldType::String | FieldType::Varchar) || is_blob(t);
            if !is_text
                || field.charset == my_charset_bin
                || field.charset.mbminlen > 1
                || ft_key_charset.is_some_and(|cs| cs != field.charset)
            {
                return Err(thd.my_error(ER_BAD_FT_COLUMN, &[name.into()]));
            }
            *ft_key_charset = Some(field.charset);
            column_length = usize::from(is_blob(t));
        } else {
            if t == FieldType::Geometry {
                if spec.columns.len() > 1 {
                    return Err(thd.my_error(ER_TOO_MANY_KEY_PARTS, &[1.into()]));
                }
                key.flags |= HA_SPATIAL;
                if spec.key_create_info.is_algorithm_explicit && key.algorithm != KeyAlgorithm::Rtree {
                    let is_hash = spec.key_create_info.algorithm == KeyAlgorithm::Hash;
                    let algorithm = if is_hash { "HASH" } else { "BTREE" };
                    let args = [algorithm.into()];
                    return Err(thd.my_error(ER_INDEX_TYPE_NOT_SUPPORTED_FOR_SPATIAL_INDEX, &args));
                }
                key.algorithm = KeyAlgorithm::Rtree;
            }
            let in_characters = is_blob(t)
                || matches!(
                    t,
                    FieldType::Geometry
                        | FieldType::Json
                        | FieldType::VarString
                        | FieldType::String
                        | FieldType::Varchar
                        | FieldType::Enum
                        | FieldType::Set
                );
            let unit = if in_characters {
                field.charset.mbmaxlen as usize
            } else {
                1
            };
            column_length = column.prefix_length as usize * unit;
            let is_spatial =
                spec.key_type == KeyType::Spatial || key.algorithm == KeyAlgorithm::Rtree || t == FieldType::Geometry;
            if is_spatial {
                let code = match () {
                    () if column_length != 0 => Some(ER_WRONG_SUB_KEY),
                    () if t != FieldType::Geometry => Some(ER_SPATIAL_MUST_HAVE_GEOM_COL),
                    () if key.flags & HA_NOSAME != 0 => Some(ER_SPATIAL_UNIQUE_INDEX),
                    () => None,
                };
                if let Some(code) = code {
                    return Err(thd.my_error(code, &[]));
                }
                if column.is_explicit {
                    let args = ["spatial/fulltext/hash index".into(), "explicit index order".into()];
                    return Err(thd.my_error(ER_WRONG_USAGE, &args));
                }
                if spec.check_for_duplicate_indexes && field.srid.is_none() {
                    let args = [(&field.field_name).into()];
                    thd.push_warning(Severity::Warning, WARN_USELESS_SPATIAL_INDEX, &args);
                }
                column_length = 4 * 8;
            }
            if is_blob(t) {
                if table_flags & HA_CAN_INDEX_BLOBS == 0 {
                    return Err(thd.my_error(ER_BLOB_USED_AS_KEY, &[name.into()]));
                }
                if column_length == 0 {
                    return Err(thd.my_error(ER_BLOB_KEY_WITHOUT_LENGTH, &[name.into()]));
                }
            }
            if spec.key_type == KeyType::Primary {
                let has_default = field.constant_default.is_some()
                    || field.flags & AUTO_INCREMENT_FLAG != 0
                    || field.auto_flags & (DEFAULT_NOW | GENERATED_FROM_EXPRESSION) != 0;
                if !has_default {
                    field.flags |= NO_DEFAULT_VALUE_FLAG;
                }
                if field.flags & EXPLICIT_NULL_FLAG != 0 {
                    return Err(thd.my_error(ER_PRIMARY_CANT_HAVE_NULL, &[]));
                }
            }
            if field.flags & NOT_NULL_FLAG == 0 {
                if spec.key_type == KeyType::Primary {
                    field.flags |= NOT_NULL_FLAG;
                    field.is_nullable = false;
                    self.create_info.null_bits -= 1;
                } else {
                    key.flags |= HA_NULL_PART_KEY;
                    if table_flags & HA_NULL_IN_KEY == 0 {
                        return Err(thd.my_error(ER_NULL_COLUMN_IN_INDEX, &[name.into()]));
                    }
                    if is_spatial {
                        return Err(thd.my_error(ER_SPATIAL_CANT_HAVE_NULL, &[]));
                    }
                }
            }
        }
        let max_part = self.file.max_supported_key_part_length(&self.create_info.info) as usize;
        let max_part = max_part.min(MAX_KEY_LENGTH as usize);
        let max_key = self.file.max_supported_key_length().min(MAX_KEY_LENGTH) as usize;
        let whole = field.key_length();
        let mut length = whole;
        let too_long = |thd: &mut Thd, length: &mut usize, is_unique: bool, mbmaxlen: usize| {
            if is_unique {
                let _ = thd.my_error(ER_TOO_LONG_KEY, &[(*length).into()]);
            } else {
                thd.push_warning(Severity::Warning, ER_TOO_LONG_KEY, &[(*length).into()]);
                *length -= *length % mbmaxlen;
            }
            thd.check_error()
        };
        let is_unique = spec.key_type != KeyType::Multiple;
        let mbmaxlen = field.charset.mbmaxlen as usize;
        if column_length != 0 {
            if is_blob(t) {
                length = column_length;
                let max_field = blob_length_by_type(t);
                if length > max_field || length > max_key || length > max_part {
                    length = max_key.min(max_part).min(max_field);
                    too_long(thd, &mut length, is_unique, mbmaxlen)?;
                }
            } else if t != FieldType::Geometry
                && column_length != length
                && (column_length > length
                    || !t.can_have_key_part()
                    || table_flags & HA_NO_PREFIX_CHAR_KEYS != 0 && key.flags & HA_NOSAME != 0)
            {
                return Err(thd.my_error(ER_WRONG_SUB_KEY, &[]));
            } else if table_flags & HA_NO_PREFIX_CHAR_KEYS == 0 {
                length = column_length;
            }
        } else if length == 0 {
            if is_functional && let Some(expression) = column.expression {
                let text = self.items.print(thd, expression);
                return Err(thd.my_error(ER_WRONG_KEY_COLUMN_FUNCTIONAL_INDEX, &[(&text).into()]));
            }
            return Err(thd.my_error(ER_WRONG_KEY_COLUMN, &[name.into()]));
        }
        if length > max_part && spec.key_type != KeyType::Fulltext {
            length = max_part;
            if is_unique
                && self.is_alter
                && self.alter_info.flags & ALTER_OPTIONS != 0
                && self.create_info.uses(HA_CREATE_USED_CHARSET)
            {
                let args = [
                    (&field.field_name).into(),
                    self.table_name.into(),
                    spec.name.as_deref().unwrap_or("").into(),
                    length.into(),
                ];
                return Err(thd.my_error(ER_COLUMN_CHANGE_SIZE, &args));
            }
            too_long(thd, &mut length, is_unique, mbmaxlen)?;
        }
        let made = field.make_field(FieldPlace::default());
        let mut part = KeyPart::init_from_field(made.as_ref().expect("a type of a column"));
        part.field_index = place as u16;
        part.offset = field.offset;
        part.length = length as u16;
        part.store_length = part.length;
        part.key_part_flag = 0;
        if !column.is_ascending {
            part.key_part_flag |= HA_REVERSE_SORT;
        }
        let options = self.create_info.info.table_options;
        let packable = matches!(t, FieldType::String | FieldType::Varchar) || is_blob(t);
        if self.create_info.hton().flags() & HTON_SUPPORTS_PACKED_KEYS != 0
            && options & HA_OPTION_NO_PACK_KEYS == 0
            && length >= KEY_DEFAULT_PACK_LENGTH
            && (packable || is_phony_blob(t, field.decimals))
        {
            let first_blob = column_nr == 0 && (is_blob(t) || is_phony_blob(t, field.decimals));
            key.flags |= if first_blob || t == FieldType::Varchar {
                HA_BINARY_PACK_KEY
            } else {
                HA_PACK_KEY
            };
        }
        if spec.key_type != KeyType::Fulltext && length != whole {
            key.flags |= HA_KEY_HAS_PART_KEY_SEG;
            part.key_part_flag |= HA_PART_KEY_SEG;
        }
        key.key_length += length as u32;
        Ok(part)
    }

    /// `check_duplicate_key`: a key that does what another does already.
    fn check_duplicate_key(&self, thd: &mut Thd, key: &Key, keys: &[Key]) -> Result<(), Reported> {
        // `HA_KEYFLAG_MASK`
        const MASK: u32 = HA_NOSAME
            | HA_PACK_KEY
            | HA_AUTO_KEY
            | HA_BINARY_PACK_KEY
            | HA_FULLTEXT
            | HA_UNIQUE_CHECK
            | HA_SPATIAL
            | HA_NULL_ARE_EQUAL
            | HA_GENERATED_KEY;
        let same = |k: &&Key| {
            k.flags & HA_GENERATED_KEY == 0
                && key.flags & MASK == k.flags & MASK
                && k.name != PRIMARY_KEY_NAME
                && key.algorithm == k.algorithm
                && key.key_part.len() == k.key_part.len()
                && key.key_part.iter().zip(&k.key_part).all(|(a, b)| {
                    (a.length, a.field_index, a.key_part_flag) == (b.length, b.field_index, b.key_part_flag)
                })
        };
        if keys.iter().any(|k| same(&k)) {
            let args = [(&key.name).into(), self.db.into(), self.table_name.into()];
            thd.push_warning(Severity::Warning, ER_DUP_INDEX, &args);
            thd.check_error()?;
        }
        Ok(())
    }

    /// `mysql_prepare_create_table` up to the foreign keys: the keys in the order in which the table has them.
    pub fn prepare(&mut self, thd: &mut Thd) -> Result<Vec<Key>, Reported> {
        let info = &mut self.create_info.info;
        check_string_length(thd, &info.connect_string, "CONNECTION", CONNECT_STRING_MAXLEN)?;
        check_string_length(thd, &info.compress, "COMPRESSION", TABLE_COMMENT_MAXLEN)?;
        check_string_length(thd, &info.encrypt_type, "ENCRYPTION", TABLE_COMMENT_MAXLEN)?;
        let code = ER_TOO_LONG_TABLE_COMMENT;
        validate_comment_length(thd, &mut info.comment, TABLE_COMMENT_MAXLEN, code, self.table_name)?;
        if self.alter_info.create_list.len() > MAX_FIELDS {
            return Err(thd.my_error(ER_TOO_MANY_FIELDS, &[]));
        }
        for (name, rows) in [("max_rows", &mut info.max_rows), ("min_rows", &mut info.min_rows)] {
            let max = u64::from(u32::MAX);
            if *rows > max {
                let args = [name.into(), (*rows).into(), 0u64.into(), max.into(), max.into()];
                thd.push_warning(Severity::Warning, ER_VALUE_OUT_OF_RANGE, &args);
                *rows = max;
            }
        }
        if info.row_type == RowType::Dynamic {
            info.table_options |= HA_OPTION_PACK_RECORD;
        }
        self.create_info.null_bits = 0;
        let mut select_field_pos = self.alter_info.create_list.len() - self.select_field_count;
        let mut place = 0;
        while place < self.alter_info.create_list.len() {
            place += usize::from(self.prepare_create_field(thd, place, &mut select_field_pos)?);
        }
        for key in 0..self.alter_info.key_list.len() {
            for part in 0..self.alter_info.key_list[key].columns.len() {
                let column = &self.alter_info.key_list[key].columns[part];
                let is_there = |f: &CreateField| same_ident(&f.field_name, &column.field_name);
                if column.expression.is_none() || self.alter_info.create_list.iter().any(is_there) {
                    continue;
                }
                let place = self.add_functional_index(thd, key, part)?;
                let mut none = usize::MAX;
                self.prepare_create_field(thd, place, &mut none)?;
            }
        }
        self.calculate_field_offsets();
        let table_flags = self.file.table_flags(thd);
        let columns = &self.alter_info.create_list;
        let mut auto_increment = columns.iter().filter(|f| f.auto_flags & NEXT_NUMBER != 0).count() as i32;
        let is_long = |f: &CreateField| {
            let t = f.sql_type;
            t.is_blob() || matches!(t, FieldType::Geometry | FieldType::Json | FieldType::Vector) || f.is_array
        };
        let code = match () {
            () if auto_increment > 1 => Some(ER_WRONG_AUTO_KEY),
            () if auto_increment > 0 && table_flags & HA_NO_AUTO_INCREMENT != 0 => {
                Some(ER_TABLE_CANT_HANDLE_AUTO_INCREMENT)
            }
            () if columns.iter().any(is_long) && table_flags & HA_NO_BLOBS != 0 => Some(ER_TABLE_CANT_HANDLE_BLOB),
            () => None,
        };
        if let Some(code) = code {
            return Err(thd.my_error(code, &[]));
        }
        let redundant = self.count_keys(thd)?;
        let specs: Vec<KeySpec> = self
            .alter_info
            .key_list
            .iter()
            .zip(&redundant)
            .filter(|(key, redundant)| !*redundant && !key.is_foreign())
            .map(|(key, _)| key.clone())
            .collect();
        // Foreign keys are told by their list, which keeps only what counts.
        let mut left = redundant.iter();
        self.alter_info
            .key_list
            .retain(|_| !left.next().copied().unwrap_or(false));
        let max_keys = self.file.max_supported_keys().min(MAX_KEY);
        if specs.len() > max_keys as usize {
            return Err(thd.my_error(ER_TOO_MANY_KEYS, &[max_keys.into()]));
        }
        let mut keys: Vec<Key> = Vec::with_capacity(specs.len());
        let mut to_check = Vec::new();
        let mut primary_key = false;
        for spec in &specs {
            if spec.key_type == KeyType::Primary {
                if primary_key {
                    return Err(thd.my_error(ER_MULTIPLE_PRI_KEY, &[]));
                }
                primary_key = true;
            }
            let key = self.prepare_key(thd, spec, &keys, &mut auto_increment)?;
            if spec.check_for_duplicate_indexes && !spec.generated && spec.key_type != KeyType::Primary {
                to_check.push(keys.len());
            }
            keys.push(key);
        }
        for &i in &to_check {
            self.check_duplicate_key(thd, &keys[i], &keys[..i])?;
        }
        if !primary_key {
            self.check_primary_key(thd, &keys)?;
        }
        if auto_increment > 0 {
            return Err(thd.my_error(ER_WRONG_AUTO_KEY, &[]));
        }
        keys.sort_by(sort_keys);
        Ok(keys)
    }

    /// `sql_require_primary_key`, `check_promoted_index`
    fn check_primary_key(&self, thd: &mut Thd, keys: &[Key]) -> Result<(), Reported> {
        let table_flags = self.file.table_flags(thd);
        let unique = |k: &&Key| k.flags & HA_NOSAME != 0 && k.flags & HA_NULL_PART_KEY == 0;
        let is_candidate = |k: &Key| {
            unique(&k)
                && k.flags & HA_VIRTUAL_GEN_KEY == 0
                && k.key_part.iter().all(|p| p.key_part_flag & HA_PART_KEY_SEG == 0)
        };
        if thd.variables.sql_require_primary_key
            && !thd.is_bootstrap_system_thread()
            && table_flags & (HA_BINLOG_ROW_CAPABLE | HA_BINLOG_STMT_CAPABLE) != 0
            && !keys.iter().any(is_candidate)
        {
            return Err(thd.my_error(ER_TABLE_WITHOUT_PK, &[]));
        }
        match keys.iter().find(unique) {
            Some(key) if !key.is_visible => Err(thd.my_error(ER_PK_INDEX_CANT_BE_INVISIBLE, &[])),
            None if table_flags & HA_REQUIRE_PRIMARY_KEY != 0 => Err(thd.my_error(ER_REQUIRES_PRIMARY_KEY, &[])),
            _ => Ok(()),
        }
    }

    /// The end of `mysql_prepare_create_table`, behind the foreign keys.
    pub fn finish(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let columns = &self.alter_info.create_list;
        if thd.variables.sql_mode & MODE_NO_ZERO_DATE != 0 && !thd.variables.explicit_defaults_for_timestamp {
            let zero = |f: &&CreateField| {
                f.constant_default.is_none()
                    && f.gcol_info.is_none()
                    && f.sql_type.is_timestamp()
                    && f.flags & NOT_NULL_FLAG != 0
                    && f.auto_flags & DEFAULT_NOW == 0
            };
            if let Some(field) = columns.iter().find(zero) {
                return Err(thd.my_error(ER_INVALID_DEFAULT, &[(&field.field_name).into()]));
            }
        }
        if !columns.iter().any(|f| f.hidden == HiddenType::Visible) {
            return Err(thd.my_error(ER_TABLE_MUST_HAVE_A_VISIBLE_COLUMN, &[]));
        }
        if self.create_info.info.table_options & HA_OPTION_PACK_RECORD == 0 {
            self.create_info.null_bits += 1;
        }
        let start = self.create_info.null_bits.div_ceil(8);
        let end = |f: &CreateField| start + f.offset + f.pack_length(false) as u32;
        let length = columns.iter().map(end).max().unwrap_or(0).max(start);
        let max = self.file.max_supported_record_length();
        if length > max {
            return Err(thd.my_error(ER_TOO_BIG_ROWSIZE, &[max.into()]));
        }
        // What opening the new table asks of the engine.
        let flags = self.file.table_flags(thd);
        let columns = &self.alter_info.create_list;
        let refused = if columns.iter().any(|c| c.gcol_info.is_some()) && flags & HA_GENERATED_COLUMNS == 0 {
            Some(ER_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN)
        } else if columns.iter().any(|c| c.default_val_expr.is_some()) && flags & HA_SUPPORTS_DEFAULT_EXPRESSION == 0 {
            Some(ER_UNSUPPORTED_ACTION_ON_DEFAULT_VAL_GENERATED)
        } else {
            None
        };
        match refused {
            Some(code) => Err(thd.my_error(code, &["Specified storage engine".into()])),
            None => Ok(()),
        }
    }
}

/// `make_unique_key_name`
fn make_unique_key_name(field_name: &str, exists: impl Fn(&str) -> bool) -> String {
    if !exists(field_name) && !is_primary_name(field_name) {
        return field_name.into();
    }
    // `NAME_CHAR_LEN - 4` bytes
    let mut end = field_name.len().min(NAME_CHAR_LEN + 1 - 4);
    while !field_name.is_char_boundary(end) {
        end -= 1;
    }
    let mut names = (2..100).map(|i| format!("{}_{i}", &field_name[..end]));
    names
        .find(|name| !exists(name))
        .unwrap_or_else(|| "not_specified".into())
}

/// `sort_keys`: unique ones first, among them the primary key and those without NULL, then by their number.
fn sort_keys(a: &Key, b: &Key) -> Ordering {
    let has = |key: &Key, flag: u32| key.flags & flag != 0;
    let mut order = has(b, HA_NOSAME).cmp(&has(a, HA_NOSAME));
    if has(a, HA_NOSAME) && has(b, HA_NOSAME) {
        order = order
            .then(has(a, HA_NULL_PART_KEY).cmp(&has(b, HA_NULL_PART_KEY)))
            .then((b.name == PRIMARY_KEY_NAME).cmp(&(a.name == PRIMARY_KEY_NAME)))
            .then(has(a, HA_KEY_HAS_PART_KEY_SEG).cmp(&has(b, HA_KEY_HAS_PART_KEY_SEG)));
    }
    order
        .then(has(a, HA_FULLTEXT).cmp(&has(b, HA_FULLTEXT)))
        .then(has(a, HA_VIRTUAL_GEN_KEY).cmp(&has(b, HA_VIRTUAL_GEN_KEY)))
        .then(a.usable_key_parts.cmp(&b.usable_key_parts))
}
