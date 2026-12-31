// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_tmp_table.cc, sql/sql_executor.cc (check_unique_fields and what it calls).

//! Temporary tables of the server: how their columns lie in the record, their key, their engine, and the way from memory to disk. The columns
//! come from who has the items (`create_tmp_field`); what the items themselves are needed for is not here.

use crate::*;
use errors::HaError;
use session::io_cache::mysql_tmpdir;
use session::{Reported, Thd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use strings::{CharsetInfo, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// `CONVERT_IF_BIGGER_TO_BLOB`: characters of a value that is too long for a key.
pub const CONVERT_IF_BIGGER_TO_BLOB: u32 = 512;
/// `MAX_BLOB_WIDTH`
const MAX_BLOB_WIDTH: u32 = 16_777_216;
/// `get_max_key_and_part_length`: the least of what the engines HEAP and InnoDB can, for a table may go from one to the other. A key and
/// a part of it have the same limit.
const MAX_TMP_KEY_LENGTH: u32 = MAX_KEY_LENGTH;
/// `TMP_TABLE_UNIQUE_HASH_LENGTH` and one byte
const RECORD_TAIL: u32 = 4 + 1;

const HASH_SET_OPERATIONS: u64 = 1 << 26;

/// A column of a temporary table.
#[derive(Clone, Debug)]
pub struct TmpColumn {
    /// The field; where it stands in the record is found here.
    pub field: Field,
    /// The column that it is a copy of: its default value is taken over (`default_field`).
    pub default_field: Option<(Arc<TableShare>, u16)>,
}

/// An expression of GROUP BY, which is a column of the temporary table.
#[derive(Clone, Copy, Debug, Default)]
pub struct TmpGroupItem {
    /// Its number among the columns.
    pub column: u16,
    pub max_char_length: u32,
    pub is_non_deterministic: bool,
}

/// `Temp_table_param::m_operation`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TmpTableOperation {
    #[default]
    UnionOrTable,
    Except,
    Intersect,
}

/// What `create_tmp_table` is given: of `Temp_table_param` and its arguments all that is no item.
#[derive(Clone, Debug)]
pub struct TmpTableParam<'a> {
    pub columns: Vec<TmpColumn>,
    /// The first of the columns that are not part of the result.
    pub hidden_field_count: usize,
    /// GROUP BY, if the table is to have each group once.
    pub group: &'a [TmpGroupItem],
    /// Bytes of a key of the group (`calc_group_buffer`).
    pub group_length: u32,
    /// Each row once.
    pub distinct: bool,
    pub operation: TmpTableOperation,
    pub last_operation_is_distinct: bool,
    /// Rows are told apart by their hash number, whatever their columns.
    pub force_hash_field_for_unique: bool,
    /// The key may be the primary key of the table.
    pub can_use_pk_for_unique: bool,
    /// It is a table of `information_schema`.
    pub schema_table: bool,
    /// `SELECT_SMALL_RESULT`: `big_tables` does not count.
    pub small_result: bool,
    pub rows_limit: u64,
    pub table_charset: Option<&'static CharsetInfo>,
    pub alias: &'a str,
    /// The caller makes the table in its engine later (`instantiate_tmp_table`), when it knows the keys.
    pub skip_create_table: bool,
}

impl Default for TmpTableParam<'_> {
    fn default() -> Self {
        TmpTableParam {
            columns: Vec::new(),
            hidden_field_count: 0,
            group: &[],
            group_length: 0,
            distinct: false,
            operation: TmpTableOperation::UnionOrTable,
            last_operation_is_distinct: false,
            force_hash_field_for_unique: false,
            can_use_pk_for_unique: true,
            schema_table: false,
            small_result: false,
            rows_limit: HA_POS_ERROR,
            table_charset: None,
            alias: "",
            skip_create_table: false,
        }
    }
}

/// `group_buff` and `field_in_tmp_table`: a key of the group is made by storing the values in these fields.
#[derive(Clone, Debug, Default)]
pub struct GroupKey {
    pub buffer: Record,
    pub parts: Vec<GroupKeyPart>,
}

#[derive(Clone, Debug)]
pub struct GroupKeyPart {
    pub field: Field,
    /// Where the byte stands that is 1 for NULL, if there can be one.
    pub null_byte: Option<usize>,
}

