// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd_table_share.cc, sql/default_values.cc, sql/table.cc (setup_key_part_field, add_pk_parts_to_sk).

//! How a table lies in its records and keys: `TableShare::from_definition`. The dictionary's objects, or the columns of CREATE TABLE, are
//! turned into a `TableDefinition` by who has them; all that follows from it is computed here.

use crate::*;
use session::{Reported, Thd};
use std::borrow::Cow;
use strings::MY_CS_BINSORT;

/// A column: `dd::Column`.
#[derive(Clone, Debug, Default)]
pub struct ColumnDefinition<'a> {
    pub field: FieldDefinition<'a>,
    /// The default value as it stands in the record, the odd bits of a BIT behind it; `None` is NULL.
    pub default_value: Option<Cow<'a, [u8]>>,
    pub has_no_default: bool,
    pub gcol_info: Option<Box<ValueGenerator>>,
    pub default_val_expr: Option<Box<ValueGenerator>>,
    pub masking_policy: Option<Box<str>>,
    pub comment: &'a [u8],
    pub hidden: HiddenType,
    /// `NOT SECONDARY`
    pub not_secondary: bool,
    /// `STORAGE`, `COLUMN_FORMAT`: `ha_storage_media`, `column_format_type`
    pub storage: u32,
    pub column_format: u32,
    pub engine_attribute: &'a [u8],
    pub secondary_engine_attribute: &'a [u8],
}

/// A part of a key: `dd::Index_element`.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyElement {
    /// The number of the column.
    pub column: u16,
    /// Bytes of the value, or of its prefix, as `CreateField::key_length` counts them.
    pub length: u32,
    pub descending: bool,
}

/// `dd::Index::enum_index_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexType {
    Primary,
    Unique,
    #[default]
    Multiple,
    Fulltext,
    Spatial,
}

