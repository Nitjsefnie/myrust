// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/partition_info.h, sql/partition_element.h, sql/sql_partition.cc (the part of a row, of a key and of an
// interval).

//! How a table is divided into partitions, and which partition a row belongs to. What is the same for everybody who has the table open is
//! `PartitionInfo`, in its share; `TablePartitions` is what one opening has: the function on its own items and the partitions it uses.

use crate::*;
use errors::HaError;
use session::{Reported, SqlMode, Thd};
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;
use strings::{CharsetInfo, MY_CS_BINSORT, my_charset_bin, my_charset_latin1};

pub const NOT_A_PARTITION_ID: u32 = u32::MAX;
/// `MAX_PARTITIONS`
pub const MAX_PARTITIONS: u32 = 8192;
/// `PARTITION_BYTES_IN_POS`: the number of the partition before the position of a row.
pub const PARTITION_BYTES_IN_POS: usize = 2;

/// `partition_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PartitionType {
    #[default]
    None,
    Range,
    Hash,
    List,
}

/// `partition_state`: what ALTER TABLE does with a partition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PartitionState {
    #[default]
    Normal,
    ToBeDropped,
    ToBeAdded,
    ToBeReorged,
    ReorgedDropped,
    Changed,
    Admin,
}

/// `enum_key_algorithm`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PartKeyAlgorithm {
    #[default]
    None,
    V51,
    V55,
}

/// `enum_monotonicity_info`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Monotonicity {
    #[default]
    NonMonotonic,
    Increasing,
    IncreasingNotNull,
    StrictIncreasing,
    StrictIncreasingNotNull,
}

impl Monotonicity {
    /// It grows, except for values of which it gives NULL.
    fn is_not_null(self) -> bool {
        matches!(
            self,
            Monotonicity::IncreasingNotNull | Monotonicity::StrictIncreasingNotNull
        )
    }
}

/// `part_column_list_val`: the value of one column in VALUES.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartColumnListVal {
    pub max_value: bool,
    pub null_value: bool,
    /// The value, until the column takes it (`item_expression`).
    pub constant: Option<PartConstant>,
    /// As SHOW CREATE TABLE has it: a literal in utf8 (`value_str`).
    pub text: String,
}

/// A constant expression of VALUES, computed.
#[derive(Clone, Debug, PartialEq)]
pub enum PartConstant {
    /// `true`: unsigned
    Int(i64, bool),
    Str(Vec<u8>, &'static CharsetInfo),
    /// A number that is no integer: no column takes it.
    Other,
}

/// `part_elem_value`: an entry of VALUES IN, or the one of VALUES LESS THAN.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartElemValue {
    pub value: i64,
    pub unsigned_flag: bool,
    pub null_value: bool,
    pub col_vals: Vec<PartColumnListVal>,
}

/// `partition_element`
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartitionElement {
    pub subpartitions: Vec<PartitionElement>,
    pub list_val_list: Vec<PartElemValue>,
    pub part_max_rows: u64,
    pub part_min_rows: u64,
    pub range_value: i64,
    pub partition_name: String,
    pub tablespace_name: Option<String>,
    pub part_comment: Vec<u8>,
    pub data_file_name: Option<Vec<u8>>,
    pub index_file_name: Option<Vec<u8>>,
    /// The name of its engine, where the statement gives one.
    pub engine: Option<String>,
    pub nodegroup_id: Option<u16>,
    pub part_state: PartitionState,
    pub has_null_value: bool,
    pub signed_flag: bool,
    pub max_value: bool,
}

/// A row of values of the columns that RANGE COLUMNS or LIST COLUMNS name (`range_col_array`, `list_col_array`).
#[derive(Clone, Debug)]
pub struct ColumnTuple {
    pub row: Record,
    pub max_value: Vec<bool>,
    pub null_value: Vec<bool>,
    pub partition_id: u32,
}