/// `create_tmp_field_from_field`: a column that is a copy of another. `is_nullable`: the item is, or the table of the column in an outer join.
pub fn create_tmp_field_from_field(org_field: &Field, name: &str, is_nullable: bool) -> Field {
    let mut field = org_field.new_field();
    field.field_name = name.to_owned();
    field.flags |= org_field.flags & NO_DEFAULT_VALUE_FLAG;
    if is_nullable || org_field.is_nullable() {
        field.flags &= !NOT_NULL_FLAG;
    }
    if let FieldKind::Double { not_fixed } = &mut field.kind {
        *not_fixed = true;
    }
    (field.gcol_info, field.default_val_expr) = (None, None);
    if field.hidden == HiddenType::HiddenUser {
        field.hidden = HiddenType::Visible;
    }
    field
}

/// A hidden column with a number of eight bytes: `<hash_field>`, `<set counter>`.
fn hidden_number(name: &str) -> TmpColumn {
    let definition = FieldDefinition {
        field_type: FieldType::Longlong,
        field_length: 8,
        field_name: name,
        is_unsigned: true,
        ..FieldDefinition::default()
    };
    let mut field = make_field(&definition, FieldPlace::default()).expect("a number");
    field.flags |= NOT_NULL_FLAG;
    field.hidden = HiddenType::HiddenSql;
    TmpColumn {
        field,
        default_field: None,
    }
}

/// The places in a record that is made from left to right (`relocate_field`).
#[derive(Default)]
struct Relocation {
    offset: u32,
    null_count: u32,
    blobs: u16,
}

impl Relocation {
    fn relocate_field(&mut self, field: &mut Field) {
        field.offset = self.offset;
        (field.null_offset, field.null_bit) = (0, 0);
        if field.flags & NOT_NULL_FLAG == 0 {
            (field.null_offset, field.null_bit) = (self.null_count / 8, 1 << (self.null_count & 7));
            self.null_count += 1;
        }
        if let FieldKind::Bit {
            bit_ofs, bit_offset, ..
        } = &mut field.kind
        {
            (*bit_ofs, *bit_offset) = ((self.null_count & 7) as u8, self.null_count / 8);
            self.null_count += field.field_length & 7;
        }
        if field.is_blob() {
            field.blob_index = self.blobs;
            self.blobs += 1;
        }
        self.offset += field.pack_length();
    }
}

/// The bits of a BIT beyond whole bytes. MySQL counts them also for one that keeps them with the others.
fn odd_bits(field: &Field) -> u32 {
    let is_bit = matches!(field.kind, FieldKind::Bit { .. } | FieldKind::BitAsChar);
    if is_bit { field.field_length & 7 } else { 0 }
}

/// Bits in front of the values that these columns need.
fn null_bits(columns: &[TmpColumn]) -> u32 {
    let bits = (columns.iter()).map(|c| u32::from(c.field.flags & NOT_NULL_FLAG == 0) + odd_bits(&c.field));
    bits.sum()
}

/// `TABLE::init_tmp_table`: a name that no other table has.
fn init_tmp_table_share(engine: Arc<dyn Handlerton>, thd: &Thd, charset: Option<&'static CharsetInfo>) -> TableShare {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let dir = mysql_tmpdir();
    let name = format!(
        "{}/#sql{:x}_{:x}_{:x}",
        dir.trim_end_matches('/'),
        std::process::id(),
        thd.shared.thread_id,
        NUMBER.fetch_add(1, Relaxed)
    );
    TableShare {
        table_name: name.clone(),
        normalized_path: name,
        category: TableCategory::Temporary,
        tmp_table: TmpTableType::Internal,
        table_charset: charset.unwrap_or(my_charset_utf8mb4_0900_ai_ci),
        ..TableShare::new(engine)
    }
}

/// `alloc_record_buffers`, the row number that the memory allows.
fn max_rows(thd: &Thd, engine: &dyn Handlerton, reclength: u32) -> u64 {
    let variables = &thd.variables;
    if variables.tmp_table_size == u64::MAX {
        return u64::MAX;
    }
    let memory = match engine.db_type() {
        DB_TYPE_HEAP => variables.tmp_table_size.min(variables.max_heap_table_size),
        _ => variables.tmp_table_size,
    };
    (memory / u64::from(reclength)).max(1)
}