/// A key: `dd::Index`.
#[derive(Clone, Debug, Default)]
pub struct KeyDefinition {
    pub name: String,
    pub index_type: IndexType,
    pub algorithm: KeyAlgorithm,
    pub is_algorithm_explicit: bool,
    pub is_visible: bool,
    pub is_generated: bool,
    /// The option `flags`: `HA_PACK_KEY`, …
    pub flags: u32,
    pub elements: Vec<KeyElement>,
    pub block_size: Option<u32>,
    pub parser_name: Option<String>,
    pub comment: Vec<u8>,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

/// `prepare_default_value`: the default value of a column of CREATE TABLE, and `ER_INVALID_DEFAULT` if it does not fit.
pub fn prepare_default_value(thd: &mut Thd, column: &CreateField) -> Result<Option<Vec<u8>>, Reported> {
    let place = FieldPlace {
        offset: 2,
        ..FieldPlace::default()
    };
    let field = column.make_field(place).expect("a type of a column");
    // An array is longer as a field than its column says.
    let length = column.pack_length(false).max(field.pack_length() as usize);
    let mut row = Record::new(2 + length, 1);
    if column.flags & NOT_NULL_FLAG == 0 {
        field.set_null(thd, &mut row);
    }
    if let Some(value) = &column.constant_default {
        let status = match value {
            // `save_in_field` with NULL: a NOT NULL column refuses it.
            ConstantValue::Null if !field.is_nullable() => TypeConversionStatus::ErrNullConstraintViolation,
            value => field.store_constant(thd, &mut row, value),
        };
        let fits = matches!(
            status,
            TypeConversionStatus::Ok | TypeConversionStatus::NoteTimeTruncated | TypeConversionStatus::NoteTruncated
        );
        if !fits {
            thd.da().reset_status();
            return Err(thd.my_error(errors::ER_INVALID_DEFAULT, &[(&field.field_name).into()]));
        }
        if status != TypeConversionStatus::Ok {
            thd.check_error()?;
        }
    } else if field.real_type() == FieldType::Enum && column.flags & NOT_NULL_FLAG != 0 {
        field.set_notnull(&mut row);
        field.store_type(&mut row, 1);
    } else {
        let _ = field.reset(&mut row);
    }
    if field.is_null(&row) {
        return Ok(None);
    }
    let mut value = row.buf[2..2 + column.pack_length(false)].to_vec();
    if let FieldKind::Bit { bit_len: 1.., .. } = field.kind {
        value.push(field.bit_odd_bits(&row));
    }
    Ok(Some(value))
}

impl<'a> ColumnDefinition<'a> {
    /// The column as CREATE TABLE has it. `is_suitable`, `has_no_default` and the like are the dictionary's afterwards.
    pub fn from_create_field(thd: &mut Thd, column: &'a CreateField) -> Result<ColumnDefinition<'a>, Reported> {
        Ok(ColumnDefinition {
            field: column.definition(),
            default_value: prepare_default_value(thd, column)?.map(Cow::Owned),
            has_no_default: column.flags & NO_DEFAULT_VALUE_FLAG != 0,
            gcol_info: column.gcol_info.clone(),
            default_val_expr: column.default_val_expr.clone(),
            masking_policy: column.masking_policy.clone(),
            comment: &column.comment,
            hidden: column.hidden,
            not_secondary: column.flags & NOT_SECONDARY_FLAG != 0,
            storage: column.flags >> FIELD_FLAGS_STORAGE_MEDIA & 3,
            column_format: column.flags >> FIELD_FLAGS_COLUMN_FORMAT & 3,
            engine_attribute: &column.engine_attribute,
            secondary_engine_attribute: &column.secondary_engine_attribute,
        })
    }

    fn is_virtual(&self) -> bool {
        self.gcol_info.as_ref().is_some_and(|g| !g.stored)
    }

    /// `column_preamble_bits`: the bits before the values that belong to it, for NULL and the odd bits of a BIT.
    fn preamble_bits(&self) -> u32 {
        let odd = self.field.field_type == FieldType::Bit && !self.field.treat_bit_as_char;
        u32::from(self.field.is_nullable) + if odd { self.field.field_length & 7 } else { 0 }
    }

    /// `column_pack_length`
    fn pack_length(&self) -> u32 {
        let def = &self.field;
        if def.is_array {
            return calc_pack_length(FieldType::Json, 0);
        }
        let elements = def.interval.as_ref().map_or(0, |i| i.names.len());
        calc_pack_length_dd(
            def.field_type,
            def.field_length,
            elements,
            def.treat_bit_as_char,
            def.decimals,
            def.is_unsigned,
        )
    }
}

/// The next free place in a record that is laid out from left to right.
struct Layout {
    place: FieldPlace,
}

impl Layout {
    fn add(&mut self, share: &mut TableShare, column: ColumnDefinition, index: usize, thd: &Thd) -> Field {
        let bits = column.preamble_bits();
        let auto_flags = column.field.auto_flags;
        let mut field = make_field(&column.field, self.place).expect("the dictionary has only types of columns");
        field.field_index = index as u16;
        (field.db_name, field.table_name) = (share.db.as_str().into(), share.table_name.as_str().into());
        field.gcol_info = column.gcol_info;
        field.default_val_expr = column.default_val_expr;
        field.masking_policy = column.masking_policy;
        field.comment = column.comment.to_vec();
        field.hidden = column.hidden;
        field.engine_attribute = column.engine_attribute.to_vec();
        field.secondary_engine_attribute = column.secondary_engine_attribute.to_vec();
        field.flags |= column.storage << FIELD_FLAGS_STORAGE_MEDIA | column.column_format << FIELD_FLAGS_COLUMN_FORMAT;
        if column.has_no_default {
            field.flags |= NO_DEFAULT_VALUE_FLAG;
        }
        if column.not_secondary {
            field.flags |= NOT_SECONDARY_FLAG;
        }
        share.vfields += u32::from(field.gcol_info.is_some());
        share.masking_policy_field_count += u32::from(field.masking_policy.is_some());
        share.gen_def_field_count += u32::from(auto_flags & GENERATED_FROM_EXPRESSION != 0);
        if auto_flags & NEXT_NUMBER != 0 {
            share.found_next_number_field = Some(index as u16);
        }
        let row = &mut share.default_values;
        let length = field.pack_length_in_rec() as usize;
        match &column.default_value {
            None => {
                let _ = field.reset(row);
                field.set_null(thd, row);
            }
            Some(value) => {
                let at = field.offset as usize;
                row.buf[at..at + length].copy_from_slice(&value[..length]);
                if let Some(&odd_bits) = value.get(length) {
                    field.bit_set_odd_bits(row, odd_bits);
                }
            }
        }
        let bit = u32::from(self.place.null_bit) + bits;
        self.place.null_offset += bit >> 3;
        self.place.null_bit = (bit & 7) as u8;
        self.place.offset += length as u32;
        self.place.blob_index += u16::from(field.is_blob());
        field
    }
}

/// `is_suitable_for_primary_key`: all of a column that is never NULL.
fn is_suitable_for_primary_key(part: &KeyPart, field: &Field) -> bool {
    if field.is_virtual_gcol() || field.is_nullable() {
        return false;
    }
    let blob = field.field_type() == FieldType::Blob && field.field_length == part.length.into();
    blob || field.key_length() == part.length.into()
}

impl KeyDefinition {
    /// `fill_index_from_dd`, `fill_index_elements_from_dd`
    fn make_key(&self, share: &TableShare) -> Key {
        let mut flags = match self.index_type {
            IndexType::Primary | IndexType::Unique => HA_NOSAME,
            IndexType::Multiple => 0,
            IndexType::Fulltext => HA_FULLTEXT,
            IndexType::Spatial => HA_SPATIAL,
        };
        let packed_keys = share.engine_has(HTON_SUPPORTS_PACKED_KEYS);
        flags |= self.flags
            & if packed_keys {
                !0
            } else {
                !(HA_PACK_KEY | HA_BINARY_PACK_KEY)
            };
        for (is, flag) in [
            (self.is_generated, HA_GENERATED_KEY),
            (self.block_size.is_some(), HA_USES_BLOCK_SIZE),
            (self.parser_name.is_some(), HA_USES_PARSER),
            (!self.comment.is_empty(), HA_USES_COMMENT),
            (!self.engine_attribute.is_empty(), HA_INDEX_USES_ENGINE_ATTRIBUTE),
            (
                !self.secondary_engine_attribute.is_empty(),
                HA_INDEX_USES_SECONDARY_ENGINE_ATTRIBUTE,
            ),
        ] {
            if is {
                flags |= flag;
            }
        }
        let mut key_part = Vec::with_capacity(self.elements.len());
        for element in &self.elements {
            let field = &share.fields[element.column as usize];
            let mut part = KeyPart::init_from_field(field);
            part.length = element.length as u16;
            part.store_length = part.length;
            part.bin_cmp = !matches!(field.real_type(), FieldType::Varchar | FieldType::String)
                || field.charset.state & MY_CS_BINSORT != 0;
            if element.descending {
                part.key_part_flag |= HA_REVERSE_SORT;
            }
            if field.is_array() {
                flags |= HA_MULTI_VALUED_KEY;
            }
            key_part.push(part);
        }
        Key {
            name: self.name.clone(),
            flags,
            actual_flags: flags,
            user_defined_key_parts: key_part.len() as u16,
            usable_key_parts: 0,
            key_part,
            key_length: self.elements.iter().map(|e| e.length).sum(),
            algorithm: self.algorithm,
            is_algorithm_explicit: self.is_algorithm_explicit,
            is_visible: self.is_visible,
            block_size: self.block_size.unwrap_or(0),
            parser_name: self.parser_name.clone(),
            comment: self.comment.clone(),
            engine_attribute: self.engine_attribute.clone(),
            secondary_engine_attribute: self.secondary_engine_attribute.clone(),
        }
    }
}

impl TableShare {
    /// `open_table_def`: fields, keys and the row of defaults of a table, from what the caller has put into `self`: names, engine, options and
    /// the properties of the table. Columns that only the engine sees are not among `columns`.
    pub fn from_definition(
        mut self,
        thd: &mut Thd,
        columns: Vec<ColumnDefinition>,
        keys: &[KeyDefinition],
    ) -> Result<TableShare, Reported> {
        let file = self.db_type.create_handler(self.partitioned);
        self.db_options_in_use = self.db_create_options;
        self.prepare_record(&columns, &*file);
        self.fill_columns(thd, columns);
        for (i, key) in keys.iter().enumerate() {
            let key = key.make_key(&self);
            let has_srid = |p: &KeyPart| match self.fields[p.field_index as usize].kind {
                FieldKind::Geometry { srid, .. } => srid.is_some(),
                _ => false,
            };
            // `is_spatial_index_usable`: only with one reference system for all values.
            if key.is_visible && (key.flags & HA_SPATIAL == 0 || key.key_part.iter().all(has_srid)) {
                self.visible_indexes |= 1 << i;
            }
            self.keys_in_use |= 1 << i;
            self.keys.push(key);
        }
        self.prepare_share(thd, &*file)?;
        thd.shared.status.opened_shares.add(1);
        Ok(self)
    }