/// `partition_info`
#[derive(Clone, Debug, Default)]
pub struct PartitionInfo {
    pub partitions: Vec<PartitionElement>,
    /// Those that ALTER TABLE ... REORGANIZE PARTITION takes apart.
    pub temp_partitions: Vec<PartitionElement>,
    pub part_field_list: Vec<String>,
    pub subpart_field_list: Vec<String>,
    /// The texts of the expressions.
    pub part_func_string: Vec<u8>,
    pub subpart_func_string: Vec<u8>,
    pub part_type: PartitionType,
    pub subpart_type: PartitionType,
    pub num_parts: u32,
    /// 0 without subpartitions.
    pub num_subparts: u32,
    pub num_columns: u32,
    pub key_algorithm: PartKeyAlgorithm,
    pub use_default_partitions: bool,
    pub use_default_num_partitions: bool,
    pub use_default_subpartitions: bool,
    pub use_default_num_subpartitions: bool,
    pub default_partitions_setup: bool,
    pub defined_max_value: bool,
    pub list_of_part_fields: bool,
    pub list_of_subpart_fields: bool,
    pub linear_hash_ind: bool,
    pub linear_hash_mask: u32,
    pub column_list: bool,
    // From here on: once it has been fixed for a table.
    pub has_null_value: bool,
    pub has_null_part_id: u32,
    pub range_int_array: Vec<i64>,
    /// `LIST_PART_ENTRY`: a value and its partition, by value.
    pub list_array: Vec<(i64, u32)>,
    pub col_array: Vec<ColumnTuple>,
    pub part_fields: Vec<u16>,
    pub subpart_fields: Vec<u16>,
    pub full_part_fields: Vec<u16>,
    pub full_part_field_set: Bitmap,
    /// The fields whose values an expression sees as their sort weights (`part_charset_field_array`).
    pub charset_fields: Vec<u16>,
    pub subpart_charset_fields: Vec<u16>,
    pub part_expr_unsigned: bool,
    pub part_expr_monotonicity: Monotonicity,
    /// Keys, bit by bit, that have all columns of the function, some of them, and all of that of the partitions or the subpartitions.
    pub all_fields_in_pf: u64,
    pub some_fields_in_pf: u64,
    pub all_fields_in_ppf: u64,
    pub all_fields_in_spf: u64,
}

impl PartitionInfo {
    /// As the statement begins to describe it.
    pub fn new() -> PartitionInfo {
        PartitionInfo {
            use_default_partitions: true,
            use_default_num_partitions: true,
            use_default_subpartitions: true,
            use_default_num_subpartitions: true,
            ..PartitionInfo::default()
        }
    }

    pub fn is_sub_partitioned(&self) -> bool {
        self.subpart_type != PartitionType::None
    }

    pub fn get_tot_partitions(&self) -> u32 {
        self.num_parts
            * if self.is_sub_partitioned() {
                self.num_subparts
            } else {
                1
            }
    }

    /// `set_linear_hash_mask`
    pub fn set_linear_hash_mask(&mut self, num_parts: u32) {
        self.linear_hash_mask = num_parts.next_power_of_two() - 1;
    }

    /// Those of a partition by its number, and behind it those of its subpartitions: what has rows of its own.
    pub fn leaves(&self) -> impl Iterator<Item = (&PartitionElement, Option<&PartitionElement>)> {
        self.partitions.iter().flat_map(|part| {
            let alone = part.subpartitions.is_empty().then_some((part, None));
            alone
                .into_iter()
                .chain(part.subpartitions.iter().map(move |sub| (part, Some(sub))))
        })
    }

    /// `make_used_partitions_str`: how EXPLAIN names a partition that has rows.
    pub fn leaf_name(&self, part_id: u32) -> String {
        match self.leaves().nth(part_id as usize) {
            Some((part, Some(sub))) => format!("{}_{}", part.partition_name, sub.partition_name),
            Some((part, None)) => part.partition_name.clone(),
            None => String::new(),
        }
    }

    /// `partition_name_hash`: the partitions with rows that a name means.
    pub fn find_name(&self, name: &str) -> Option<Range<u32>> {
        let same = |a: &str| strings::my_charset_utf8mb3_general_ci.strcasecmp(a.as_bytes(), name.as_bytes()) == 0;
        let n = self.num_subparts.max(1);
        for (i, part) in self.partitions.iter().enumerate() {
            let first = i as u32 * n;
            if same(&part.partition_name) {
                return Some(first..first + n);
            }
            if let Some(j) = part.subpartitions.iter().position(|sub| same(&sub.partition_name)) {
                return Some(first + j as u32..first + j as u32 + 1);
            }
        }
        None
    }

    /// `get_part_id_from_linear_hash`
    fn linear_hash(&self, hash_value: i64, num_parts: u32) -> u32 {
        let mask = self.linear_hash_mask;
        let part_id = hash_value as u32 & mask;
        if part_id >= num_parts {
            return hash_value as u32 & (((mask + 1) >> 1) - 1);
        }
        part_id
    }

    /// `ph_calculate_key_hash_value`
    fn key_hash(&self, share: &TableShare, fields: &[u16], row: &Record) -> u32 {
        let (mut nr1, mut nr2) = (1, 4);
        for &number in fields {
            let field = &share.fields[number as usize];
            let cs = match field.real_type() {
                _ if self.key_algorithm != PartKeyAlgorithm::V51 => None,
                FieldType::Tiny
                | FieldType::Short
                | FieldType::Long
                | FieldType::Float
                | FieldType::Double
                | FieldType::Newdecimal
                | FieldType::Timestamp
                | FieldType::Longlong
                | FieldType::Int24
                | FieldType::Time
                | FieldType::Datetime
                | FieldType::Year
                | FieldType::Newdate => Some(my_charset_bin),
                FieldType::Enum | FieldType::Set => Some(my_charset_latin1),
                _ => None,
            };
            match cs {
                Some(_) if field.is_null(row) => nr1 ^= (nr1 << 1) | 1,
                Some(cs) => {
                    let start = field.offset as usize;
                    let value = &row.buf[start..start + field.pack_length() as usize];
                    cs.hash_sort(value, &mut nr1, &mut nr2);
                }
                None => field.hash(row, &mut nr1, &mut nr2),
            }
        }
        nr1 as u32
    }