/// `setup_tmp_table_handler`, `use_tmp_disk_storage_engine`: InnoDB for a table on disk, else the engine of `internal_tmp_mem_storage_engine`.
fn choose_engine(
    thd: &Thd,
    has_blobs: bool,
    small_result: bool,
    force_disk_table: bool,
    schema_table: bool,
) -> Arc<dyn Handlerton> {
    // Tables of information_schema need the MEMORY engine.
    let temptable = thd.variables.internal_tmp_mem_storage_engine == 1 && !schema_table;
    let on_disk = force_disk_table || (!temptable && has_blobs) || (thd.variables.big_tables && !small_result);
    let db_type = match () {
        () if on_disk => DB_TYPE_INNODB,
        () if temptable => DB_TYPE_TEMPTABLE,
        () => DB_TYPE_HEAP,
    };
    // Without InnoDB the table stays in memory.
    let engine = ha_resolve_by_legacy_type(db_type).or_else(|| ha_resolve_by_legacy_type(DB_TYPE_TEMPTABLE));
    engine.unwrap_or_else(|| panic!("engine {db_type} of temporary tables is not installed"))
}

/// A key of temporary tables.
fn tmp_key(name: &str, flags: u32, key_part: Vec<KeyPart>, algorithm: KeyAlgorithm) -> Key {
    let parts = key_part.len() as u16;
    Key {
        name: name.to_owned(),
        flags,
        actual_flags: flags,
        user_defined_key_parts: parts,
        usable_key_parts: parts,
        key_length: key_part.iter().map(|p| u32::from(p.store_length)).sum(),
        key_part,
        algorithm,
        ..Key::default()
    }
}

/// Puts a hidden column in front of all others (`register_hidden_field`).
fn add_hidden(columns: &mut Vec<TmpColumn>, group: &mut [u16], name: &str) {
    columns.insert(0, hidden_number(name));
    group.iter_mut().for_each(|g| *g += 1);
}