    /// `find_record_length`, `prepare_default_value_buffer_and_table_share`: the lengths, and the bits of the preamble that belong to nobody.
    fn prepare_record(&mut self, columns: &[ColumnDefinition], file: &dyn Handler) {
        let pack_record = self.db_create_options & HA_OPTION_PACK_RECORD != 0;
        let bits = columns.iter().map(ColumnDefinition::preamble_bits).sum::<u32>() + u32::from(!pack_record);
        self.null_fields = columns.iter().filter(|c| c.field.is_nullable).count() as u32;
        self.null_bytes = bits.div_ceil(8);
        self.last_null_bit_pos = bits & 7;
        let values: u32 = columns.iter().map(ColumnDefinition::pack_length).sum();
        self.reclength = (self.null_bytes + values).max(file.min_record_length(self.db_create_options));
        self.stored_rec_length = self.reclength;
        self.rec_buff_length = (self.reclength + 1 + file.extra_rec_buf_length()).next_multiple_of(8);
        let is_blob = |c: &&ColumnDefinition| {
            let t = c.field.field_type;
            t.is_blob() || matches!(t, FieldType::Json | FieldType::Geometry | FieldType::Vector) || c.field.is_array
        };
        self.blob_fields = columns.iter().filter(is_blob).count() as u16;
        self.default_values = self.new_record();
        // `set_pack_record_and_unused_preamble_bits`
        let buf = &mut self.default_values.buf;
        if !pack_record {
            buf[0] |= 1;
        }
        if self.last_null_bit_pos > 0 {
            buf[self.null_bytes as usize - 1] |= !((1u32 << self.last_null_bit_pos) - 1) as u8;
        }
    }