    /// `cmp_rec_and_tuple`: how the first `n` columns of a row compare with values of the list.
    fn cmp_rec_and_tuple(
        &self,
        share: &TableShare,
        sql_mode: SqlMode,
        row: &Record,
        val: &ColumnTuple,
        n: usize,
    ) -> Ordering {
        for (i, &number) in self.part_fields.iter().enumerate().take(n) {
            if val.max_value[i] {
                return Ordering::Less;
            }
            let field = &share.fields[number as usize];
            match (field.is_null(row), val.null_value[i]) {
                (true, true) => continue,
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                (false, false) => {}
            }
            let order = field.cmp(sql_mode, row, &val.row);
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    /// `partition_info_compare_column_values`
    pub fn compare_column_values(
        &self,
        share: &TableShare,
        sql_mode: SqlMode,
        a: &ColumnTuple,
        b: &ColumnTuple,
    ) -> Ordering {
        for (i, &number) in self.part_fields.iter().enumerate() {
            if a.max_value[i] || b.max_value[i] {
                return a.max_value[i].cmp(&b.max_value[i]);
            }
            let order = match (a.null_value[i], b.null_value[i]) {
                (true, true) => Ordering::Equal,
                (false, false) => share.fields[number as usize].cmp(sql_mode, &a.row, &b.row),
                (is_null, _) => {
                    if is_null {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
            };
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    /// `cmp_rec_and_tuple_prune`
    fn cmp_prune(&self, cx: &Bound, val: &ColumnTuple) -> i32 {
        let order = self.cmp_rec_and_tuple(cx.share, cx.sql_mode, cx.row, val, cx.nparts);
        if order.is_ne() {
            return order as i32;
        }
        if cx.nparts == self.part_fields.len() {
            return match (cx.include, cx.left) {
                (true, _) => 0,
                (false, true) => 4,
                (false, false) => -4,
            };
        }
        if cx.left == cx.include {
            return -2;
        }
        if !cx.left && val.max_value[cx.nparts] {
            return -3;
        }
        2
    }

    /// `get_partition_id_cols_range_for_endpoint`
    fn cols_range_for_endpoint(&self, cx: &Bound) -> u32 {
        let (mut min, mut max) = (0, self.num_parts);
        loop {
            let at = (max + min) >> 1;
            if self.cmp_prune(cx, &self.col_array[at as usize]) >= 0 {
                min = at + 1;
            } else {
                max = at;
            }
            if max <= min {
                break;
            }
        }
        if !cx.left && max < self.num_parts { max + 1 } else { max }
    }

    /// `get_partition_id_cols_list_for_endpoint`
    fn cols_list_for_endpoint(&self, cx: &Bound) -> u32 {
        let (mut min, mut max) = (0, self.col_array.len());
        let mut cmp;
        loop {
            let at = (max + min) >> 1;
            cmp = self.cmp_prune(cx, &self.col_array[at]);
            if cmp > 0 {
                min = at + 1;
            } else {
                max = at;
                if cmp == 0 {
                    break;
                }
            }
            if max <= min {
                break;
            }
        }
        if !cx.left && cx.include && cmp == 0 && max < self.col_array.len() {
            max += 1;
        }
        max as u32
    }
}

/// An end of an interval of the partitioning columns.
struct Bound<'a> {
    share: &'a TableShare,
    sql_mode: SqlMode,
    row: &'a Record,
    /// How many columns it gives.
    nparts: usize,
    left: bool,
    include: bool,
}

/// The partitioning expressions of an opened table, on items of its own.
pub trait PartitionFunction: Send {
    /// `part_val_int`: of the partitions or of the subpartitions; `None` is NULL.
    fn val_int(&mut self, thd: &mut Thd, row: &Record, is_subpart: bool) -> Result<Option<i64>, Reported>;
    /// `val_int_endpoint`: the value at the end of an interval, whether it is NULL, and whether the end still belongs to it.
    fn val_int_endpoint(&mut self, thd: &mut Thd, row: &Record, left: bool, include: &mut bool) -> (i64, bool);
}

/// What of `partition_info` belongs to one opening of the table.
pub struct TablePartitions {
    pub info: Arc<PartitionInfo>,
    pub function: Option<Box<dyn PartitionFunction>>,
    /// The ones that the statement may read, and that it may change.
    pub read_partitions: Bitmap,
    pub lock_partitions: Bitmap,
    pub is_pruning_completed: bool,
    /// The value without a partition; `None` is NULL.
    pub err_value: Option<i64>,
}

impl TablePartitions {
    /// For another opening of the table that reads the same partitions.
    pub fn for_clone(&self) -> TablePartitions {
        TablePartitions {
            info: self.info.clone(),
            function: None,
            read_partitions: self.read_partitions.clone(),
            lock_partitions: self.lock_partitions.clone(),
            is_pruning_completed: self.is_pruning_completed,
            err_value: self.err_value,
        }
    }
}

/// `PARTITION_ITERATOR`: the partitions of an interval.
#[derive(Clone, Debug)]
pub struct PartitionIterator {
    nums: Range<u32>,
    null_part: Option<u32>,
    /// `nums` are entries of VALUES IN.
    is_list: bool,
    /// The partitions themselves, where each value of the interval was looked up (`get_next_partition_via_walking`).
    walked: Option<Vec<u32>>,
}

impl PartitionIterator {
    /// `init_single_partition_iterator`, `init_all_partitions_iterator`
    pub fn of(nums: Range<u32>) -> PartitionIterator {
        PartitionIterator {
            nums,
            null_part: None,
            is_list: false,
            walked: None,
        }
    }

    pub fn partitions(self, info: &PartitionInfo) -> Vec<u32> {
        if let Some(walked) = self.walked {
            return walked;
        }
        let of_list = |i: u32| match info.column_list {
            true => info.col_array[i as usize].partition_id,
            false => info.list_array[i as usize].1,
        };
        let found = self.nums.map(|i| if self.is_list { of_list(i) } else { i });
        found.chain(self.null_part).collect()
    }
}

/// The ends of an interval as keys of the partitioning columns; `flags` are those of the range optimizer.
pub struct PartInterval<'a> {
    /// The length of each column in the keys (`store_length_array`).
    pub store_length: &'a [u32],
    pub min: &'a [u8],
    pub max: &'a [u8],
    pub no_min_range: bool,
    pub no_max_range: bool,
    pub near_min: bool,
    pub near_max: bool,
}

/// `get_partitions_in_range_iter`: what an interval tells.
#[derive(Debug)]
pub enum InInterval {
    None,
    /// `-1`: any of them.
    All,
    Some(PartitionIterator),
}

/// `MAX_RANGE_TO_WALK`
const MAX_RANGE_TO_WALK: u64 = 32;

/// `field_is_partition_charset`
pub fn field_is_partition_charset(field: &Field) -> bool {
    match field.field_type() {
        FieldType::String => field.charset.state & MY_CS_BINSORT == 0,
        FieldType::Varchar => true,
        _ => false,
    }
}

/// `check_part_func_fields`
pub fn check_part_func_fields(share: &TableShare, fields: &[u16], ok_with_charsets: bool) -> bool {
    fields.iter().any(|&number| {
        let field = &share.fields[number as usize];
        let cs = field.charset;
        field_is_partition_charset(field) && (!ok_with_charsets || cs.mbmaxlen > 1 || cs.strxfrm_multiply > 1)
    })
}

impl TablePartitions {
    pub fn new(info: Arc<PartitionInfo>, function: Option<Box<dyn PartitionFunction>>) -> TablePartitions {
        let all = Bitmap::full(info.get_tot_partitions());
        TablePartitions {
            read_partitions: all.clone(),
            lock_partitions: all,
            info,
            function,
            is_pruning_completed: false,
            err_value: None,
        }
    }

    /// `set_partition_bitmaps`: a statement begins to use the table.
    pub fn reset(&mut self) {
        self.read_partitions.set_all();
        self.lock_partitions.set_all();
        self.is_pruning_completed = false;
    }

    /// `print_no_partition_found`, for who may read the table.
    pub fn print_no_partition_found(&self, thd: &mut Thd) -> Reported {
        let value = match self.err_value {
            _ if self.info.column_list => "from column_list".into(),
            None => "NULL".into(),
            Some(value) if self.info.part_expr_unsigned => (value as u64).to_string(),
            Some(value) => value.to_string(),
        };
        thd.my_error(errors::ER_NO_PARTITION_FOR_GIVEN_VALUE, &[(&value).into()])
    }

    /// `set_read_partitions`: PARTITION (...) of a statement. `Err` is a name that is none.
    pub fn set_read_partitions<'n>(&mut self, names: &'n [String]) -> Result<(), &'n str> {
        self.read_partitions.clear_all();
        for name in names {
            let found = self.info.find_name(name).ok_or(&name[..])?;
            found.for_each(|i| self.read_partitions.set(i));
        }
        Ok(())
    }

    /// The value of an expression. Text comes to it as its sort weights (`copy_to_part_field_buffers`).
    fn value(
        &mut self,
        thd: &mut Thd,
        share: &TableShare,
        row: &Record,
        is_subpart: bool,
    ) -> Result<Option<i64>, HaError> {
        let info = &self.info;
        let fields = if is_subpart {
            &info.subpart_charset_fields
        } else {
            &info.charset_fields
        };
        let prepared = prepare_charset_fields(share, fields, row);
        let function = self.function.as_mut().expect("the function is an expression");
        let value = function.val_int(thd, prepared.as_ref().unwrap_or(row), is_subpart);
        value.map_err(|_| HaError::NO_PARTITION_FOUND)
    }

    /// `get_subpartition_id`
    pub fn get_subpartition_id(&mut self, thd: &mut Thd, share: &TableShare, row: &Record) -> HaResult<u32> {
        let n = self.info.num_subparts;
        self.hash_part(thd, share, row, n, true)
    }

    fn hash_part(
        &mut self,
        thd: &mut Thd,
        share: &TableShare,
        row: &Record,
        num_parts: u32,
        is_subpart: bool,
    ) -> HaResult<u32> {
        let info = self.info.clone();
        let (of_fields, fields) = match is_subpart {
            true => (info.list_of_subpart_fields, &info.subpart_fields),
            false => (info.list_of_part_fields, &info.part_fields),
        };
        if of_fields {
            let value = i64::from(info.key_hash(share, fields, row));
            return Ok(match info.linear_hash_ind {
                true => info.linear_hash(value, num_parts),
                false => (value % i64::from(num_parts)) as u32,
            });
        }
        // NULL counts as the least number.
        let value = self.value(thd, share, row, is_subpart)?.unwrap_or(i64::MIN);
        Ok(match info.linear_hash_ind {
            true => info.linear_hash(value, num_parts),
            false => (value % i64::from(num_parts)).unsigned_abs() as u32,
        })
    }

    /// `get_part_partition_id`: the partition, not counting subpartitions.
    pub fn get_part_partition_id(&mut self, thd: &mut Thd, share: &TableShare, row: &Record) -> HaResult<u32> {
        let info = self.info.clone();
        let none = Err(HaError::NO_PARTITION_FOUND);
        if info.part_type == PartitionType::Hash {
            return self.hash_part(thd, share, row, info.num_parts, false);
        }
        if info.column_list {
            let sql_mode = thd.variables.sql_mode;
            let order = |val: &ColumnTuple| {
                let of_row = info.cmp_rec_and_tuple(share, sql_mode, row, val, info.part_fields.len());
                of_row.reverse()
            };
            if info.part_type == PartitionType::List {
                return match info.col_array.binary_search_by(order) {
                    Ok(i) => Ok(info.col_array[i].partition_id),
                    Err(_) => none,
                };
            }
            let part_id = info.col_array.partition_point(|val| order(val).is_le()) as u32;
            return if part_id < info.num_parts { Ok(part_id) } else { none };
        }
        let Some(value) = self.value(thd, share, row, false)? else {
            self.err_value = None;
            return match info.part_type {
                PartitionType::Range => Ok(0),
                _ if info.has_null_value => Ok(info.has_null_part_id),
                _ => none,
            };
        };
        self.err_value = Some(value);
        let value = if info.part_expr_unsigned {
            value.wrapping_sub(i64::MIN)
        } else {
            value
        };
        if info.part_type == PartitionType::List {
            return match info.list_array.binary_search_by_key(&value, |entry| entry.0) {
                Ok(i) => Ok(info.list_array[i].1),
                Err(_) => none,
            };
        }
        let last = info.num_parts - 1;
        let part_id = info.range_int_array[..last as usize].partition_point(|&end| end <= value) as u32;
        if part_id == last && value >= info.range_int_array[last as usize] && !info.defined_max_value {
            return none;
        }
        Ok(part_id)
    }

    /// `get_partition_id`: which partition a row belongs to.
    pub fn get_partition_id(&mut self, thd: &mut Thd, share: &TableShare, row: &Record) -> HaResult<u32> {
        let part_id = self.get_part_partition_id(thd, share, row)?;
        if !self.info.is_sub_partitioned() {
            return Ok(part_id);
        }
        let sub_part_id = self.get_subpartition_id(thd, share, row)?;
        Ok(part_id * self.info.num_subparts + sub_part_id)
    }

    /// `get_partition_set`: where rows with a key can be, of those that are read.
    pub fn get_partition_set(
        &mut self,
        thd: &mut Thd,
        share: &TableShare,
        idx: u32,
        key: Option<&KeyRange>,
    ) -> Range<u32> {
        let info = self.info.clone();
        let num_parts = info.get_tot_partitions();
        let has = |map: u64| map >> idx & 1 != 0;
        let mut spec = 0..num_parts;
        if let Some(key) = key.filter(|k| k.flag == RkeyFunction::ReadKeyExact && has(info.some_fields_in_pf)) {
            let index = &share.keys[idx as usize];
            let parts = key.keypart_map.trailing_ones() as usize;
            let given: Vec<u16> = index.key_part.iter().take(parts).map(|p| p.field_index).collect();
            // A prefix does not tell the value.
            let whole = |f: &u16| {
                let mut of_key = index.key_part.iter().take(parts);
                of_key.any(|p| p.field_index == *f && p.prefix_field.is_none())
            };
            let bound = |fields: &[u16]| !fields.is_empty() && fields.iter().all(|f| given.contains(f) && whole(f));
            let mut row = share.new_record();
            let length = index.key_part[..parts.min(index.key_part.len())]
                .iter()
                .map(|p| u32::from(p.store_length))
                .sum();
            let restored =
                |thd: &mut Thd, row: &mut Record| key_restore(thd, row, key.key, &share.fields, index, length);
            if bound(&info.full_part_fields) {
                restored(thd, &mut row);
                spec = match self.get_partition_id(thd, share, &row) {
                    Ok(part) => part..part + 1,
                    Err(_) => return 0..0,
                };
            } else if info.is_sub_partitioned() && bound(&info.subpart_fields) {
                restored(thd, &mut row);
                match self.get_subpartition_id(thd, share, &row) {
                    Ok(sub) => spec = sub..sub + info.num_subparts * (info.num_parts - 1) + 1,
                    Err(_) => return 0..0,
                }
            } else if info.is_sub_partitioned() && bound(&info.part_fields) {
                restored(thd, &mut row);
                match self.get_part_partition_id(thd, share, &row) {
                    Ok(part) => spec = part * info.num_subparts..(part + 1) * info.num_subparts,
                    Err(_) => return 0..0,
                }
            }
        }
        self.prune_partition_set(spec)
    }

    /// `prune_partition_set`
    fn prune_partition_set(&self, spec: Range<u32>) -> Range<u32> {
        let mut used = self.read_partitions.iter().filter(|i| spec.contains(i));
        let Some(first) = used.next() else { return 0..0 };
        first..used.last().unwrap_or(first) + 1
    }

    /// `get_partition_id_range_for_endpoint`, `get_list_array_idx_for_endpoint`. The second says that the value was NULL.
    fn endpoint(&mut self, thd: &mut Thd, share: &TableShare, row: &Record, left: bool, include: bool) -> (u32, bool) {
        let info = self.info.clone();
        let prepared = prepare_charset_fields(share, &info.charset_fields, row);
        let function = self.function.as_mut().expect("the function is an expression");
        let mut include = include;
        let (value, is_null) = function.val_int_endpoint(thd, prepared.as_ref().unwrap_or(row), left, &mut include);
        let is_range = info.part_type == PartitionType::Range;
        if is_null && !info.part_expr_monotonicity.is_not_null() {
            return (u32::from(is_range && !left && include), true);
        }
        let mut value = if info.part_expr_unsigned {
            value.wrapping_sub(i64::MIN)
        } else {
            value
        };
        if !is_range {
            let found = match info.list_array.binary_search_by_key(&value, |entry| entry.0) {
                Ok(i) => i as u32 + u32::from(left ^ include),
                Err(i) => i as u32,
            };
            return (found, is_null);
        }
        if left && !include {
            value = value.wrapping_add(1);
        }
        let last = info.num_parts - 1;
        let mut part_id = info.range_int_array[..last as usize].partition_point(|&end| end < value) as u32;
        let end = info.range_int_array[part_id as usize];
        if left {
            if value >= end && (part_id < last || !info.defined_max_value) {
                part_id += 1;
            }
        } else {
            if include && part_id < last && value == end {
                part_id += 1;
            }
            part_id += 1;
        }
        (part_id, is_null)
    }

    /// `get_part_iter_for_interval`, `get_subpart_iter_for_interval`. `None`: an interval of these columns tells nothing.
    pub fn part_iter_for_interval(
        &mut self,
        thd: &mut Thd,
        share: &TableShare,
        interval: &PartInterval,
        is_subpart: bool,
    ) -> InInterval {
        if is_subpart {
            return self.interval_via_walking(thd, share, interval, true);
        }
        match (self.info.part_type, self.info.column_list) {
            (PartitionType::Range | PartitionType::List, true) => self.interval_cols_via_map(thd, share, interval),
            (PartitionType::Range | PartitionType::List, false)
                if self.info.part_expr_monotonicity != Monotonicity::NonMonotonic =>
            {
                self.interval_via_mapping(thd, share, interval)
            }
            _ => self.interval_via_walking(thd, share, interval, false),
        }
    }

    /// Whether `part_iter_for_interval` can say anything (`set_up_range_analysis_info`).
    pub fn can_use_interval(&self, share: &TableShare, is_subpart: bool) -> bool {
        let info = &self.info;
        let is_integer = |fields: &[u16]| match fields {
            &[field] => match share.fields[field as usize].field_type() {
                FieldType::Tiny | FieldType::Short | FieldType::Long | FieldType::Longlong => true,
                FieldType::Int24 => !is_subpart,
                _ => false,
            },
            _ => false,
        };
        if is_subpart {
            return is_integer(&info.subpart_fields);
        }
        let by_value = matches!(info.part_type, PartitionType::Range | PartitionType::List)
            && (info.column_list || info.part_expr_monotonicity != Monotonicity::NonMonotonic);
        by_value || is_integer(&info.part_fields)
    }

    /// `store_tuple_to_record`: how many columns the key has.
    fn store_tuple(
        &self,
        thd: &mut Thd,
        share: &TableShare,
        row: &mut Record,
        store_length: &[u32],
        mut key: &[u8],
    ) -> usize {
        let mut nparts = 0;
        while !key.is_empty() {
            let field = &share.fields[self.info.part_fields[nparts] as usize];
            store_key_image_to_rec(thd, field, row, key);
            key = &key[(store_length[nparts] as usize).min(key.len())..];
            nparts += 1;
        }
        nparts
    }

    /// `get_part_iter_for_interval_cols_via_map`
    fn interval_cols_via_map(&mut self, thd: &mut Thd, share: &TableShare, i: &PartInterval) -> InInterval {
        let info = self.info.clone();
        let is_list = info.part_type == PartitionType::List;
        let sql_mode = thd.variables.sql_mode;
        let mut row = share.new_record();
        let mut end = |this: &Self, key: &[u8], left: bool, include: bool| {
            let nparts = this.store_tuple(thd, share, &mut row, i.store_length, key);
            let bound = Bound {
                share,
                sql_mode,
                row: &row,
                nparts,
                left,
                include,
            };
            match is_list {
                true => info.cols_list_for_endpoint(&bound),
                false => info.cols_range_for_endpoint(&bound),
            }
        };
        let start = match i.no_min_range {
            true => 0,
            false => end(self, i.min, true, !i.near_min),
        };
        let stop = match i.no_max_range {
            true if is_list => info.col_array.len() as u32,
            true => info.num_parts,
            false => end(self, i.max, false, !i.near_max),
        };
        if start == stop {
            return InInterval::None;
        }
        InInterval::Some(PartitionIterator {
            is_list,
            ..PartitionIterator::of(start..stop)
        })
    }

    /// `get_part_iter_for_interval_via_mapping`
    fn interval_via_mapping(&mut self, thd: &mut Thd, share: &TableShare, i: &PartInterval) -> InInterval {
        let info = self.info.clone();
        let field = &share.fields[info.part_fields[0] as usize];
        let is_list = info.part_type == PartitionType::List;
        let null_part = if is_list { info.has_null_part_id } else { 0 };
        let end_of_all = if is_list {
            info.list_array.len() as u32
        } else {
            info.num_parts
        };
        let some = |nums: Range<u32>, with_null: bool| {
            InInterval::Some(PartitionIterator {
                null_part: with_null.then_some(null_part),
                is_list,
                ..PartitionIterator::of(nums)
            })
        };
        if is_list && end_of_all == 0 {
            // NULL is all there is.
            return some(0..0, true);
        }
        let length = field.pack_length_in_rec() as usize;
        let flags = i.no_min_range || i.no_max_range || i.near_min || i.near_max;
        let many = flags || i.min[..length.min(i.min.len())] != i.max[..length.min(i.max.len())];
        let (mut with_null, mut check_zero_dates) = (false, false);
        if many && (!is_list || info.has_null_value) && info.part_expr_monotonicity.is_not_null() {
            (with_null, check_zero_dates) = (true, true);
        }
        let mut row = share.new_record();
        let mut start_date = None;
        let start;
        if field.is_nullable() && info.has_null_value && !(i.no_min_range || i.near_min) && i.min[0] != 0 {
            // From NULL on
            with_null = true;
            start = 0;
            if !i.no_max_range && i.max[0] != 0 {
                return some(0..0, true);
            }
        } else if i.no_min_range {
            start = 0;
        } else {
            store_key_image_to_rec(thd, field, &mut row, i.min);
            let (at, is_null) = self.endpoint(thd, share, &row, true, !i.near_min);
            if !many && is_null {
                return some(0..0, true);
            }
            start = at;
            if check_zero_dates && !is_null && !i.no_max_range {
                start_date = date_of(thd, field, &row);
            }
            if start == end_of_all {
                return InInterval::None;
            }
        }
        if i.no_max_range {
            return some(start..end_of_all, with_null);
        }
        store_key_image_to_rec(thd, field, &mut row, i.max);
        let (stop, is_null) = self.endpoint(thd, share, &row, false, !i.near_max);
        if let Some(first) = start_date.filter(|_| check_zero_dates && !is_null)
            && date_of(thd, field, &row).is_some_and(|last| last == first)
        {
            // No date with a zero in it is between two of one month.
            with_null = false;
        }
        if start >= stop && !with_null {
            return InInterval::None;
        }
        some(start..stop.max(start), with_null)
    }

    /// `get_part_iter_for_interval_via_walking`: looks up each value of a short interval of integers.
    fn interval_via_walking(
        &mut self,
        thd: &mut Thd,
        share: &TableShare,
        i: &PartInterval,
        is_subpart: bool,
    ) -> InInterval {
        let info = self.info.clone();
        let (fields, total_parts) = match is_subpart {
            true => (&info.subpart_fields, info.num_subparts),
            false => (&info.part_fields, info.num_parts),
        };
        let field = &share.fields[fields[0] as usize];
        let mut row = share.new_record();
        let find = |this: &mut Self, thd: &mut Thd, row: &Record| match is_subpart {
            true => this.get_subpartition_id(thd, share, row),
            false => this.get_part_partition_id(thd, share, row),
        };
        let open = i.no_min_range || i.no_max_range;
        let is_null = |key: &[u8]| field.is_nullable() && key[0] != 0;
        if !open && is_null(i.min) && is_null(i.max) {
            field.set_null(thd, &mut row);
            return match find(self, thd, &row) {
                Ok(part) => InInterval::Some(PartitionIterator::of(part..part + 1)),
                Err(_) => InInterval::None,
            };
        }
        if open || is_null(i.min) || is_null(i.max) {
            return InInterval::All;
        }
        let mut value = |thd: &mut Thd, key: &[u8]| {
            store_key_image_to_rec(thd, field, &mut row, key);
            field.val_int(thd, &row).unwrap_or(0) as u64
        };
        let (mut a, mut b) = (value(thd, i.min), value(thd, i.max));
        if b.wrapping_sub(a) == u64::MAX {
            return InInterval::All;
        }
        a = a.wrapping_add(i.near_min.into());
        b = b.wrapping_add((!i.near_max).into());
        let n_values = b.wrapping_sub(a);
        if n_values > 2 * u64::from(total_parts) && n_values > MAX_RANGE_TO_WALK {
            return InInterval::All;
        }
        let mut walked = Vec::new();
        for n in 0..n_values {
            let _ = field.store_int(
                thd,
                &mut row,
                a.wrapping_add(n) as i64,
                field.flags & UNSIGNED_FLAG != 0,
            );
            if let Ok(part) = find(self, thd, &row) {
                walked.push(part);
            }
        }
        InInterval::Some(PartitionIterator {
            walked: Some(walked),
            ..PartitionIterator::of(0..0)
        })
    }
}

/// `store_key_image_to_rec`: one column of a key; its first byte says whether it is NULL, if it can be.
pub fn store_key_image_to_rec(thd: &mut Thd, field: &Field, row: &mut Record, mut key: &[u8]) {
    if field.is_nullable() {
        if key[0] != 0 {
            field.set_null(thd, row);
            return;
        }
        field.set_notnull(row);
        key = &key[1..];
    }
    let length = (field.key_length() as usize).min(key.len());
    field.set_key_image(thd, row, key, length);
}

/// The year and month of a DATE or DATETIME that is a real one.
fn date_of(thd: &mut Thd, field: &Field, row: &Record) -> Option<(u32, u32)> {
    if !matches!(field.field_type(), FieldType::Date | FieldType::Datetime) {
        return None;
    }
    let date = field.val_datetime(thd, row, 0).ok()??;
    Some((date.year, date.month))
}

/// `copy_to_part_field_buffers`: the row with the sort weights of its text in place of it.
fn prepare_charset_fields(share: &TableShare, fields: &[u16], row: &Record) -> Option<Record> {
    if fields.is_empty() {
        return None;
    }
    let mut new = row.clone();
    for field in fields.iter().map(|&f| &share.fields[f as usize]) {
        if field.is_null(row) {
            continue;
        }
        let (start, max_length) = (field.offset as usize, field.pack_length() as usize);
        let length_bytes = match field.kind {
            FieldKind::Varstring { length_bytes } => length_bytes as usize,
            _ => 0,
        };
        let value = match length_bytes {
            0 => &row.buf[start..start + max_length],
            1 => &row.buf[start + 1..][..row.buf[start] as usize],
            _ => &row.buf[start + 2..][..u16::from_le_bytes([row.buf[start], row.buf[start + 1]]) as usize],
        };
        let to = &mut new.buf[start + length_bytes..start + max_length];
        let chars = to.len() as u32;
        field.charset.strnxfrm(to, chars, value, 0);
    }
    Some(new)
}