/// `create_tmp_table`, after the columns have been made from the items. The rows of the table are unique by the group, or as a whole for DISTINCT and
/// the set operations: by a key of the columns, or by one of a hash number in a column of its own.
pub fn create_tmp_table(thd: &mut Thd, param: TmpTableParam) -> Result<(Table, GroupKey), Reported> {
    let mut columns = param.columns;
    let mut hidden = param.hidden_field_count;
    let mut group: Vec<u16> = param.group.iter().map(|g| g.column).collect();
    let is_set_operation = param.operation != TmpTableOperation::UnionOrTable;
    let distinct = param.distinct && group.is_empty();
    let mut via_hash_field = param.force_hash_field_for_unique || is_set_operation;

    let is_text = |f: &Field| matches!(f.real_type(), FieldType::String | FieldType::Varchar);
    let texts = columns.iter().filter(|c| is_text(&c.field));
    let (string_count, string_total_length) = texts.fold((0, 0), |(n, sum), c| (n + 1, sum + c.field.pack_length()));
    let has_varchar = columns.iter().any(|c| c.field.field_type() == FieldType::Varchar);
    let blob_fields = columns.iter().filter(|c| c.field.is_blob()).count() as u16;

    // The key, as long as nothing speaks against one of the columns. Their places are not known yet, but their lengths are.
    let mut key_columns: Vec<u16> = Vec::new();
    let too_long = |column: u16| {
        let field = &columns[column as usize].field;
        let mut part = KeyPart::init_from_field(field);
        part.store_length += u16::from(field.flags & NOT_NULL_FLAG == 0 && !field.is_nullable());
        u32::from(part.store_length) > MAX_TMP_KEY_LENGTH
    };
    if !group.is_empty() {
        let unfit = |g: &TmpGroupItem| g.max_char_length > CONVERT_IF_BIGGER_TO_BLOB || g.is_non_deterministic;
        via_hash_field |= param.group.iter().any(unfit)
            || group.len() > MAX_REF_PARTS as usize
            || param.group_length > MAX_TMP_KEY_LENGTH
            || param.group_length >= MAX_BLOB_WIDTH
            || group.iter().any(|&g| too_long(g));
        key_columns.clone_from(&group);
    } else if (distinct || is_set_operation) && columns.len() != hidden {
        let visible = hidden as u16..columns.len() as u16;
        let is_bit = |c: u16| columns[c as usize].field.field_type() == FieldType::Bit;
        via_hash_field |= visible.clone().any(|c| too_long(c) || is_bit(c));
        key_columns.extend(visible);
    }
    if distinct {
        let visible = &columns[hidden..];
        let length: u32 = visible.iter().map(|c| c.field.pack_length()).sum();
        via_hash_field |= visible.iter().any(|c| c.field.is_blob())
            || length > MAX_TMP_KEY_LENGTH
            || visible.len() > MAX_REF_PARTS as usize;
    }
    let mut set_op = None;
    if via_hash_field {
        if is_set_operation {
            add_hidden(&mut columns, &mut group, "<set counter>");
            hidden += 1;
            set_op = Some(SetOperation {
                // The hash number comes in front of it.
                set_counter: 1,
                is_except: param.operation == TmpTableOperation::Except,
                last_operation_is_distinct: param.last_operation_is_distinct,
                use_hash_map: thd.variables.optimizer_switch & HASH_SET_OPERATIONS != 0,
            });
        }
        add_hidden(&mut columns, &mut group, "<hash_field>");
        hidden += 1;
    }

    let engine = choose_engine(thd, blob_fields > 0, param.small_result, false, param.schema_table);
    let file = engine.create_handler(false);
    let algorithm = file.get_default_index_algorithm();
    let mut share = init_tmp_table_share(engine, thd, param.table_charset);
    let (hidden_columns, visible) = columns.split_at(hidden);
    // MySQL keeps a bit for the engines that mark a deleted row, and none is needed where a blob keeps them out.
    let mut hidden_null_bits = null_bits(hidden_columns);
    let mut visible_null_bits = null_bits(visible);
    if blob_fields == 0 {
        if hidden > 0 {
            hidden_null_bits += 1;
        } else {
            visible_null_bits += 1;
        }
    }
    let nullable = columns.iter().filter(|c| c.field.flags & NOT_NULL_FLAG == 0).count() as u32;
    share.null_fields = nullable + u32::from(blob_fields == 0);
    share.null_bytes = hidden_null_bits.div_ceil(8) + visible_null_bits.div_ceil(8);

    let mut place = Relocation {
        offset: share.null_bytes,
        null_count: u32::from(blob_fields == 0),
        blobs: 0,
    };
    for (i, column) in columns.iter_mut().enumerate() {
        let field = &mut column.field;
        field.field_index = i as u16;
        field.conversion_is_strict = true;
        // In front of a column of the group that may be NULL a byte is left free.
        if !via_hash_field && field.flags & NOT_NULL_FLAG == 0 && group.contains(&(i as u16)) {
            place.offset += 1;
        }
        place.relocate_field(field);
        if i + 1 == hidden {
            place.null_count = place.null_count.next_multiple_of(8);
        }
    }
    share.reclength = place.offset.max(1);
    share.stored_rec_length = share.reclength;
    share.rec_buff_length = (share.reclength + RECORD_TAIL).next_multiple_of(8);
    share.blob_fields = blob_fields;
    // Packed rows are worth it where texts are a good part of the row, or long.
    let pack_rows = blob_fields != 0
        || string_total_length >= 128
            && (share.reclength / string_total_length <= 2 || string_total_length / string_count >= 64);
    if pack_rows && has_varchar {
        share.db_create_options |= HA_OPTION_PACK_RECORD;
    }
    share.max_rows = max_rows(thd, &*share.db_type, share.reclength).min(param.rows_limit);
    share.is_distinct = group.is_empty() && !key_columns.is_empty();
    set_default_values(thd, &mut share, &columns);
    share.fields = columns.into_iter().map(|c| c.field).collect();

    let mut group_key = GroupKey::default();
    if via_hash_field {
        let name = if distinct {
            "<hash_distinct_key>"
        } else {
            "<hash_group_key>"
        };
        let part = KeyPart::init_from_field(&share.fields[0]);
        share.keys.push(tmp_key(name, HA_NULL_ARE_EQUAL, vec![part], algorithm));
    } else if !key_columns.is_empty() {
        let is_group = !group.is_empty();
        let mut parts = Vec::new();
        let mut flags = HA_NOSAME;
        for &column in &key_columns {
            let field = &share.fields[column as usize];
            let mut part = KeyPart::init_from_field(field);
            if is_group {
                part.key_part_flag |= HA_END_SPACE_ARE_EQUAL;
                group_key.add(field);
            }
            if !is_group || field.is_nullable() {
                flags |= HA_NULL_ARE_EQUAL;
            }
            parts.push(part);
        }
        let name = if is_group { "<group_key>" } else { "<auto_distinct_key>" };
        share.keys.push(tmp_key(name, flags, parts, algorithm));
        if param.can_use_pk_for_unique {
            share.primary_key = 0;
        }
    }
    set_real_row_type(&mut share, &*file);
    let mut table = Table::new(Arc::new(share));
    table.use_all_columns();
    table.restore_default_values();
    table.hidden_field_count = hidden as u16;
    table.hash_field = via_hash_field.then_some(0);
    table.group = (!group.is_empty()).then_some(group);
    table.set_op = set_op;
    if !param.skip_create_table {
        instantiate_tmp_table(thd, &mut table)?;
    }
    Ok((table, group_key))
}