    /// `fill_columns_from_dd`: virtual columns stand behind all others, whatever their number.
    fn fill_columns(&mut self, thd: &mut Thd, columns: Vec<ColumnDefinition>) {
        let mut layout = Layout {
            place: FieldPlace {
                offset: self.null_bytes,
                null_offset: 0,
                null_bit: u8::from(self.db_create_options & HA_OPTION_PACK_RECORD == 0),
                blob_index: 0,
            },
        };
        let mut fields: Vec<Option<Field>> = Vec::new();
        fields.resize_with(columns.len(), || None);
        let mut later = Vec::new();
        for (i, column) in columns.into_iter().enumerate() {
            if column.is_virtual() {
                later.push((i, column));
            } else {
                fields[i] = Some(layout.add(self, column, i, thd));
            }
        }
        if !later.is_empty() {
            self.stored_rec_length = self.stored_rec_length.min(layout.place.offset);
        }
        for (i, column) in later {
            fields[i] = Some(layout.add(self, column, i, thd));
        }
        self.fields = fields.into_iter().flatten().collect();
    }

    /// `prepare_share`: what the keys are to their columns, and which is the primary key.
    fn prepare_share(&mut self, thd: &mut Thd, file: &dyn Handler) -> Result<(), Reported> {
        self.system = self.max_rows == 1 && self.min_rows == 1 && self.keys.is_empty();
        let use_extended_sk = self.engine_has(HTON_SUPPORTS_EXTENDED_KEYS);
        let flags = file.table_flags(thd);
        let pk_in_index = flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0;
        let named = self
            .keys
            .iter()
            .position(|key| key.name.eq_ignore_ascii_case("PRIMARY"));
        let mut primary_key = named.map_or(MAX_KEY, |i| i as u32);
        for i in 0..self.keys.len() as u32 {
            let mut key = std::mem::take(&mut self.keys[i as usize]);
            if primary_key >= MAX_KEY && key.flags & HA_NOSAME != 0 {
                let suitable = |p: &KeyPart| is_suitable_for_primary_key(p, &self.fields[p.field_index as usize]);
                if key.key_part.iter().all(suitable) {
                    primary_key = i;
                }
            }
            for part in &mut key.key_part {
                let field = &self.fields[part.field_index as usize];
                if field.is_nullable() {
                    part.store_length += HA_KEY_NULL_LENGTH;
                    key.flags |= HA_NULL_PART_KEY;
                    key.key_length += u32::from(HA_KEY_NULL_LENGTH);
                }
                if key::has_length_bytes(field) {
                    part.store_length += HA_KEY_BLOB_LENGTH;
                    key.key_length += u32::from(HA_KEY_BLOB_LENGTH);
                }
                if field.is_virtual_gcol() {
                    key.flags |= HA_VIRTUAL_GEN_KEY;
                }
            }
            for part in 0..key.key_part.len() {
                self.keys[i as usize] = key;
                self.setup_key_part_field(file, primary_key, i, part, true);
                key = std::mem::take(&mut self.keys[i as usize]);
                self.finish_key_part(&mut key, part, i, primary_key, pk_in_index);
            }
            key.actual_flags = key.flags;
            self.keys[i as usize] = key;
            if primary_key < MAX_KEY && i != primary_key && pk_in_index {
                self.add_pk_parts_to_sk(file, i, primary_key, use_extended_sk);
            }
            let key = &self.keys[i as usize];
            let parts = u32::from(key.user_defined_key_parts);
            self.max_key_length = self.max_key_length.max(key.key_length + parts);
            self.total_key_length += key.key_length;
            if key.flags & HA_NOSAME != 0 || flags & HA_ANY_INDEX_MAY_BE_UNIQUE != 0 {
                self.max_unique_length = self.max_unique_length.max(key.key_length);
            }
        }
        self.primary_key = primary_key;
        if let Some(key) = self.keys.get(primary_key as usize)
            && let [part] = key.user_parts()
            && self.fields[part.field_index as usize].result_type() == ItemResult::Int
        {
            self.rowid_field_offset = part.field_index + 1;
        }
        self.make_prefix_fields();
        if let Some(number) = self.found_next_number_field {
            let Some((index, offset, part)) = find_ref_key(&self.keys, &self.fields[number as usize]) else {
                let args = [(&self.normalized_path).into(), "Wrong field definition.".into()];
                return Err(thd.my_error(errors::ER_INVALID_DD_OBJECT, &args));
            };
            (self.next_number_index, self.next_number_key_offset) = (index, offset);
            self.next_number_keypart = part;
            self.fields[number as usize].flags |= AUTO_INCREMENT_FLAG;
        }
        Ok(())
    }