impl GroupKey {
    fn add(&mut self, field: &Field) {
        let mut at = self.buffer.buf.len();
        let null_byte = field.is_nullable().then_some(at);
        at += usize::from(null_byte.is_some());
        let mut field = field.new_key_field(at as u32, 0, 0, field.field_length);
        field.flags |= NOT_NULL_FLAG;
        self.buffer = Record::new(at + field.pack_length() as usize, 0);
        self.parts.push(GroupKeyPart { field, null_byte });
    }
}

/// The row of defaults: that of the column which one is a copy of, else NULL or an empty value.
fn set_default_values(thd: &Thd, share: &mut TableShare, columns: &[TmpColumn]) {
    let mut row = share.new_record();
    row.buf[..share.null_bytes as usize].fill(0xff);
    for column in columns {
        let field = &column.field;
        let _ = field.reset(&mut row);
        let Some((org_share, org_field)) = &column.default_field else {
            continue;
        };
        let (org_field, org_row) = (&org_share.fields[*org_field as usize], &org_share.default_values);
        if org_field.is_null(org_row) {
            field.set_null(thd, &mut row);
            continue;
        }
        field.set_notnull(&mut row);
        let length = field.pack_length_in_rec() as usize;
        let (to, from) = (field.offset as usize, org_field.offset as usize);
        row.buf[to..to + length].copy_from_slice(&org_row.buf[from..from + length]);
        if field.is_blob() {
            row.blobs[field.blob_index as usize].clone_from(&org_row.blobs[org_field.blob_index as usize]);
        }
    }
    share.default_values = row;
}

fn set_real_row_type(share: &mut TableShare, file: &dyn Handler) {
    let info = HaCreateInfo {
        row_type: share.row_type,
        table_options: share.db_create_options,
        ..HaCreateInfo::default()
    };
    share.real_row_type = file.get_real_row_type(&info);
}

/// `create_duplicate_weedout_tmp_table`: a table of row positions, each of which it takes once.
pub fn create_duplicate_weedout_tmp_table(thd: &mut Thd, uniq_tuple_length: u32) -> Result<Table, Reported> {
    let via_hash_field = uniq_tuple_length > CONVERT_IF_BIGGER_TO_BLOB;
    let definition = FieldDefinition {
        field_type: FieldType::Varchar,
        field_length: uniq_tuple_length,
        charset: my_charset_bin,
        field_name: "rowids",
        ..FieldDefinition::default()
    };
    let mut rowids = make_field(&definition, FieldPlace::default()).expect("a VARBINARY");
    rowids.flags |= NOT_NULL_FLAG | BINARY_FLAG | NO_DEFAULT_VALUE_FLAG;
    let mut columns = vec![TmpColumn {
        field: rowids,
        default_field: None,
    }];
    if via_hash_field {
        add_hidden(&mut columns, &mut [], "<hash_field>");
    }
    let engine = choose_engine(thd, false, false, via_hash_field, false);
    let file = engine.create_handler(false);
    let mut share = init_tmp_table_share(engine, thd, None);
    (share.null_bytes, share.null_fields) = (1, 1);
    let mut place = Relocation {
        offset: 1,
        null_count: 1,
        blobs: 0,
    };
    for (i, column) in columns.iter_mut().enumerate() {
        column.field.field_index = i as u16;
        column.field.conversion_is_strict = true;
        place.relocate_field(&mut column.field);
    }
    share.reclength = place.offset;
    share.stored_rec_length = share.reclength;
    share.rec_buff_length = (share.reclength + RECORD_TAIL).next_multiple_of(8);
    share.max_rows = max_rows(thd, &*share.db_type, share.reclength);
    set_default_values(thd, &mut share, &columns);
    share.fields = columns.into_iter().map(|c| c.field).collect();
    let mut part = KeyPart::init_from_field(&share.fields[0]);
    let flags = if via_hash_field { HA_NULL_ARE_EQUAL } else { HA_NOSAME };
    if !via_hash_field {
        part.bin_cmp = true;
        part.key_part_flag |= HA_END_SPACE_ARE_EQUAL;
    }
    let mut key = tmp_key("weedout_key", flags, vec![part], file.get_default_index_algorithm());
    if !via_hash_field {
        key.key_length = key.key_part[0].length.into();
    }
    share.keys.push(key);
    set_real_row_type(&mut share, &*file);
    let mut table = Table::new(Arc::new(share));
    table.use_all_columns();
    table.hidden_field_count = u16::from(via_hash_field);
    table.hash_field = via_hash_field.then_some(0);
    instantiate_tmp_table(thd, &mut table)?;
    Ok(table)
}