    /// The rest of what `prepare_share` does with a part that the user has named.
    fn finish_key_part(&mut self, key: &mut Key, part_no: usize, key_no: u32, primary_key: u32, pk_in_index: bool) {
        let part = &mut key.key_part[part_no];
        let field = &mut self.fields[part.field_index as usize];
        field.flags |= PART_KEY_FLAG;
        let whole = field.key_length() == part.length.into();
        if key_no == primary_key {
            field.flags |= PRI_KEY_FLAG;
            if pk_in_index {
                if whole && field.flags & BLOB_FLAG == 0 {
                    field.part_of_key = self.keys_in_use;
                }
                if field.part_of_sortkey >> key_no & 1 != 0 {
                    field.part_of_sortkey = self.keys_in_use;
                }
            }
        }
        // MySQL mends a DECIMAL of a table from before 5.0.5 here, which cannot be opened any more.
        if !whole {
            part.key_part_flag |= HA_PART_KEY_SEG;
        }
    }

    /// `setup_key_part_field`: a field learns of a key that it is in. `not_extended`: the user has named it there.
    fn setup_key_part_field(
        &mut self,
        file: &dyn Handler,
        primary_key: u32,
        key_no: u32,
        part_no: usize,
        not_extended: bool,
    ) {
        let n = part_no as u32;
        let read_only = file.index_flags(self, key_no, n, false) & HA_KEYREAD_ONLY != 0;
        let ordered = file.index_flags(self, key_no, n, true) & HA_READ_ORDER != 0;
        let key = &mut self.keys[key_no as usize];
        let part = &key.key_part[part_no];
        let field = &mut self.fields[part.field_index as usize];
        let bit = 1 << key_no;
        if part_no == 0 {
            if key_no != primary_key {
                let unique = key.flags & HA_NOSAME != 0 && key.user_defined_key_parts == 1;
                field.flags |= if unique { UNIQUE_KEY_FLAG } else { MULTIPLE_KEY_FLAG };
            }
            field.key_start |= bit;
        }
        let whole = field.key_length() == part.length.into() && field.flags & BLOB_FLAG == 0;
        let spatial = key.flags & HA_SPATIAL != 0;
        if whole || key.flags & HA_FULLTEXT != 0 {
            field.part_of_key |= bit;
            if not_extended {
                field.part_of_key_not_extended |= bit;
            }
        } else if not_extended && !spatial {
            field.part_of_prefixkey |= bit;
        }
        if read_only && !spatial {
            self.keys_for_keyread |= bit;
        }
        if whole && ordered {
            field.part_of_sortkey |= bit;
        }
        if !part.is_reverse() && usize::from(key.usable_key_parts) == part_no {
            key.usable_key_parts += 1;
        }
    }