/// `create_tmp_table_from_fields`: columns as CREATE TABLE has them. One that `is_virtual` lives in its record only, as the variables of a stored
/// program do. Else the caller instantiates it.
pub fn create_tmp_table_from_fields(
    thd: &mut Thd,
    columns: &[CreateField],
    is_virtual: bool,
    small_result: bool,
    alias: &str,
) -> Table {
    let make = |column: &CreateField| TmpColumn {
        field: column.make_field(FieldPlace::default()).expect("a type of a column"),
        default_field: None,
    };
    let mut fields: Vec<TmpColumn> = columns.iter().map(make).collect();
    let blob_fields = fields.iter().filter(|c| c.field.is_blob()).count() as u16;
    let mut share = if is_virtual {
        TableShare::new(Arc::new(NoEngine::default()))
    } else {
        let engine = choose_engine(thd, blob_fields > 0, small_result, false, false);
        init_tmp_table_share(engine, thd, None)
    };
    share.null_bytes = null_bits(&fields).div_ceil(8);
    let mut place = Relocation {
        offset: share.null_bytes,
        ..Relocation::default()
    };
    for (i, column) in fields.iter_mut().enumerate() {
        column.field.field_index = i as u16;
        (column.field.db_name, column.field.table_name) = ("".into(), alias.into());
        place.relocate_field(&mut column.field);
    }
    share.null_fields = fields.iter().filter(|c| c.field.flags & NOT_NULL_FLAG == 0).count() as u32;
    share.blob_fields = blob_fields;
    share.reclength = place.offset;
    share.stored_rec_length = share.reclength;
    share.rec_buff_length = (share.reclength + 1).next_multiple_of(8);
    if !is_virtual {
        share.rec_buff_length = (share.reclength + RECORD_TAIL).next_multiple_of(8);
        share.max_rows = max_rows(thd, &*share.db_type, share.reclength.max(1));
    }
    set_default_values(thd, &mut share, &fields);
    share.fields = fields.into_iter().map(|c| c.field).collect();
    let mut table = Table::new(Arc::new(share));
    table.use_all_columns();
    table.restore_default_values();
    table
}

/// `instantiate_tmp_table`: makes the table in its engine and opens it.
pub fn instantiate_tmp_table(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    if table.set_op.is_some_and(|op| op.use_hash_map) {
        Arc::make_mut(&mut table.share).keys.clear();
    }
    thd.shared.status.created_tmp_tables.add(1);
    if matches!(table.share.db_type.db_type(), DB_TYPE_TEMPTABLE | DB_TYPE_INNODB) {
        create_tmp_table_with_fallback(thd, table)?;
    }
    if table.share.db_type.db_type() == DB_TYPE_INNODB {
        table.restore_default_values();
    }
    if let Err(reported) = open_tmp_table(thd, table) {
        let (engine, name) = (table.share.db_type.clone(), table.share.normalized_path.clone());
        let _ = engine.delete_table(thd, &name, &());
        return Err(reported);
    }
    Ok(())
}

/// `open_tmp_table`: opens a table that its engine has. Each `Table` of a common table expression that is read more than once does so.
pub fn open_tmp_table(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    if let Err(e) = table.open_engine(thd, HA_OPEN_TMP_TABLE | HA_OPEN_INTERNAL_TABLE) {
        return Err(table.print_error(thd, e));
    }
    table.share.tmp_open_count.fetch_add(1, Relaxed);
    table.set_created();
    Ok(())
}

/// `create_tmp_table_with_fallback`: a table that TempTable has no memory for is made by InnoDB.
fn create_tmp_table_with_fallback(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    if table.share.db_type.db_type() == DB_TYPE_INNODB {
        let too_long = |f: &Field| f.field_type() == FieldType::String && f.key_length() > 1024;
        if table.share.fields.iter().any(too_long) {
            return Err(thd.my_error(errors::ER_TOO_LONG_KEY, &[1024.into()]));
        }
    }
    let create = |thd: &mut Thd, share: &Arc<TableShare>| {
        let info = HaCreateInfo {
            db_type: Some(share.db_type.clone()),
            row_type: share.row_type,
            table_options: share.db_create_options,
            ..HaCreateInfo::default()
        };
        share
            .db_type
            .create_table(thd, &share.normalized_path, share, &info, &mut ())
    };
    let mut created = create(thd, &table.share);
    if created == Err(HaError::RECORD_FILE_FULL)
        && table.share.db_type.db_type() == DB_TYPE_TEMPTABLE
        && let Some(innodb) = ha_resolve_by_legacy_type(DB_TYPE_INNODB)
    {
        table.file = innodb.create_handler(false);
        Arc::make_mut(&mut table.share).db_type = innodb;
        created = create(thd, &table.share);
    }
    if let Err(e) = created {
        return Err(table.print_error(thd, e));
    }
    if table.share.db_type.db_type() != DB_TYPE_TEMPTABLE {
        thd.shared.status.created_tmp_disk_tables.add(1);
    }
    Ok(())
}

/// `close_tmp_table`: the last one who closes the table drops it.
pub fn close_tmp_table(thd: &mut Thd, table: &mut Table) {
    if table.created {
        let _ = table.ha_index_or_rnd_end();
        let _ = table.file.close();
        if table.share.tmp_open_count.fetch_sub(1, Relaxed) == 1 {
            let (engine, name) = (table.share.db_type.clone(), table.share.normalized_path.clone());
            let _ = engine.delete_table(thd, &name, &());
        }
        table.created = false;
    }
    table.file = Box::new(NoEngine::default());
}

/// `create_ondisk_from_heap`: the table is full, as `error` says, and goes on in InnoDB: `tables[0]` is the one that is written, the others are open for
/// reading the same (a common table expression). `record[0]` of the first is written too if `insert_last_record` is set. `true`: that row is
/// a duplicate, which is an error unless `ignore_last_dup` is set.
pub fn create_ondisk_from_heap(
    thd: &mut Thd,
    tables: &mut [&mut Table],
    error: HaError,
    insert_last_record: bool,
    ignore_last_dup: bool,
) -> Result<bool, Reported> {
    let in_memory = matches!(tables[0].share.db_type.db_type(), DB_TYPE_HEAP | DB_TYPE_TEMPTABLE);
    let innodb = ha_resolve_by_legacy_type(DB_TYPE_INNODB);
    let (HaError::RECORD_FILE_FULL, true, Some(innodb)) = (error, in_memory, innodb) else {
        return Err(tables[0].print_error(thd, error));
    };
    let mut share = TableShare::clone(&tables[0].share);
    share.db_type = innodb;
    share.tmp_open_count = Arc::default();
    share.ha_share = std::sync::OnceLock::new();
    let file = share.db_type.create_handler(false);
    set_real_row_type(&mut share, &*file);
    let share = Arc::new(share);
    let mut new_tables: Vec<Table> = tables.iter().map(|_| Table::new(share.clone())).collect();
    create_tmp_table_with_fallback(thd, &mut new_tables[0])?;
    let moved = move_rows(thd, tables[0], &mut new_tables, insert_last_record, ignore_last_dup);
    if let Err(reported) = moved {
        for table in &mut new_tables {
            if table.created {
                let _ = table.file.close();
            }
        }
        let _ = share.db_type.delete_table(thd, &share.normalized_path, &());
        return Err(reported);
    }
    for (table, new_table) in tables.iter_mut().zip(new_tables) {
        if table.created {
            close_tmp_table(thd, table);
            table.created = true;
        }
        (table.file, table.state, table.share) = (new_table.file, new_table.state, new_table.share);
        table.use_all_columns();
        table.set_not_started();
    }
    moved
}

/// The rows of the old table go to the new one, which all of `new_tables` open.
fn move_rows(
    thd: &mut Thd,
    table: &mut Table,
    new_tables: &mut [Table],
    insert_last_record: bool,
    ignore_last_dup: bool,
) -> Result<bool, Reported> {
    for new_table in new_tables.iter_mut() {
        open_tmp_table(thd, new_table)?;
        if table.file.indexes_are_disabled() {
            let _ = new_table.file.disable_indexes(KeySwitch::All);
        }
    }
    let new_table = &mut new_tables[0];
    let _ = table.ha_index_or_rnd_end();
    if let Err(e) = table.ha_rnd_init(thd, true) {
        return Err(table.print_error(thd, e));
    }
    // The row that has not been written yet stays where it is.
    table.record.swap(0, 1);
    new_table.use_all_columns();
    let mut written = Ok(());
    while written.is_ok() && table.ha_rnd_next(thd).is_ok() {
        std::mem::swap(&mut new_table.record[0], &mut table.record[0]);
        written = new_table.ha_write_row(thd);
        std::mem::swap(&mut new_table.record[0], &mut table.record[0]);
    }
    table.record.swap(0, 1);
    let _ = table.ha_rnd_end();
    let mut is_duplicate = false;
    if written.is_ok() && insert_last_record {
        std::mem::swap(&mut new_table.record[0], &mut table.record[0]);
        written = new_table.ha_write_row(thd);
        std::mem::swap(&mut new_table.record[0], &mut table.record[0]);
        if ignore_last_dup && written.is_err_and(is_ignorable_error) {
            (is_duplicate, written) = (true, Ok(()));
        }
    }
    match written {
        Ok(()) => Ok(is_duplicate),
        Err(e) => Err(new_table.print_error(thd, e)),
    }
}