    /// `add_pk_parts_to_sk`: an engine that keeps the primary key in every other key lets them be searched by it.
    fn add_pk_parts_to_sk(&mut self, file: &dyn Handler, sk_no: u32, pk_no: u32, use_extended_sk: bool) {
        let pk_parts = self.keys[pk_no as usize].user_parts().to_vec();
        let mut max_key_length = self.keys[sk_no as usize].key_length;
        let mut is_unique_key = use_extended_sk;
        let mut added = 0;
        for pk_part in &pk_parts {
            let sk = &mut self.keys[sk_no as usize];
            if sk.key_part.len() >= MAX_REF_PARTS as usize {
                is_unique_key = false;
                break;
            }
            let key_length = self.fields[pk_part.field_index as usize].key_length();
            let mut parts = sk.user_parts().iter();
            if !parts.any(|p| p.field_index == pk_part.field_index && u32::from(p.length) == key_length) {
                if max_key_length + u32::from(pk_part.length) > MAX_KEY_LENGTH {
                    is_unique_key = false;
                    break;
                }
                max_key_length += u32::from(pk_part.length);
                if sk.flags & HA_NOSAME == 0 && use_extended_sk {
                    let part_no = sk.key_part.len();
                    sk.key_part.push(pk_part.clone());
                    self.setup_key_part_field(file, pk_no, sk_no, part_no, false);
                }
            }
            added += 1;
        }
        if is_unique_key {
            self.keys[sk_no as usize].actual_flags |= HA_NOSAME;
        }
        // For what found no room, reading the key alone is not enough.
        for part in &pk_parts[added..] {
            let field = &mut self.fields[part.field_index as usize];
            field.part_of_key &= !(1 << sk_no);
            field.part_of_sortkey &= !(1 << sk_no);
        }
    }

    /// `create_key_part_field_with_prefix_length`
    fn make_prefix_fields(&mut self) {
        for part in self.keys.iter_mut().flat_map(|key| &mut key.key_part) {
            let field = &self.fields[part.field_index as usize];
            if field.key_length() != part.length.into() && field.field_type() != FieldType::Geometry {
                let mut prefix = field.new_field();
                prefix.field_index = field.field_index;
                prefix.field_length = part.length.into();
                part.prefix_field = Some(Box::new(prefix));
            }
        }
    }
}