/// Where the value of a field stands: `data_ptr`, `data_length`.
fn data<'r>(field: &Field, row: &'r Record) -> &'r [u8] {
    match field.kind {
        FieldKind::Varstring { .. } => field.string_data(row),
        _ if field.is_blob() => field.blob_data(row),
        _ => &row.buf[field.offset as usize..][..field.pack_length_in_rec() as usize],
    }
}

/// `cmp_field_value`: whether a field differs in two rows.
fn is_different(field: &Field, a: &Record, b: &Record) -> bool {
    match (field.is_null(a), field.is_null(b)) {
        (false, false) => {}
        (a, b) => return a != b,
    }
    if matches!(field.kind, FieldKind::Json) {
        return field.json_ref(a).compare(field.json_ref(b), None).is_ne();
    }
    let (length_a, length_b) = (data(field, a).len(), data(field, b).len());
    if !field.is_text_key_type() && length_a != length_b {
        return true;
    }
    field.cmp_max(0, a, b, length_a.max(length_b) as u32).is_ne()
}

/// `calc_field_hash`: mixes the value of a field into a hash number.
pub fn calc_field_hash(field: &Field, row: &Record, hash: &mut u64) {
    let mut crc = *hash;
    if field.is_null(row) {
        crc = (crc << 8).wrapping_add(511).wrapping_add(crc >> 24);
    } else if matches!(field.kind, FieldKind::Json) {
        crc = field.json_ref(row).make_hash_key(crc);
    } else if field.is_text_key_type() {
        let (mut seed1, mut seed2) = (0, 4);
        field.charset.hash_sort(data(field, row), &mut seed1, &mut seed2);
        my_hash_combine(&mut crc, seed1);
    } else {
        for &byte in data(field, row) {
            crc = (crc << 8).wrapping_add(byte.into()).wrapping_add(crc >> 24);
        }
    }
    *hash = crc;
}

/// `my_hash_combine`: MurmurHash2 of one more number.
pub fn my_hash_combine(h: &mut u64, mut k: u64) {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    k = k.wrapping_mul(M);
    k ^= k >> 47;
    k = k.wrapping_mul(M);
    *h = (*h ^ k).wrapping_mul(M).wrapping_add(0xe654_6b64);
}

/// `calc_row_hash`: of the columns that belong to the result.
pub fn calc_row_hash(table: &Table) -> u64 {
    let mut hash = 0;
    for field in &table.share.fields[table.hidden_field_count.into()..] {
        calc_field_hash(field, &table.record[0], &mut hash);
    }
    hash
}

/// `table_rec_cmp`: whether `record[0]` and `record[1]` differ in the result.
pub fn table_rec_cmp(table: &Table) -> bool {
    let [a, b] = &table.record;
    let mut fields = table.share.fields[table.hidden_field_count.into()..].iter();
    fields.any(|field| is_different(field, a, b))
}

/// `check_unique_fields`: `false` if the table with a hash number has the row in `record[0]`, or its group, already; `record[1]` is that row then.
pub fn check_unique_fields(thd: &mut Thd, table: &mut Table) -> bool {
    let Some(hash_field) = table.hash_field else {
        return true;
    };
    let share = table.share.clone();
    let hash = match &table.group {
        Some(group) => group.iter().fold(0, |mut hash, &g| {
            calc_field_hash(&share.fields[g as usize], &table.record[0], &mut hash);
            hash
        }),
        None => calc_row_hash(table),
    };
    let field = &share.fields[hash_field as usize];
    let _ = field.store_int(thd, &mut table.record[0], hash as i64, true);
    let key = hash.to_le_bytes();
    let range = share.keys[0].range(&key, 1, RkeyFunction::ReadKeyExact);
    // The engine reads into `record[0]`.
    table.record.swap(0, 1);
    let mut read = table.ha_index_read(thd, range);
    let mut is_new = true;
    while is_new && read.is_ok() {
        let [found, row] = &table.record;
        is_new = match &table.group {
            Some(group) => group
                .iter()
                .any(|&g| is_different(&share.fields[g as usize], row, found)),
            None => table_rec_cmp(table),
        };
        if is_new {
            read = table.ha_index_next_same(thd, &key);
        }
    }
    table.record.swap(0, 1);
    is_new
}
